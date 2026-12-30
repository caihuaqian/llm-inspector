//! 明文侧转发与观测 serve（入口无关，10 号起的管道基座）。
//!
//! 接收一条**已终结 TLS 的明文流**（或本就明文的流），在其上提供 h1/h2
//! 服务、tee 观测（旁路，不阻塞转发）、流式转发上游。入口（capture 后端）
//! 由 entry.rs 路由；本模块不监听任何端口（产品边界）。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use http_body_util::BodyExt;
use http_body_util::combinators::BoxBody;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as ServerBuilder;
use llm_inspector_trace_model::{Direction, FlowId, HttpObsEvent};

use crate::observe::{ObsSink, SinkEvent};
use crate::upstream_conn::UpstreamHandle;

pub type BoxedBody = BoxBody<Bytes, hyper::Error>;
/// 72 号：错误类型从 Infallible 放开——连接类上游失败要**断开客户端腿**
/// （返回 Err → hyper 掐连接 → 浏览器显示 ERR_EMPTY_RESPONSE/FAILED，
/// 诚实的"连不上"），而不是编造一个源站从未说过的 502。
/// 具体类型（不用 Box<dyn Error>）：service_fn 闭包的 Send 推断在
/// trait-object 错误下会 HRTB 失败（capture-macos 的 rt.spawn 编译报
/// "Send is not general enough: &ObsSink"）。
#[derive(Debug)]
pub struct UpstreamClosed(String);
impl std::fmt::Display for UpstreamClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for UpstreamClosed {}
pub type ResponseResult = std::result::Result<Response<BoxedBody>, UpstreamClosed>;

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

