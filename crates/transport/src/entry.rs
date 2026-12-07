//! 捕获入口三分支（10 号）：`CapturedConnection` → 路由 → 观测转发。
//!
//! 首 bytes 判型（hudsucker `process_connect` 的形状，research/03）：
//! - `CONNECT ` → 代理协议流量（环回腿：agent→本机代理，19 号实测形态）
//! - `0x16 0x03` → TLS ClientHello（直连腿）
//! - 其他 → 明文 HTTP（如本机推理服务）
//!
//! 不可解密/无法处理 → 盲隧道透传（R05：不掐断、不谎报）。

use std::net::SocketAddr;
use std::sync::Arc;

use llm_inspector_capture_core::{CapturedConnection, Destination};
use llm_inspector_tls_mitm::{DynamicCertAuthority, accept_tls};
use llm_inspector_trace_model::FlowId;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;

use crate::forward::{UpstreamFactory, serve_observed};
use crate::forward::ProxyLeg;
use crate::observe::{ObsSink, SinkEvent};
use llm_inspector_trace_model::{
    Completeness, EndReason, FlowMeta, FlowRecord, IncompleteReason, ObsEvent,
};

/// 单 flow 观测字节预算默认值（契约 4）。
pub const DEFAULT_FLOW_BUDGET: u64 = 64 * 1024 * 1024;

/// 管道上下文（capture 会话每连接共享）。
/// 52 号观测闸：已接管连接的每个新请求开始时询问一次——
/// 返回 false = 该请求只转发不观测（规则移除后的"仅接管"态）。
/// None = 无闸（CLI/测试：观测全开）。同一请求内固定一份判定。
pub type ObsGate = std::sync::Arc<dyn Fn(u32, &str) -> bool + Send + Sync>;

pub struct PipelineCtx {
    pub authority: Arc<DynamicCertAuthority>,
    pub factory: UpstreamFactory,
    pub obs: ObsSink,
    /// 上游 WS 连接器（None = 默认 native roots；测试注入受控根）。
    pub ws_connector: Option<tokio_tungstenite::Connector>,
    /// 52 号观测闸（None = 全观测）。
    pub obs_gate: Option<ObsGate>,
}

/// 处理一条被捕获的连接直至结束（三分支路由 + 观测生命周期）。
pub async fn handle_captured(conn: CapturedConnection, ctx: Arc<PipelineCtx>) {
    let flow = FlowId(conn.id.0);
    let meta = flatten_meta(&conn);
    ctx.obs
        .emit_async(SinkEvent::Flow(ObsEvent::FlowStart { flow: meta }))
        .await;

    let mut peek = PeekIo::new(conn.stream);

    // 52 号：进程身份随流下传（观测闸按 (pid, 路径) 判定；代理腿无身份为 None）
    let proc_ident = conn
        .process
        .as_ref()
        .map(|p| (p.pid, p.name.clone().unwrap_or_default()));

    let outcome: std::result::Result<EndReason, String> = async {
        // 3 字节分诊（SOCKS5 greeting 最短 2 字节；HTTP 方法 ≥3）——peek(8) 会因
        // SOCKS 的 3 字节打招呼永远凑不满而挂死（2026-12-05 实测）
        let first = peek.peek(3).await.map_err(|e| format!("peek 失败: {e}"))?;
        if first.starts_with(b"CON") {
            handle_connect_flow(peek, &conn.destination, &ctx, flow, proc_ident).await
        } else if first.starts_with(&[0x16, 0x03]) {
            handle_tls_flow(peek, &conn.destination, &ctx, flow, proc_ident).await
        } else if is_socks5_greeting(&first) {
            // 26-P0：本地 SOCKS 代理腿（浏览器常配）。我们在代理服务器位置
            // 完成 SOCKS5 协商，解出目标后走既有 MITM 管线（与 CONNECT 腿同构）
            handle_socks5_flow(peek, &conn.destination, &ctx, flow, proc_ident).await
        } else {
            handle_plain_flow(peek, &conn.destination, &ctx, flow, proc_ident).await
        }
    }
    .await;

    let end_reason = match outcome {
        Ok(r) => r,
        Err(e) => EndReason::Error(e),
    };
    // 46 号：FlowBudget 已删（观测不因累计量降级）；A04——写成功才标 Complete
    // 由 14 号存储层判定，v1 管道侧默认 Complete。丢帧痕迹改由丢帧 marker 承担
    let completeness = Completeness::Complete;
    ctx.obs
        .emit_async(SinkEvent::Flow(ObsEvent::FlowEnd {
            flow,
            record: FlowRecord {
                end_reason,
                completeness,
            },
        }))
        .await;
}

