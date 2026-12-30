//! Per-Flow 1:1 上游连接（81 号）：一条客户端流 = 一条独享上游连接。
//!
//! 取代旧的跨流全局 `hyper::Client` 连接池（`UpstreamFactory`，已删）：
//! 全局池吞掉原应用的连接边界——原应用断旧连开新连自救，全局池却可能
//! 把死连接塞给它；原应用关了流，池还留着连接 90s。Per-Flow 1:1 后
//! 跨流死池问题直接归零；同连接内 keep-alive 由 hyper 自然复用（原语义）。
//!
//! 协议由上游实际选定的 ALPN 决定（h2 ↔ h2 / h1 ↔ h1，不跨协议强转）。

use std::net::SocketAddr;
use std::sync::Arc;

use hyper::body::Incoming;
use hyper::client::conn::{http1, http2};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::sync::Mutex;
use tokio_rustls::rustls::RootCertStore;

use crate::forward::{BoxedBody, ProxyLeg};
use llm_inspector_tls_mitm::upstream::{Egress, open_tcp, tls_connect};

/// LIS 能服务的 ALPN（客户端 offers 的过滤集）。
const SERVABLE_ALPN: [&[u8]; 2] = [b"h2", b"http/1.1"];

/// 一条流的上游目标（由入口腿还原）。
pub struct UpstreamSpec {
    /// `http` / `https`（决定是否做上游 TLS）。
    pub scheme: String,
    /// 目标主机（TLS 的 SNI / 代理 CONNECT 的目标；端口见 `port`）。
    pub host: String,
    pub port: u16,
    /// 入口腿（直连 / 本机 HTTP 代理 / 本机 SOCKS5）。
    pub leg: ProxyLeg,
    /// 原应用选定的直连地址（NE 已解析；Direct 腿绝不重做 DNS）。
    pub pin: Option<SocketAddr>,
    /// 客户端 ClientHello 的 ALPN offers（原样透传给上游）。
    pub alpn_offers: Vec<String>,
    /// 受控信任根（测试注入；生产 None = 系统根）。
    pub roots: Option<RootCertStore>,
    /// 入口预建的上游 TCP（81 号 TCP 延迟 open；None = 此处自连）。
    pub pre: Option<tokio::net::TcpStream>,
}

/// 过滤客户端 ALPN offers → 上游通告集（保序，只留我们能服务的）。
pub fn servable_alpn(offers: &[String]) -> Vec<Vec<u8>> {
    offers
        .iter()
        .filter(|p| {
            SERVABLE_ALPN
                .iter()
                .any(|s| p.as_bytes().eq_ignore_ascii_case(s))
        })
        .map(|p| p.as_bytes().to_vec())
        .collect()
}

/// 一条独享的上游连接（h1 或 h2，按上游选定 ALPN）。
///
/// `Clone` 仅共享同一连接（服务闭包按请求取用）——绝不用于跨流共享。
/// 104 号：携带 `closed_rx` 生命周期信号——上游 `conn.await` 一旦退出（如
/// Cloudflare/GFE 空闲发 GOAWAY 或代理断流），客户端侧 `serve_observed`
/// 立即触发 `graceful_shutdown()` 发 H2 `GOAWAY(NO_ERROR)` 收尾，根除客户端
/// 连接池长期滞留"僵尸 H2 连接"导致连续 `ERR_HTTP2_PROTOCOL_ERROR` 的缺陷。
pub struct UpstreamHandle {
    tx: TxKind,
    closed_tx: Arc<tokio::sync::watch::Sender<bool>>,
    closed_rx: tokio::sync::watch::Receiver<bool>,
    /// 连接驱动任务（drop 不取消——连接随最后请求结束自然关闭）。
    _driver: Arc<tokio::task::JoinHandle<()>>,
}

impl Clone for UpstreamHandle {
    fn clone(&self) -> Self {
        UpstreamHandle {
            tx: self.tx.clone(),
            closed_tx: Arc::clone(&self.closed_tx),
            closed_rx: self.closed_rx.clone(),
            _driver: Arc::clone(&self._driver),
        }
    }
}

