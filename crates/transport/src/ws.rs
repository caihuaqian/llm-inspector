//! WebSocket 透传桥（12 号）——Codex `prefer_websockets` 的硬需求。
//!
//! 客户端腿：识别 Upgrade 请求 → 先对上游完成 WS 握手 → 把上游的 101 与关键
//! 头回给客户端 → `hyper::upgrade::on` 取明文字节流 → 包装成
//! `WebSocketStream`（Server 角色，握手已完成）。
//! 上游腿：`tokio-tungstenite`（用户裁定用库）以 wss 直连 authority。
//! 桥接：双向按帧转发 + 旁路记录四要素（flow/dir/opcode+seq/payload，
//! §15 与 R03 的帧记录语义；turn 重构归 13 号）。
//!
//! 不修改消息内容（旁路原则）；压缩协商（permessage-deflate）由两端
//! 直接协商，tungstenite 默认不启用——帧记录保留原始 payload。

use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Empty};
use hyper::upgrade::Upgraded;
use tokio_tungstenite::tungstenite::protocol::{Message, Role, WebSocketConfig};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::forward::ResponseResult;
use crate::observe::{FlowBudget, ObsSink, SinkEvent};
use llm_inspector_trace_model::{FlowId, HttpObsEvent};

/// 判定是否为 WebSocket 升级请求（头语义检测，避免额外依赖）。
pub fn is_ws_upgrade(req: &hyper::Request<hyper::body::Incoming>) -> bool {
    let conn_upgrade = req
        .headers()
        .get(http::header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"));
    let ws = req
        .headers()
        .get(http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("websocket"));
    conn_upgrade && ws
}

/// 处理 WS 升级：完成上游握手 → 回 101 → spawn 双向帧桥。
/// 失败返回 502（诚实失败，不伪装成功）。
pub async fn handle_ws_upgrade(
    mut req: hyper::Request<hyper::body::Incoming>,
    authority: &str,
    flow: FlowId,
    obs: ObsSink,
    budget: Arc<FlowBudget>,
    ws_connector: Option<tokio_tungstenite::Connector>,
) -> ResponseResult {
    // 1. 上游握手：wss://{authority}{path?query}，子协议透传
    let path = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".into());
    let url = format!("wss://{authority}{path}");

    let mut upstream_req =
        match tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(&url) {
            Ok(r) => r,
            Err(e) => return Ok(ws_error(format!("上游 WS 请求构造失败: {e}"))),
        };
    if let Some(protocols) = req.headers().get("sec-websocket-protocol") {
        upstream_req
            .headers_mut()
            .insert("sec-websocket-protocol", protocols.clone());
    }

    let (upstream_ws, upstream_resp) = match tokio_tungstenite::connect_async_tls_with_config(
        upstream_req,
        None,
        false,
        ws_connector,
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => return Ok(ws_error(format!("上游 WS 握手失败: {e}"))),
    };

    // 2. 给客户端回 101：accept 按 RFC6455 用客户端的 key 本地计算；
    //    子协议以上游协商结果为准（保真）
    let client_key = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let mut builder = hyper::Response::builder()
        .status(http::StatusCode::SWITCHING_PROTOCOLS)
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-accept", compute_accept(&client_key));
    if let Some(proto) = upstream_resp.headers().get("sec-websocket-protocol") {
        builder = builder.header("sec-websocket-protocol", proto.clone());
    }
    let resp: hyper::Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>> =
        builder
            .body(
                Empty::<bytes::Bytes>::new()
                    .map_err(|_| unreachable!())
                    .boxed(),
            )
            .expect("静态 101 构造不会失败");

    // 3. 客户端腿升级 + 双向桥
    tokio::spawn(async move {
        let upgraded = match hyper::upgrade::on(&mut req).await {
            Ok(u) => u,
            Err(e) => {
                tracing::debug!(error = %e, "客户端 WS 升级失败");
                return;
            }
        };
        let client_ws = WebSocketStream::from_raw_socket(
            hyper_util::rt::TokioIo::new(upgraded),
            Role::Server,
            Some(WebSocketConfig::default()),
        )
        .await;
        bridge(client_ws, upstream_ws, flow, obs, budget).await;
    });

    Ok(resp)
}

/// RFC 6455：accept = base64(SHA-1(key + GUID))
fn compute_accept(key: &str) -> String {
    use base64::Engine;
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(key.as_bytes());
    h.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    base64::engine::general_purpose::STANDARD.encode(h.finalize())
}

fn ws_error(
    detail: String,
) -> hyper::Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>> {
    hyper::Response::builder()
        .status(http::StatusCode::BAD_GATEWAY)
        .header(
            "x-inspector-error",
            detail.replace(|c: char| !c.is_ascii_graphic() && c != ' ', "?"),
        )
        .body(
            Empty::<bytes::Bytes>::new()
                .map_err(|_| unreachable!())
                .boxed(),
        )
        .expect("静态 502 构造不会失败")
}

/// 双向帧桥：client ⇄ upstream，旁路记录 HttpObsEvent::WsFrame。
async fn bridge(
    client_ws: WebSocketStream<hyper_util::rt::TokioIo<Upgraded>>,
    upstream_ws: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    flow: FlowId,
    obs: ObsSink,
    budget: Arc<FlowBudget>,
) {
    let (c_tx, c_rx) = client_ws.split();
    let (u_tx, u_rx) = upstream_ws.split();
    let a = tokio::spawn(relay(c_rx, u_tx, flow, true, obs.clone(), budget.clone()));
    let b = tokio::spawn(relay(u_rx, c_tx, flow, false, obs, budget));
    let _ = tokio::join!(a, b);
}

/// 单向帧中继 + 记录。`client_to_server` 标方向。
async fn relay<R, W>(
    mut from: R,
    mut to: W,
    flow: FlowId,
    client_to_server: bool,
    obs: ObsSink,
    budget: Arc<FlowBudget>,
) where
    R: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
    W: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    let dir = if client_to_server {
        llm_inspector_trace_model::Direction::ClientToServer
    } else {
        llm_inspector_trace_model::Direction::ServerToClient
    };
    let mut seq: u64 = 0;
    while let Some(msg) = from.next().await {
        let Ok(msg) = msg else { break };
        record(&obs, &budget, flow, dir, seq, &msg);
        seq += 1;
        if to.send(msg).await.is_err() {
            break;
        }
    }
    let _ = to.close().await;
}

fn record(
    obs: &ObsSink,
    budget: &FlowBudget,
    flow: FlowId,
    dir: llm_inspector_trace_model::Direction,
    seq: u64,
    msg: &Message,
) {
    let opcode = match msg {
        Message::Text(_) => 0x1,
        Message::Binary(_) => 0x2,
        Message::Close(_) => 0x8,
        Message::Ping(_) => 0x9,
        Message::Pong(_) => 0xA,
        _ => 0x0,
    };
    let payload = match msg {
        Message::Text(t) => t.as_bytes().to_vec(),
        Message::Binary(b) => b.to_vec(),
        Message::Close(_) | Message::Ping(_) | Message::Pong(_) => Vec::new(),
        _ => Vec::new(),
    };
    if !budget.charge(payload.len() as u64) {
        return; // 单流预算截断（契约 4）
    }
    obs.emit_spawn(SinkEvent::Http(HttpObsEvent::WsFrame {
        flow,
        dir,
        opcode,
        seq,
        payload: bytes::Bytes::from(payload),
    }));
}