/// CapturedConnection → FlowMeta（纯数据摊平，方向：上游→trace-model）。
fn flatten_meta(conn: &CapturedConnection) -> FlowMeta {
    FlowMeta {
        flow: FlowId(conn.id.0),
        pid: conn.process.as_ref().map(|p| p.pid),
        process_name: conn.process.as_ref().and_then(|p| p.name.clone()),
        destination: format!("{}:{}", conn.destination.host(), conn.destination.port()),
        scheme: "tcp".into(), // 入口层尚不知 scheme；三分支后在 HTTP 事件里补
        alpn: None,
    }
}

/// `CONNECT host:port HTTP/x` 流量：环回腿（agent→本机代理）。
async fn handle_connect_flow<S>(
    mut peek: PeekIo<S>,
    original_dest: &Destination,
    ctx: &Arc<PipelineCtx>,
    flow: llm_inspector_trace_model::FlowId,
    proc_ident: Option<(u32, String)>,
) -> std::result::Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // 读完整请求头：请求行 + 若干头行 + 空行（HTTP 语义；curl 的 CONNECT
    // 带 Host/Proxy-Connection 等头，必须全部消费掉才能见到 TLS ClientHello）
    let mut request_line: Option<String> = None;
    let mut total = 0usize;
    loop {
        let mut line = Vec::new();
        while !line.ends_with(b"\n") {
            let mut b = [0u8; 1];
            match peek.read_exact(&mut b).await {
                Ok(_) => line.push(b[0]),
                Err(e) => return Err(format!("读 CONNECT 头失败: {e}")),
            }
        }
        total += line.len();
        if total > 8192 {
            return Err("CONNECT 头过长".into());
        }
        let s = String::from_utf8_lossy(&line).into_owned();
        let trimmed = s.trim_end();
        if trimmed.is_empty() {
            break; // 空行 = 请求头结束
        }
        if request_line.is_none() {
            request_line = Some(trimmed.to_string());
        }
    }
    let line_str = request_line.ok_or("未见 CONNECT 请求行")?;
    let target = line_str
        .split_whitespace()
        .nth(1)
        .ok_or("CONNECT 行无目标")?
        .to_string();
    let (host, port) = target.rsplit_once(':').ok_or("CONNECT 目标无端口")?;
    let port: u16 = port.parse().map_err(|_| "端口无效")?;

    // 代理协议应答：agent 在收到 200 后才发送 TLS ClientHello——
    // 我们处于代理位置（flow 的收件人），必须维持协议（不改变目标行为）
    tokio::io::AsyncWriteExt::write_all(&mut peek, b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .map_err(|e| format!("回 CONNECT 200 失败: {e}"))?;

    let via = loopback_leg(original_dest).map(ProxyLeg::HttpProxy).unwrap_or(ProxyLeg::Direct);
    mitm_and_serve(peek, host, port, via, "https", ctx, flow, proc_ident).await
}

/// TLS 直连腿。
async fn handle_tls_flow<S>(
    peek: PeekIo<S>,
    dest: &Destination,
    ctx: &Arc<PipelineCtx>,
    flow: llm_inspector_trace_model::FlowId,
    proc_ident: Option<(u32, String)>,
) -> std::result::Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (host, port) = (dest.host(), dest.port());
    match mitm_and_serve(peek, &host, port, ProxyLeg::Direct, "https", ctx, flow, proc_ident).await {
        Err(e) if e.starts_with("TLS:") => {
            // MITM 失败（形如坏握手）。v1 如实记录错误结束；
            // 完整的"失败续传盲隧道"（含已缓冲字节回放）在 12 号实现（R05）。
            tracing::debug!(error = %e, "MITM 失败（12 号完善盲隧道续传）");
            Err(e)
        }
        other => other,
    }
}

/// 明文 HTTP（如本机推理）。
async fn handle_plain_flow<S>(
    peek: PeekIo<S>,
    dest: &Destination,
    ctx: &Arc<PipelineCtx>,
    flow: llm_inspector_trace_model::FlowId,
    proc_ident: Option<(u32, String)>,
) -> std::result::Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let authority = authority_str(&dest.host(), dest.port(), "http");
    serve_observed(
        peek,
        "http",
        authority,
        ProxyLeg::Direct,
        flow,
        ctx.obs.clone(),
        &ctx.factory,
        ctx.ws_connector.clone(),
        ctx.obs_gate.clone(),
        proc_ident,
    )
    .await
    .map_err(|e| format!("明文服务: {e}"))
    .map(|()| EndReason::Eof)
}

