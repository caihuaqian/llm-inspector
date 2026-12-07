//! 明文侧转发与观测 serve（入口无关，10 号起的管道基座）。
//!
//! 接收一条**已终结 TLS 的明文流**（或本就明文的流），在其上提供 h1/h2
//! 服务、tee 观测（旁路，不阻塞转发）、流式转发上游。入口（capture 后端）
//! 由 entry.rs 路由；本模块不监听任何端口（产品边界）。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as ServerBuilder;
use llm_inspector_tls_mitm::upstream::{Egress, TunnelConnector, connector_with};
use llm_inspector_trace_model::{Direction, FlowId, HttpObsEvent};

use crate::observe::{ObsSink, SinkEvent};

pub type BoxedBody = BoxBody<Bytes, hyper::Error>;
pub type ResponseResult = std::result::Result<Response<BoxedBody>, std::convert::Infallible>;
pub type UpstreamClient = Client<HttpsConnector<TunnelConnector>, BoxedBody>;

/// 构建上游客户端（直连；根信任与 ALPN 见 tls-mitm::upstream）。
pub fn upstream_client() -> anyhow::Result<UpstreamClient> {
    let c: UpstreamClient =
        Client::builder(TokioExecutor::new())
                // gemini.google.com 等响应头 >16KB（巨型 cookie）——h2 默认
                // max_frame_size=16384 会拒帧 RST（2026-12-05 实测）
                .http2_max_frame_size(1_048_576)
                .http2_max_header_list_size(1_048_576)
                .build(llm_inspector_tls_mitm::upstream_connector()?);
    Ok(c)
}

/// 入口腿还原出的上游路径（19 号：保存原始路径，非 LIS 的代理决策）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProxyLeg {
    Direct,
    /// 环回 HTTP 代理腿（CONNECT 环回）
    HttpProxy(SocketAddr),
    /// 环回 SOCKS5 代理腿（26-P0）
    Socks5(SocketAddr),
}

impl ProxyLeg {
    pub fn addr(&self) -> Option<SocketAddr> {
        match self {
            ProxyLeg::Direct => None,
            ProxyLeg::HttpProxy(a) | ProxyLeg::Socks5(a) => Some(*a),
        }
    }
}

/// 上游客户端工厂：直连共享一个；代理腿按 (类型, 地址) 缓存。
pub struct UpstreamFactory {
    direct: Arc<UpstreamClient>,
    via_cache: Mutex<HashMap<(u8, SocketAddr), Arc<UpstreamClient>>>,
}

impl UpstreamFactory {
    pub fn new() -> anyhow::Result<Self> {
        Ok(UpstreamFactory {
            direct: Arc::new(upstream_client()?),
            via_cache: Mutex::new(HashMap::new()),
        })
    }

    /// 测试钩子：注入受控连接器（自定义根）。
    pub fn with_direct_connector(connector: HttpsConnector<TunnelConnector>) -> Self {
        let direct: UpstreamClient = Client::builder(TokioExecutor::new())
                // gemini.google.com 等响应头 >16KB（巨型 cookie）——h2 默认
                // max_frame_size=16384 会拒帧 RST（2026-12-05 实测）
                .http2_max_frame_size(1_048_576)
                .http2_max_header_list_size(1_048_576)
                .build(connector);
        UpstreamFactory {
            direct: Arc::new(direct),
            via_cache: Mutex::new(HashMap::new()),
        }
    }

    pub async fn client_for(&self, via: ProxyLeg) -> Arc<UpstreamClient> {
        match via {
            ProxyLeg::Direct => return Arc::clone(&self.direct),
            ProxyLeg::HttpProxy(addr) => self.client_for_egress(1, addr, Egress::ViaHttpProxy(addr)).await,
            ProxyLeg::Socks5(addr) => self.client_for_egress(2, addr, Egress::ViaSocks5(addr)).await,
        }
    }