#[derive(Clone)]
enum TxKind {
    /// H1 `SendRequest` 非 `Clone` 且连接内串行——由 `Mutex` 串行化 `ready + send_request`。
    H1(Arc<Mutex<http1::SendRequest<BoxedBody>>>),
    /// H2 `SendRequest` 原生 `Clone` 支持单连接多路复用——无锁并发 `ready + send_request`。
    H2(http2::SendRequest<BoxedBody>),
}

impl UpstreamHandle {
    /// 等待上游连接终止（收到上游 GOAWAY 后排空、EOF 或底层错误断开）。
    /// 若调用时上游已终止则立即返回。
    pub async fn wait_closed(&self) {
        let mut rx = self.closed_rx.clone();
        if *rx.borrow_and_update() {
            return;
        }
        let _ = rx.changed().await;
    }

    /// 主动标记上游连接已不可用（如 `ready()` / `send_request()` 发现连接已断），
    /// 促使客户端侧立即发 GOAWAY 收尾，避免继续接新 Stream。
    pub fn mark_closed(&self) {
        let _ = self.closed_tx.send(true);
    }

    /// 订阅上游连接关闭状态（供转发侧 `Tee` 在中途 drop 时判定断流归属）。
    pub fn closed_rx(&self) -> tokio::sync::watch::Receiver<bool> {
        self.closed_rx.clone()
    }

    /// 发一个请求（keep-alive 复用同一条连接；h2 支持连接内并发流）。
    ///
    /// 1:1 协议形态（81 号 + 104 号）：
    /// - **h1 上游**：先 `ready().await`，origin-form 请求行 + **原样保留应用的 Host 头**
    ///   （h2 客户端腿无 Host 时按 :authority 补）
    /// - **h2 上游**：clone 句柄无锁 `ready().await`（遵守 hyper 1.x SendRequest 契约，
    ///   防止浏览器单连接突发数十并发 Stream 时因未就绪报错），absolute URI
    ///   （:scheme/:authority 伪头）+ `Version::HTTP_2` + 剥 Host 头
    pub async fn send(
        &self,
        mut req: hyper::Request<BoxedBody>,
    ) -> Result<hyper::Response<Incoming>, String> {
        match &self.tx {
            TxKind::H1(h1) => {
                let mut tx = h1.lock().await;
                if let Err(e) = tx.ready().await {
                    if tx.is_closed() {
                        self.mark_closed();
                    }
                    return Err(e.to_string());
                }
                let authority = req.uri().authority().map(|a| a.as_str().to_string());
                // origin-form：只留 path_and_query（与应用直连 h1 同形态）
                if let Some(pq) = req.uri().path_and_query() {
                    if let Ok(uri) = http::Uri::builder().path_and_query(pq.as_str()).build() {
                        *req.uri_mut() = uri;
                    }
                }
                // Host 缺失（h2 客户端腿：伪头被 hyper 吃掉）→ 按 authority 补
                if !req.headers().contains_key(http::header::HOST) {
                    if let Some(authority) = authority {
                        if let Ok(v) = http::HeaderValue::from_str(&authority) {
                            req.headers_mut().insert(http::header::HOST, v);
                        }
                    }
                }
                *req.version_mut() = hyper::Version::HTTP_11;
                let fut = tx.send_request(req);
                drop(tx);
                match fut.await {
                    Ok(res) => Ok(res),
                    Err(e) => {
                        if e.is_closed() || e.is_canceled() {
                            self.mark_closed();
                        }
                        Err(e.to_string())
                    }
                }
            }
            TxKind::H2(h2) => {
                let mut tx = h2.clone();
                if let Err(e) = tx.ready().await {
                    if tx.is_closed() {
                        self.mark_closed();
                    }
                    return Err(e.to_string());
                }
                // absolute URI 已含 :authority；Host 头双发会 mismatch，剥
                req.headers_mut().remove(http::header::HOST);
                *req.version_mut() = hyper::Version::HTTP_2;
                match tx.send_request(req).await {
                    Ok(res) => Ok(res),
                    Err(e) => {
                        if tx.is_closed() || e.is_closed() || e.is_canceled() {
                            self.mark_closed();
                        }
                        Err(e.to_string())
                    }
                }
            }
        }
    }
}