#[allow(clippy::too_many_arguments)]
async fn mitm_and_serve<S>(
    peek: PeekIo<S>,
    host: &str,
    port: u16,
    via: ProxyLeg,
    scheme: &str,
    ctx: &Arc<PipelineCtx>,
    flow: llm_inspector_trace_model::FlowId,
    proc_ident: Option<(u32, String)>,
) -> std::result::Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let intercepted = accept_tls(&ctx.authority, peek, Some(host))
        .await
        .map_err(|e| format!("TLS: {e}"))?;
    let authority = authority_str(&intercepted.server_name, port, scheme);
    serve_observed(
        intercepted.stream,
        scheme,
        authority,
        via,
        flow,
        ctx.obs.clone(),
        &ctx.factory,
        ctx.ws_connector.clone(),
        ctx.obs_gate.clone(),
        proc_ident,
    )
    .await
    .map_err(|e| format!("服务: {e}"))
    .map(|()| EndReason::Eof)
}

/// authority 归一：默认端口（http:80 / https:443）省略。
///
/// 原因（2026-12-05 agy 实测）：CONNECT 目的地带端口（host:443），拼进上游 URI 后
/// H2 `:authority` = "host:443"，而客户端请求的 host 头 = "host"——两者不一致
/// 属 RFC 9113 §8.3.1 的 mismatch，Google 前端（GFE）严格校验，直接
/// RST_STREAM(PROTOCOL_ERROR)。省略默认端口后 :authority 与 host 头一致。
fn authority_str(host: &str, port: u16, scheme: &str) -> String {
    match (scheme, port) {
        ("http", 80) | ("https", 443) => host.to_string(),
        _ => {
            // IPv6 字面量必须方括号包裹再拼端口（RFC 3986 §3.2.2）
            if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            }
        }
    }
}

fn loopback_leg(dest: &Destination) -> Option<SocketAddr> {
    match dest {
        Destination::Resolved(addr) if addr.ip().is_loopback() => Some(*addr),
        _ => None,
    }
}

/// SOCKS5 客户端打招呼识别：VER=5 + NMETHODS>=1 + 方法列表齐全。
/// （TLS ClientHello 是 0x16 0x03 开头、HTTP 是 ASCII——0x05 开头可安全判 SOCKS5）
fn is_socks5_greeting(buf: &[u8]) -> bool {
    buf.len() >= 2 && buf[0] == 0x05 && buf[1] >= 1
}

/// SOCKS5 代理腿（26-P0）：本地代理（原 TCP 目标）在此完成协商，
/// 解出真实目标（域名优先）后转 MITM。上游经原 SOCKS5 代理转发。
async fn handle_socks5_flow<S>(
    mut peek: PeekIo<S>,
    original_dest: &Destination,
    ctx: &Arc<PipelineCtx>,
    flow: llm_inspector_trace_model::FlowId,
    proc_ident: Option<(u32, String)>,
) -> std::result::Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // ① greeting：VER NMETHODS METHODS...（peek 已含，逐字节补齐剩余）
    let mut greeting = vec![0u8; 2];
    peek.read_exact(&mut greeting).await.map_err(|e| format!("SOCKS5 读 greeting: {e}"))?;
    let mut methods = vec![0u8; greeting[1] as usize];
    peek.read_exact(&mut methods).await.map_err(|e| format!("SOCKS5 读方法列表: {e}"))?;
    if !methods.contains(&0x00) {
        // 不支持无认证 → NO ACCEPTABLE METHODS，如实拒绝
        peek.write_all(&[0x05, 0xff]).await.ok();
        return Err("SOCKS5 客户端要求认证（不支持）".into());
    }
    peek.write_all(&[0x05, 0x00]).await.map_err(|e| format!("SOCKS5 选法应答: {e}"))?;

    // ② 请求：VER CMD RSV ATYP ADDR PORT
    let mut head = [0u8; 4];
    peek.read_exact(&mut head).await.map_err(|e| format!("SOCKS5 读请求头: {e}"))?;
    if head[1] != 0x01 {
        peek.write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await.ok();
        return Err(format!("SOCKS5 仅支持 CONNECT（CMD={:#x}）", head[1]).into());
    }
    let (host, port) = read_socks5_target(&mut peek, head[3]).await?;
    let (host, dest) = match host {
        SocksHost::Domain(name) => (name.clone(), Destination::Hostname(name, port)),
        SocksHost::Ip(ip) => (ip.to_string(), Destination::Resolved(SocketAddr::new(ip, port))),
    };

    // ③ 成功应答（BIND 地址无关紧要）
    peek.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .map_err(|e| format!("SOCKS5 成功应答: {e}"))?;

    tracing::debug!(%host, port, "SOCKS5 腿解出目标");
    let via = loopback_leg(original_dest).map(ProxyLeg::Socks5).unwrap_or(ProxyLeg::Direct);
    mitm_and_serve(peek, &host, port, via, "https", ctx, flow, proc_ident).await
}

enum SocksHost {
    Domain(String),
    Ip(std::net::IpAddr),
}