    async fn client_for_egress(
        &self,
        kind: u8,
        addr: SocketAddr,
        egress: Egress,
    ) -> Arc<UpstreamClient> {
        let key = (kind, addr);
        if let Some(c) = self.via_cache.lock().unwrap().get(&key) {
            return Arc::clone(c);
        }
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(cert);
        }
        let connector = connector_with(roots, egress);
        let client: Arc<UpstreamClient> =
            Arc::new(Client::builder(TokioExecutor::new())
                // gemini.google.com 等响应头 >16KB（巨型 cookie）——h2 默认
                // max_frame_size=16384 会拒帧 RST（2026-12-05 实测）
                .http2_max_frame_size(1_048_576)
                .http2_max_header_list_size(1_048_576)
                .build(connector));
        self.via_cache
            .lock()
            .unwrap()
            .insert(key, Arc::clone(&client));
        client
    }
}

/// 在明文流上提供 h1/h2 服务、观测并转发，直到流关闭。
#[allow(clippy::too_many_arguments)]
pub async fn serve_observed<S>(
    stream: S,
    scheme: &str,
    authority: String,
    via: ProxyLeg,
    flow: FlowId,
    obs: ObsSink,
    factory: &UpstreamFactory,
    ws_connector: Option<tokio_tungstenite::Connector>,
    obs_gate: Option<crate::entry::ObsGate>,
    proc_ident: Option<(u32, String)>,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let client = factory.client_for(via).await;

    // 连接内请求序号（keep-alive 复用下的归属键；响应字节必须记回自己的 req）
    let req_counter = Arc::new(std::sync::atomic::AtomicU64::new(1));
    let service = service_fn(move |req: Request<Incoming>| {
        let client = Arc::clone(&client);
        let obs = obs.clone();
        let authority = authority.clone();
        let scheme = scheme.to_string();
        let ws_connector = ws_connector.clone();
        let req_counter = Arc::clone(&req_counter);
        let req_n = req_counter.fetch_add(1, Ordering::Relaxed);
        // 52 号观测闸：本请求开始时判一次（同一请求固定一份判定）。
        // 闸关 → 用禁用态 sink：tee/WS/事件发射全部自动静默，转发不受影响。
        let obs = match (&obs_gate, &proc_ident) {
            (Some(gate), Some((pid, path))) if !gate(*pid, path) => {
                tracing::debug!(flow = flow.0, req = req_n, "观测闸关闭：本请求仅转发");
                ObsSink::disabled()
            }
            _ => obs,
        };
        async move {
            // WS 升级：走专用桥（Codex prefer_websockets 的硬需求——透传不降级）
            if crate::ws::is_ws_upgrade(&req) {
                return crate::ws::handle_ws_upgrade(
                    req,
                    &authority,
                    flow,
                    obs,
                    ws_connector,
                )
                .await;
            }
            let (mut parts, body) = req.into_parts();
            let headers = header_vec(&parts.headers); // 全量记录（用户裁定 2026-12-04）
            // H2 腿的 :authority（H1 origin-form 为空）——仅作观测兜底，
            // 上游 URI 一律用外层 authority 参数（CONNECT/SNI 派生的真实目标），
            // 不得遮蔽外层变量（2026-12-05 h2_matrix 抓住的回归）
            let req_authority = parts
                .uri
                .authority()
                .map(|a| a.as_str().to_string())
                .unwrap_or_default();
            strip_hop_by_hop(&mut parts.headers); // 转发前剥离；观测保留原始
            obs.emit_async(SinkEvent::Http(HttpObsEvent::RequestStart {
                flow,
                req: req_n,
                method: parts.method.as_str().to_string(),
                path: parts
                    .uri
                    .path_and_query()
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_else(|| "/".into()),
                headers,
                scheme,
                authority: req_authority,
            }))
            .await;

            let req_body = tee_body(
                body,
                obs.clone(),
                flow,
                req_n,
                false,
                Direction::ClientToServer,
            );

            let uri = http::Uri::builder()
                .scheme("https")
                .authority(authority.as_str())
                .path_and_query(
                    parts
                        .uri
                        .path_and_query()
                        .map(|p| p.as_str())
                        .unwrap_or("/"),
                )
                .build()
                .unwrap_or_else(|_| parts.uri.clone());
            parts.uri = uri;
            // 版本归一：入站可能是 h2，上游连接可能是 h1——hyper 按连接协商，
            // 请求对象必须重置为 h1，否则 h2 请求进 h1 连接报 UserUnsupportedVersion
            parts.version = hyper::Version::HTTP_11;
            let req = Request::from_parts(parts, req_body);
            let req_info = format!("{} {}", req.method(), req.uri());
            tracing::info!("FORWARD_UP: {} via={:?}", req_info, via.addr());

            match client.request(req).await {
                Ok(res) => {
                    tracing::info!("RESPONSE_DOWN: {} for {}", res.status(), req_info);
                    obs.emit_async(SinkEvent::Http(HttpObsEvent::ResponseStart {
                        flow,
                        req: req_n,
                        status: res.status().as_u16(),
                        headers: header_vec(res.headers()), // 全量记录
                    }))
                    .await;
                    // 保留上游响应 parts（状态+头）；只替换 body 为 tee 版
                    let (mut parts, body) = res.into_parts();
                    // 响应方向同样剥连接特定头（工单 23 P0）：上游 H1 的
                    // connection/keep-alive/transfer-encoding 不得进客户端腿
                    // （H2 客户端腿直接报协议错；H1 腿传播的是上游连接的意图）
                    strip_response_hop_by_hop(&mut parts.headers);
                    // s2c 的 Tee 在流结束时发 RequestComplete（结账信号）
                    let resp_body = tee_body(body, obs, flow, req_n, true, Direction::ServerToClient);
                    Ok(Response::from_parts(parts, resp_body))
                }
                Err(e) => {
                    tracing::warn!("UPSTREAM_FAIL: {} err={} via={:?}", req_info, e, via);
                    error_response(StatusCode::BAD_GATEWAY, &e.to_string())
                }
            }
        }
    });
    ServerBuilder::new(TokioExecutor::new())
        .serve_connection_with_upgrades(TokioIo::new(stream), service)
        .await
        .map_err(|e| anyhow::anyhow!("观测服务异常: {e}"))?;
    Ok(())
}