/// 建立一条 1:1 上游连接：TCP（pre/pin 优先）→ 可选 TLS（SNI/ALPN 透传）→ h1/h2。
///
/// 返回 (连接句柄, 上游选定的 ALPN)。上层用选定 ALPN 对齐客户端腿的通告，
/// 保证 H1↔H1 / H2↔H2。
pub async fn connect_upstream(
    mut spec: UpstreamSpec,
) -> anyhow::Result<(UpstreamHandle, Option<String>)> {
    let egress = match spec.leg {
        ProxyLeg::Direct => Egress::Direct,
        ProxyLeg::HttpProxy(addr) => Egress::ViaHttpProxy(addr),
        ProxyLeg::Socks5(addr) => Egress::ViaSocks5(addr),
    };
    let tcp = open_tcp(&egress, &spec.host, spec.port, spec.pin, spec.pre.take())
        .await
        .map_err(|e| anyhow::anyhow!("上游 TCP: {e}"))?;

    if spec.scheme == "https" {
        let alpn = servable_alpn(&spec.alpn_offers);
        let (tls, chosen) = tls_connect(tcp, &spec.host, &alpn, spec.roots.as_ref()).await?;
        let chosen_str = chosen
            .as_deref()
            .map(|a| String::from_utf8_lossy(a).into_owned());
        tracing::debug!("上游 ALPN 选定: {:?}", chosen_str);
        // 协议跟上游走（1:1）：h2 ↔ h2 / 其余 h1，绝不跨协议强转
        let handle = match chosen.as_deref() {
            Some(b"h2") => h2_handshake(tls).await?,
            _ => h1_handshake(tls).await?,
        };
        Ok((handle, chosen_str))
    } else {
        // 明文：只可能 h1（明文 h2 无 ALPN 协商机制，客户端也从不发起）
        let handle = h1_handshake(tcp).await?;
        Ok((handle, None))
    }
}

async fn h1_handshake<I>(io: I) -> anyhow::Result<UpstreamHandle>
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (tx, conn) = http1::handshake(TokioIo::new(io))
        .await
        .map_err(|e| anyhow::anyhow!("上游 h1 握手: {e}"))?;
    // with_upgrades：WS Upgrade 直接复用本连接（81 号 Step 3 的地基）
    let conn = conn.with_upgrades();
    let (closed_tx, closed_rx) = tokio::sync::watch::channel(false);
    let closed_tx = Arc::new(closed_tx);
    let notify = Arc::clone(&closed_tx);
    let driver = tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::debug!("上游 h1 连接结束: {e}");
        }
        let _ = notify.send(true);
    });
    Ok(UpstreamHandle {
        tx: TxKind::H1(Arc::new(Mutex::new(tx))),
        closed_tx,
        closed_rx,
        _driver: Arc::new(driver),
    })
}

async fn h2_handshake<I>(io: I) -> anyhow::Result<UpstreamHandle>
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut builder = http2::Builder::new(TokioExecutor::new());
    // gemini.google.com / chatgpt.com 等响应头 >16KB（巨型 cookie / CSP）——
    // h2 默认 max_frame_size=16384 会拒帧 RST（2026-12-05 实测）；
    // 104 号同步开启 adaptive_window 提升流式大响应吞吐
    builder
        .max_frame_size(1_048_576)
        .max_header_list_size(1_048_576)
        .adaptive_window(true);
    let (tx, conn) = builder
        .handshake(TokioIo::new(io))
        .await
        .map_err(|e| anyhow::anyhow!("上游 h2 握手: {e}"))?;
    let (closed_tx, closed_rx) = tokio::sync::watch::channel(false);
    let closed_tx = Arc::new(closed_tx);
    let notify = Arc::clone(&closed_tx);
    let driver = tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::debug!("上游 h2 连接结束: {e}");
        }
        let _ = notify.send(true);
    });
    Ok(UpstreamHandle {
        tx: TxKind::H2(tx),
        closed_tx,
        closed_rx,
        _driver: Arc::new(driver),
    })
}