async fn read_socks5_target<S: AsyncRead + Unpin>(
    peek: &mut S,
    atyp: u8,
) -> std::result::Result<(SocksHost, u16), String> {
    use tokio::io::AsyncReadExt;
    let host = match atyp {
        0x01 => {
            let mut b = [0u8; 4];
            peek.read_exact(&mut b).await.map_err(|e| format!("SOCKS5 读 IPv4: {e}"))?;
            SocksHost::Ip(std::net::IpAddr::from(b))
        }
        0x04 => {
            let mut b = [0u8; 16];
            peek.read_exact(&mut b).await.map_err(|e| format!("SOCKS5 读 IPv6: {e}"))?;
            SocksHost::Ip(std::net::IpAddr::from(b))
        }
        0x03 => {
            let mut l = [0u8; 1];
            peek.read_exact(&mut l).await.map_err(|e| format!("SOCKS5 读域名长度: {e}"))?;
            let mut b = vec![0u8; l[0] as usize];
            peek.read_exact(&mut b).await.map_err(|e| format!("SOCKS5 读域名: {e}"))?;
            let name = String::from_utf8(b).map_err(|_| "SOCKS5 域名非 UTF-8".to_string())?;
            SocksHost::Domain(name)
        }
        other => return Err(format!("SOCKS5 ATYP 未知（{other:#x}）")),
    };
    let mut p = [0u8; 2];
    peek.read_exact(&mut p).await.map_err(|e| format!("SOCKS5 读端口: {e}"))?;
    Ok((host, u16::from_be_bytes(p)))
}

/// 盲隧道：与原始目的地裸中继（R05）。
/// 12 号接入 MITM 失败/非目标流量的续传路径（含已缓冲字节回放）。
#[allow(dead_code)]
pub async fn blind_tunnel<S>(
    mut stream: S,
    dest: &Destination,
) -> std::result::Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let addr = resolve_dest(dest)
        .await
        .map_err(|e| format!("解析目的地: {e}"))?;
    let mut tcp = TcpStream::connect(addr)
        .await
        .map_err(|e| format!("盲隧道连接: {e}"))?;
    tokio::io::copy_bidirectional(&mut stream, &mut tcp)
        .await
        .map_err(|e| format!("盲隧道中继: {e}"))?;
    Ok(EndReason::Eof)
}

async fn resolve_dest(dest: &Destination) -> std::io::Result<SocketAddr> {
    match dest {
        Destination::Resolved(a) => Ok(*a),
        Destination::Hostname(h, p) => {
            let mut addrs = tokio::net::lookup_host((h.as_str(), *p)).await?;
            addrs
                .next()
                .ok_or_else(|| std::io::Error::other(format!("hostname 无解析结果: {h}")))
        }
    }
}

// ---------- PeekIo：窥视不消费 ----------

pub struct PeekIo<S> {
    inner: S,
    buf: Vec<u8>,
    pos: usize,
}

impl<S> PeekIo<S> {
    pub fn new(inner: S) -> Self {
        PeekIo {
            inner,
            buf: Vec::new(),
            pos: 0,
        }
    }

    /// 读满 n 字节进缓冲（不消费）；EOF 时返回已读部分。
    pub async fn peek(&mut self, n: usize) -> std::io::Result<&[u8]>
    where
        S: AsyncRead + Unpin,
    {
        let mut chunk = [0u8; 256];
        while self.buf.len() < n {
            let r = self.inner.read(&mut chunk).await?;
            if r == 0 {
                break; // EOF
            }
            self.buf.extend_from_slice(&chunk[..r]);
        }
        Ok(&self.buf[..self.buf.len().min(n)])
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PeekIo<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = &mut *self;
        if this.pos < this.buf.len() {
            let n = (this.buf.len() - this.pos).min(buf.remaining());
            let start = this.pos;
            buf.put_slice(&this.buf[start..start + n]);
            this.pos += n;
            if this.pos == this.buf.len() {
                this.buf.clear();
                this.pos = 0;
            }
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PeekIo<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::result::Result<usize, std::io::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::result::Result<(), std::io::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::result::Result<(), std::io::Error>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod authority_tests {
    use super::authority_str;

    #[test]
    fn default_port_omitted_non_default_kept() {
        assert_eq!(authority_str("example.com", 443, "https"), "example.com");
        assert_eq!(authority_str("example.com", 80, "http"), "example.com");
        assert_eq!(authority_str("example.com", 8443, "https"), "example.com:8443");
        assert_eq!(authority_str("example.com", 8080, "http"), "example.com:8080");
    }

    #[test]
    fn ipv6_literal_bracketed_with_port() {
        assert_eq!(authority_str("2001:db8::1", 8443, "https"), "[2001:db8::1]:8443");
        // 默认端口的 IPv6 不拼端口，也就不需要括号
        assert_eq!(authority_str("2001:db8::1", 443, "https"), "2001:db8::1");
    }
}