fn header_vec(h: &http::HeaderMap) -> Vec<(String, String)> {
    h.iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect()
}

/// 请求侧出站头清理（三类职责，工单 23 RFC 核查后定稿）：
///
/// 1. **连接特定字段**（真正的 hop-by-hop，RFC 9110 §7.6.1 / RFC 9113 §8.2.2）：
///    `connection`（含其指名的所有头，多条 connection 行都要解析）、
///    `keep-alive` / `proxy-connection` / `transfer-encoding` / `upgrade` / `te`。
///    `te` 暂无条件删（合法但 LIS 尚无 trailer 转发能力——保留声明却不兑现更糟，
///    gRPC 支持作为后续专项）。
/// 2. **authority 重建**：`host` 剥离，hyper 从 URI 重建 Host(H1)/:authority(H2)。
///    RFC 9113 §8.3.1 其实允许中间节点保留 host——此剥离是**兼容性适配**：
///    Google 前端（GFE）严于规范，对 host+:authority 并存回 PROTOCOL_ERROR
///    （2026-12-05 agy 实测）。
/// 3. **代理认证隔离**（RFC 9110 §11.7.2）：`proxy-authorization` 作用域是下一跳
///    代理，LIS 不是代理入口，不得转发给源站。`authorization` 是源站认证，保留。
fn strip_hop_by_hop(headers: &mut http::HeaderMap) {
    // connection 头指名的头也要剥（RFC 9110：Connection: foo → foo 也是逐跳的）
    // 多条 connection 行全部解析（get_all）
    let mut named: Vec<http::HeaderName> = Vec::new();
    for conn in headers.get_all("connection") {
        if let Ok(v) = std::str::from_utf8(conn.as_bytes()) {
            for tok in v.split(',') {
                if let Ok(name) = http::HeaderName::from_bytes(tok.trim().as_bytes()) {
                    named.push(name);
                }
            }
        }
    }
    for name in named {
        headers.remove(&name);
    }
    for name in [
        http::header::HOST,
        http::header::CONNECTION,
        http::header::TRANSFER_ENCODING,
        http::header::UPGRADE,
        // KEEP_ALIVE / PROXY_CONNECTION 不在 http::header 常量里，用静态名
        http::header::HeaderName::from_static("keep-alive"),
        http::header::HeaderName::from_static("proxy-connection"),
        http::header::HeaderName::from_static("te"),
        http::header::HeaderName::from_static("proxy-authorization"),
    ] {
        headers.remove(name);
    }
}