/// 在明文流上提供 h1/h2 服务、观测并转发，直到流关闭。
///
/// 81 号：`upstream` 是本流独享的 1:1 上游连接（入口在建连/握手对齐后
/// 传入）——连接生命周期与客户端流绑定，绝不跨流串池。
#[allow(clippy::too_many_arguments)]
pub async fn serve_observed<S>(
    stream: S,
    scheme: &str,
    authority: String,
    via: ProxyLeg,
    upstream: UpstreamHandle,
    flow: FlowId,
    obs: ObsSink,
    obs_gate: Option<crate::entry::ObsGate>,
    proc_ident: Option<(u32, String)>,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // 连接内请求序号（keep-alive 复用下的归属键；响应字节必须记回自己的 req）
    let req_counter = Arc::new(std::sync::atomic::AtomicU64::new(1));
    // 109 号：WS 升级后的字节桥任务。hyper 的服务端连接 future 在升级完成的
    // 那一刻就返回，但连接还在用——要等桥结束，本函数才返回（流才真正结束）
    let ws_bridge = Arc::new(std::sync::Mutex::new(None::<tokio::task::JoinHandle<()>>));
    let upstream_watcher = upstream.clone();
    // 留在闭包外面的一份：连接 future 结束后从它取桥任务
    let bridge_slot = Arc::clone(&ws_bridge);
    let service = service_fn(move |req: Request<Incoming>| {
        let upstream = upstream.clone();
        let ws_bridge = Arc::clone(&ws_bridge);
        let obs = obs.clone();
        let authority = authority.clone();
        let scheme = scheme.to_string();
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
            // 83 号：WS 升级同样走 1:1 连接（全量头转发）——请求准备与
            // 观测记录和普通请求完全一致，只差 Upgrade 必需件的回插
            let is_ws = crate::ws::is_ws_upgrade(&req);
            // strip 前留存 Upgrade 必需件原值（connection/upgrade 是逐跳头）
            let (ws_conn, ws_upgrade) = if is_ws {
                (
                    req.headers().get(http::header::CONNECTION).cloned(),
                    req.headers().get(http::header::UPGRADE).cloned(),
                )
            } else {
                (None, None)
            };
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
                scheme: scheme.clone(),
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
                None,
            );

            let uri = http::Uri::builder()
                .scheme(scheme.as_str())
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
            let mut req = Request::from_parts(parts, req_body);
            let req_info = format!("{} {}", req.method(), req.uri());
            tracing::info!("FORWARD_UP: {} via={:?}", req_info, via.addr());

            // 83 号：WS 升级——Upgrade 必需件（connection/upgrade）是逐跳头，
            // 上面剥掉了，此处回插（它们就是 Upgrade 语义的一部分）；
            // 客户端侧 hijack 句柄必须在 send 之前取走（随请求走）
            let on_client_upgrade = if is_ws {
                crate::ws::reinstate_upgrade_headers(req.headers_mut(), ws_conn, ws_upgrade);
                Some(hyper::upgrade::on(&mut req))
            } else {
                None
            };

            // 81 号 1:1：请求走本流独享的上游连接。任何失败 = 这条连接死了
            // （直连语义下原应用同样会看到连接错误，由它自己重试）——
            // 断开客户端腿，绝不合成 502。
            match upstream.send(req).await {
                Ok(res) => {
                    tracing::info!("RESPONSE_DOWN: {} for {}", res.status(), req_info);
                    // 83 号：WS 的 101——原样回传（accept/子协议是真实服务器
                    // 的计算结果），双侧 hijack 后帧桥；不走普通 tee
                    if res.status() == http::StatusCode::SWITCHING_PROTOCOLS {
                        // 观测面照常记下 101（协商出的扩展等响应头如实留档）；不影响转发
                        obs.emit_async(SinkEvent::Http(HttpObsEvent::ResponseStart {
                            flow,
                            req: req_n,
                            status: res.status().as_u16(),
                            headers: header_vec(res.headers()),
                        }))
                        .await;
                        return crate::ws::finish_ws_upgrade_1to1(
                            res,
                            on_client_upgrade,
                            flow,
                            obs,
                            &ws_bridge,
                        );
                    }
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
                    // s2c 的 Tee 在流结束时发 RequestComplete（结账信号）；中途被取消/断流则发 RequestAbort
                    let resp_body = tee_body(
                        body,
                        obs,
                        flow,
                        req_n,
                        true,
                        Direction::ServerToClient,
                        Some(upstream.closed_rx()),
                    );
                    Ok(Response::from_parts(parts, resp_body))
                }
                Err(e) => {
                    tracing::warn!("UPSTREAM_FAIL: {} err={} via={:?}", req_info, e, via);
                    // 104 号：在 H2 下仅返回 Err 只会让 hyper 发单流 RST_STREAM(INTERNAL_ERROR)，
                    // 不会关闭 H2 连接，导致浏览器连接池永久复用僵尸连接连续报 ERR_HTTP2_PROTOCOL_ERROR。
                    // 此处显式触发 mark_closed() 令外层立即向浏览器发 GOAWAY(NO_ERROR) 并断开连接。
                    upstream.mark_closed();
                    Err(UpstreamClosed(format!("upstream connection failed: {e}")))
                }
            }
        }
    });
    let mut builder = ServerBuilder::new(TokioExecutor::new());
    // 104 号：客户端侧 H2 帧长/头列表上限与上游侧（upstream_conn::h2_handshake）1MB 对齐，
    // 防止 chatgpt.com / gemini.google.com 巨型 Cookie / CSP 头在客户端腿触碰默认 16KB 拒帧。
    builder
        .http2()
        .max_frame_size(1_048_576)
        .max_header_list_size(1_048_576)
        .adaptive_window(true);
    let conn = builder.serve_connection_with_upgrades(TokioIo::new(stream), service);
    tokio::pin!(conn);

    // 104 号：上下游 1:1 生命周期联动——上游连接一旦退出（收到 GOAWAY / 空闲断开 / 故障），
    // 立即向客户端调 graceful_shutdown() 发 H2 GOAWAY(NO_ERROR) 摘除连接池，杜绝僵尸连接。
    //
    // 109 号透明性：WS 升级后上游的 HTTP 连接任务按协议正常结束，这不是"断开"——
    // 这时既不能关客户端，也不能报流结束，转去等字节桥（见函数末尾）。
    let mut shutdown_deadline: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    loop {
        tokio::select! {
            res = conn.as_mut() => {
                res.map_err(|e| anyhow::anyhow!("观测服务异常: {e}"))?;
                break;
            }
            _ = upstream_watcher.wait_closed(),
            if shutdown_deadline.is_none() && bridge_slot.lock().unwrap().is_none() => {
                tracing::debug!(flow = flow.0, "104 号：上游已断开，向客户端发送 GOAWAY / graceful_shutdown");
                conn.as_mut().graceful_shutdown();
                shutdown_deadline = Some(Box::pin(tokio::time::sleep(std::time::Duration::from_secs(10))));
            }
            _ = async {
                if let Some(d) = shutdown_deadline.as_mut() {
                    d.await;
                }
            }, if shutdown_deadline.is_some() => {
                if bridge_slot.lock().unwrap().is_some() {
                    // 上游结束的那一刻正好升级成了：取消这次超时，回去等桥
                    shutdown_deadline = None;
                    continue;
                }
                tracing::debug!(flow = flow.0, "104 号：上游断开后排空超时，强制关闭客户端流");
                break;
            }
        }
    }
    // WS 升级后 HTTP 服务到此为止，但连接还在用：桥结束时这条流才真正结束
    let bridge = bridge_slot.lock().unwrap().take();
    if let Some(bridge) = bridge {
        let _ = bridge.await;
    }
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
    // 注意：HOST 不在此剥——81 号 1:1：应用的 Host 头原样透传（h1 上游
    // 直接用它；h2 上游在 UpstreamHandle::send 里按伪头语义处理）。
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
    upstream_closed: Option<tokio::sync::watch::Receiver<bool>>,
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
        upstream_closed: Option<tokio::sync::watch::Receiver<bool>>,
        seq: AtomicU64,
        complete_sent: std::sync::atomic::AtomicBool,
        // 46 号丢帧 marker：try_send 失败置脏——结账时标 Truncated（不静默残缺）
        dropped: std::sync::atomic::AtomicBool,
    }
    impl<B> Tee<B> {
        /// 流结束信号：s2c 发 RequestComplete（请求-响应交换的结账信号——早于后续
        /// RequestStart 也照结不误）；c2s 发空 RequestChunk{fin:true}（137 号 H2：
        /// 双向流的请求半关，方言据此知道上行到此为止）。各只发一次。
        fn emit_complete_once(&mut self) {
            if self.complete_sent.swap(true, Ordering::Relaxed) {
                return;
            }
            let ev = if self.emit_complete {
                HttpObsEvent::RequestComplete {
                    flow: self.flow,
                    req: self.req,
                }
            } else if self.dir == Direction::ClientToServer {
                HttpObsEvent::RequestChunk {
                    flow: self.flow,
                    req: self.req,
                    seq: self.seq.fetch_add(1, Ordering::Relaxed),
                    bytes: Bytes::new(),
                    fin: true,
                }
            } else {
                return;
            };
            if self.obs.emit_try(SinkEvent::Http(ev)).is_err() {
                self.dropped.store(true, Ordering::Relaxed);
            }
        }

        fn emit_abort_once(&mut self, abort_source: &str) {
            if !self.emit_complete || self.complete_sent.swap(true, Ordering::Relaxed) {
                return;
            }
            let ev = HttpObsEvent::RequestAbort {
                flow: self.flow,
                req: self.req,
                abort_source: abort_source.to_string(),
            };
            if self.obs.emit_try(SinkEvent::Http(ev)).is_err() {
                self.dropped.store(true, Ordering::Relaxed);
            }
        }
    }
    impl<B> Drop for Tee<B> {
        fn drop(&mut self) {
            if self.emit_complete && !self.complete_sent.load(Ordering::Relaxed) {
                let source = if self
                    .upstream_closed
                    .as_ref()
                    .is_some_and(|rx| *rx.borrow())
                {
                    "upstream_error"
                } else {
                    "client_abort"
                };
                self.emit_abort_once(source);
            }
        }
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
                                fin: false,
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
                    // 响应体按长度收尾时（带 Content-Length），hyper 写满就把它丢掉、
                    // 不再 poll 我们，下面的"流结束"永远等不到：这里自己收尾。
                    // 不这样的话这类调用要等连接关闭才结案（2026-12-18 做 socks5 用例时发现）
                    if this.inner.is_end_stream() {
                        this.emit_complete_once();
                    }
                    std::task::Poll::Ready(Some(Ok(frame)))
                }
                std::task::Poll::Ready(Some(Err(e))) => {
                    this.emit_abort_once("upstream_error");
                    std::task::Poll::Ready(Some(Err(e)))
                }
                std::task::Poll::Ready(None) => {
                    this.emit_complete_once();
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
        upstream_closed,
        seq: AtomicU64::new(0),
        complete_sent: std::sync::atomic::AtomicBool::new(false),
        dropped: std::sync::atomic::AtomicBool::new(false),
    }
    .boxed()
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
        // 81 号：Host 原样透传（h1 上游直接用；h2 上游在 send 里剥）
        assert!(h.get("host").is_some(), "host 必须原样保留");
        assert!(h.get("connection").is_none());
        assert!(h.get("keep-alive").is_none());
        assert!(h.get("x-custom-hop").is_none(), "connection 指名头要剥");
        assert!(
            h.get("x-another-hop").is_none(),
            "多条 connection 行都要解析"
        );
        assert!(h.get("proxy-authorization").is_none(), "代理认证不进源站");
        assert_eq!(
            h.get("authorization").unwrap(),
            "Bearer real",
            "源站认证保留"
        );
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