/// body 的 tee 包装：逐 frame 转发 + 旁路发射 chunk 事件（poll 不阻塞）。
#[allow(clippy::too_many_arguments)]
fn tee_body<B>(
    body: B,
    obs: ObsSink,
    flow: FlowId,
    req: u64,
    emit_complete: bool,
    dir: Direction,
) -> BoxedBody
where
    B: hyper::body::Body<Data = Bytes, Error = hyper::Error> + Send + Sync + 'static,
{
    struct Tee<B> {
        inner: std::pin::Pin<Box<B>>,
        obs: ObsSink,
        flow: FlowId,
        req: u64,
        emit_complete: bool,
        dir: Direction,
        seq: AtomicU64,
        complete_sent: std::sync::atomic::AtomicBool,
        // 46 号丢帧 marker：try_send 失败置脏——结账时标 Truncated（不静默残缺）
        dropped: std::sync::atomic::AtomicBool,
    }
    impl<B> hyper::body::Body for Tee<B>
    where
        B: hyper::body::Body<Data = Bytes, Error = hyper::Error> + Send + Sync + 'static,
    {
        type Data = Bytes;
        type Error = hyper::Error;
        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
            let this = &mut *self;
            match this.inner.as_mut().poll_frame(cx) {
                std::task::Poll::Ready(Some(Ok(frame))) => {
                    if let Some(data) = frame.data_ref() {
                        // 46 号：预算闸已删——观测永不因累计量停发（45 号真凶A）。
                        // 通道满丢帧置脏标记，结账时 Truncated（不静默）
                        let seq = this.seq.fetch_add(1, Ordering::Relaxed);
                        let ev = match this.dir {
                            Direction::ClientToServer => HttpObsEvent::RequestChunk {
                                flow: this.flow,
                                req: this.req,
                                seq,
                                bytes: data.clone(),
                            },
                            Direction::ServerToClient => HttpObsEvent::ResponseChunk {
                                flow: this.flow,
                                req: this.req,
                                seq,
                                bytes: data.clone(),
                            },
                        };
                        if this.obs.emit_try(SinkEvent::Http(ev)).is_err() {
                            this.dropped.store(true, Ordering::Relaxed);
                        }
                    }
                    std::task::Poll::Ready(Some(Ok(frame)))
                }
                std::task::Poll::Ready(None) => {
                    // 流结束：s2c 发 RequestComplete（请求-响应交换的结账信号，
                    // keep-alive 归属的修复核心——早于后续 RequestStart 也照结不误）
                    if this.emit_complete
                        && !this
                            .complete_sent
                            .swap(true, Ordering::Relaxed)
                    {
                        if this.obs.emit_try(SinkEvent::Http(HttpObsEvent::RequestComplete {
                            flow: this.flow,
                            req: this.req,
                        })).is_err() {
                            this.dropped.store(true, Ordering::Relaxed);
                        }
                    }
                    std::task::Poll::Ready(None)
                }
                other => other,
            }
        }
    }
    Tee {
        inner: Box::pin(body),
        obs,
        flow,
        req,
        emit_complete,
        dir,
        seq: AtomicU64::new(0),
        complete_sent: std::sync::atomic::AtomicBool::new(false),
        dropped: std::sync::atomic::AtomicBool::new(false),
    }
    .boxed()
}

fn error_response(status: StatusCode, detail: &str) -> ResponseResult {
    let sanitized: String = detail
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect();
    Ok(Response::builder()
        .status(status)
        .header("x-inspector-error", sanitized)
        .body(Empty::<Bytes>::new().map_err(|_| unreachable!()).boxed())
        .expect("静态构建的响应不会失败"))
}

/// 响应侧连接特定头剥离（工单 23 P0，与请求侧对称）。
///
/// RFC 9110 §7.6.1 约束的是转发 message（请求+响应都算）。
/// 上游 H1 的 `connection`（含指名头）/`keep-alive`/`proxy-connection`/
/// `transfer-encoding` 不得带给客户端腿——尤其 H2 客户端腿会直接协议错。
/// `proxy-authenticate`/`proxy-authentication-info` 是代理层认证字段，
/// LIS 不是代理入口，不向客户端传播（407 的处理属代理层错误，后续专项）。
/// content-length 保留（hyper 按客户端腿协议重新分帧）。
fn strip_response_hop_by_hop(headers: &mut http::HeaderMap) {
    let mut named: Vec<http::HeaderName> = Vec::new();
    for conn in headers.get_all("connection") {
        if let Ok(v) = std::str::from_utf8(conn.as_bytes()) {
            for tok in v.split(',') {
                if let Ok(name) = http::HeaderName::from_bytes(tok.trim().as_bytes()) {
                    named.push(name);
                }
            }
        }
    }
    for name in named {
        headers.remove(&name);
    }
    for name in [
        http::header::CONNECTION,
        http::header::TRANSFER_ENCODING,
        http::header::UPGRADE,
        http::header::HeaderName::from_static("keep-alive"),
        http::header::HeaderName::from_static("proxy-connection"),
        http::header::HeaderName::from_static("proxy-authenticate"),
        http::header::HeaderName::from_static("proxy-authentication-info"),
    ] {
        headers.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_strip_covers_named_multi_connection_and_proxy_authz() {
        let mut h = http::HeaderMap::new();
        h.insert("host", "api.example.com".parse().unwrap());
        h.insert("connection", "keep-alive, x-custom-hop".parse().unwrap());
        h.append("connection", "x-another-hop".parse().unwrap());
        h.insert("x-custom-hop", "1".parse().unwrap());
        h.insert("x-another-hop", "2".parse().unwrap());
        h.insert("keep-alive", "timeout=30".parse().unwrap());
        h.insert("proxy-authorization", "Basic zzz".parse().unwrap());
        h.insert("authorization", "Bearer real".parse().unwrap());
        h.insert("content-type", "application/json".parse().unwrap());
        strip_hop_by_hop(&mut h);
        assert!(h.get("host").is_none(), "host 必须剥离");
        assert!(h.get("connection").is_none());
        assert!(h.get("keep-alive").is_none());
        assert!(h.get("x-custom-hop").is_none(), "connection 指名头要剥");
        assert!(h.get("x-another-hop").is_none(), "多条 connection 行都要解析");
        assert!(h.get("proxy-authorization").is_none(), "代理认证不进源站");
        assert_eq!(h.get("authorization").unwrap(), "Bearer real", "源站认证保留");
        assert_eq!(h.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn response_strip_removes_connection_specific() {
        let mut h = http::HeaderMap::new();
        h.insert("connection", "close".parse().unwrap());
        h.insert("keep-alive", "timeout=30".parse().unwrap());
        h.insert("transfer-encoding", "chunked".parse().unwrap());
        h.insert("proxy-authenticate", "Basic realm=p".parse().unwrap());
        h.insert("content-type", "text/event-stream".parse().unwrap());
        h.insert("content-length", "42".parse().unwrap());
        strip_response_hop_by_hop(&mut h);
        assert!(h.get("connection").is_none(), "上游连接意图不传播");
        assert!(h.get("keep-alive").is_none());
        assert!(h.get("transfer-encoding").is_none());
        assert!(h.get("proxy-authenticate").is_none());
        assert!(h.get("content-type").is_some(), "端到端头保留");
        assert!(h.get("content-length").is_some(), "长度信息保留");
    }
}
