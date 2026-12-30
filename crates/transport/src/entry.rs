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
use llm_inspector_tls_mitm::upstream::{Egress, open_tcp};
use llm_inspector_tls_mitm::{
    DynamicCertAuthority, PrefixIo, complete_tls, inspect_client_hello, peek_hello,
    read_client_hello_records,
};
use crate::mitm_bypass::{BypassDecision, MitmBypassController};
use llm_inspector_trace_model::FlowId;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::net::TcpStream;

use crate::forward::ProxyLeg;
use crate::forward::serve_observed;
use crate::observe::{ObsSink, SinkEvent};
use crate::socks5;
use crate::upstream_conn::{UpstreamSpec, connect_upstream, servable_alpn};
use llm_inspector_trace_model::{Completeness, EndReason, FlowMeta, FlowRecord, ObsEvent};

/// 单 flow 观测字节预算默认值（契约 4）。
pub const DEFAULT_FLOW_BUDGET: u64 = 64 * 1024 * 1024;

/// 管道上下文（capture 会话每连接共享）。
/// 52 号观测闸：已接管连接的每个新请求开始时询问一次——
/// 返回 false = 该请求只转发不观测（规则移除后的"仅接管"态）。
/// None = 无闸（CLI/测试：观测全开）。同一请求内固定一份判定。
pub type ObsGate = std::sync::Arc<dyn Fn(u32, &str) -> bool + Send + Sync>;

pub struct PipelineCtx {
    pub authority: Arc<DynamicCertAuthority>,
    pub obs: ObsSink,
    /// 52 号观测闸（None = 全观测）。
    pub obs_gate: Option<ObsGate>,
    /// 验上游证书用的根。None = 系统根（与原应用同一个信任源，产品恒为 None）；
    /// 端到端用例用它让自签的 mock 上游受信。
    pub upstream_roots: Option<tokio_rustls::rustls::RootCertStore>,
    /// 123 号：TLS MITM 免解密绕过控制器（静态规则 + 握手证书拒签自动熔断器）。
    pub mitm_bypass: Arc<MitmBypassController>,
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
    // 81 号：入口预建的上游 TCP（应用 open 之前已对 OrigAddr 建好）——
    // 唯一一条上游连接的底层，绝不重连
    let pre = conn.preconnected;

    let outcome: std::result::Result<EndReason, String> = async {
        // 3 字节分诊（SOCKS5 greeting 最短 2 字节；HTTP 方法 ≥3）——peek(8) 会因
        // SOCKS 的 3 字节打招呼永远凑不满而挂死（2026-12-05 实测）
        let first = peek.peek(3).await.map_err(|e| format!("peek 失败: {e}"))?;
        if first.starts_with(b"CON") {
            handle_connect_flow(peek, &conn.destination, pre, &ctx, flow, proc_ident).await
        } else if first.starts_with(&[0x16, 0x03]) {
            handle_tls_flow(peek, &conn.destination, pre, &ctx, flow, proc_ident).await
        } else if socks5::is_greeting(&first) {
            // 26-P0：本地 SOCKS 代理腿（浏览器常配）。我们在代理服务器位置
            // 完成 SOCKS5 协商，解出目标后走既有观测管线（101 号：协商对着真实代理做）
            socks5::handle_flow(peek, &conn.destination, pre, &ctx, flow, proc_ident).await
        } else {
            handle_plain_flow(peek, &conn.destination, pre, &ctx, flow, proc_ident).await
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
///
/// 83 号任务二：**先与真实代理握手再回应用用**——CONNECT 请求字节原样
/// 转发给本机代理，代理的真实应答原样回给应用（200 才进 MITM；407 等
/// 失败语义如实传达，不再抢先伪造 200 Connection Established）。
#[allow(clippy::too_many_arguments)]
async fn handle_connect_flow<S>(
    mut peek: PeekIo<S>,
    original_dest: &Destination,
    pre: Option<TcpStream>,
    ctx: &Arc<PipelineCtx>,
    flow: llm_inspector_trace_model::FlowId,
    proc_ident: Option<(u32, String)>,
) -> std::result::Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // 读完整请求头：请求行 + 若干头行 + 空行（HTTP 语义）；**保留原始字节**
    // （verbatim 转发给真实代理——应用怎么发的就怎么转）
    let mut request_line: Option<String> = None;
    let mut raw = Vec::new();
    loop {
        let mut line = Vec::new();
        while !line.ends_with(b"\n") {
            let mut b = [0u8; 1];
            match peek.read_exact(&mut b).await {
                Ok(_) => line.push(b[0]),
                Err(e) => return Err(format!("读 CONNECT 头失败: {e}")),
            }
        }
        raw.extend_from_slice(&line);
        if raw.len() > 8192 {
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

    // 真实代理握手（75s 兜底）：verbatim 中继请求与应答
    let tunnel = relay_connect_to_proxy(&mut peek, original_dest, pre, &raw).await?;

    let via = loopback_leg(original_dest)
        .map(ProxyLeg::HttpProxy)
        .unwrap_or(ProxyLeg::Direct);
    mitm_1to1(
        peek,
        &host,
        port,
        None,
        Some(tunnel),
        via,
        "https",
        ctx,
        flow,
        proc_ident,
    )
    .await
}

/// 与真实本机代理完成 CONNECT 握手：请求/应答**字节级 verbatim 中继**。
///
/// - `pre`：入口预建的到代理 TCP（81 号延迟 open）；无则自连代理地址
/// - 代理应答原样回给应用；非 200 → 结束流（失败语义如实传达）
/// - 成功 → 返回已建隧道（端到端字节就绪，MITM 管道直接用）
async fn relay_connect_to_proxy<S>(
    peek: &mut PeekIo<S>,
    original_dest: &Destination,
    pre: Option<TcpStream>,
    raw_request: &[u8],
) -> std::result::Result<TcpStream, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let proxy_addr = match loopback_leg(original_dest) {
        Some(addr) => addr,
        // 非 loopback 目标的 CONNECT（罕见）——原样直转该地址
        None => match original_dest {
            Destination::Resolved(addr) => *addr,
            Destination::Hostname(_, _) => return Err("CONNECT 腿无代理地址（未解析目标）".into()),
        },
    };
    let mut tcp = match pre {
        Some(s) => s,
        None => TcpStream::connect(proxy_addr)
            .await
            .map_err(|e| format!("连代理 {proxy_addr} 失败: {e}"))?,
    };
    let tunnel = tokio::time::timeout(std::time::Duration::from_secs(75), async {
        tcp.write_all(raw_request).await?;
        // 应答头读到空行为止（CONNECT 应答无 body）
        let mut reply = Vec::new();
        let mut b = [0u8; 1];
        loop {
            tcp.read_exact(&mut b).await?;
            reply.push(b[0]);
            if reply.ends_with(b"\r\n\r\n") {
                break;
            }
            if reply.len() > 8192 {
                return Err(std::io::Error::other("代理 CONNECT 应答过大"));
            }
        }
        Ok::<_, std::io::Error>(reply)
    })
    .await
    .map_err(|_| "代理 CONNECT 握手超时（75s 兜底）".to_string())?
    .map_err(|e| format!("代理 CONNECT 握手: {e}"))?;

    // verbatim 回给应用（代理的真实应答——200 或 407/502 都原样）
    peek.write_all(&tunnel)
        .await
        .map_err(|e| format!("回 CONNECT 应答失败: {e}"))?;
    let head = String::from_utf8_lossy(&tunnel);
    let ok = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .is_some_and(|code| code == "200");
    if !ok {
        // 代理拒绝（407 等）——应用已收到真实应答，如实结束
        tracing::info!(
            "PROXY_CONNECT_REFUSED: {}",
            head.lines().next().unwrap_or("")
        );
        return Err(format!(
            "代理拒绝 CONNECT: {}",
            head.lines().next().unwrap_or("")
        ));
    }
    tcp.set_nodelay(true).ok();
    Ok(tcp)
}

/// TLS 直连腿。
async fn handle_tls_flow<S>(
    peek: PeekIo<S>,
    dest: &Destination,
    pre: Option<TcpStream>,
    ctx: &Arc<PipelineCtx>,
    flow: llm_inspector_trace_model::FlowId,
    proc_ident: Option<(u32, String)>,
) -> std::result::Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (host, port) = (dest.host(), dest.port());
    // 81 号：原应用已选好的 IP 不丢——Resolved 直连该 SocketAddr，
    // 绝不重做 DNS（79 号根因：SNI 覆盖掉 IP_OK → 重解析 → 踩坏 IP）
    let resolved = match dest {
        Destination::Resolved(addr) => Some(*addr),
        Destination::Hostname(_, _) => None,
    };
    match mitm_1to1(
        peek,
        &host,
        port,
        resolved,
        pre,
        ProxyLeg::Direct,
        "https",
        ctx,
        flow,
        proc_ident,
    )
    .await
    {
        Err(e) if e.starts_with("TLS:") => {
            // MITM 握手被拒签或中断：由 mitm_1to1 内部反馈至自动熔断器（123 号），
            // 后续重连自动转入 blind_relay 端到端裸透传（R05）。
            tracing::debug!(error = %e, "MITM 握手失败");
            Err(e)
        }
        other => other,
    }
}

/// 明文 HTTP（如本机推理）。
pub(crate) async fn handle_plain_flow<S>(
    peek: PeekIo<S>,
    dest: &Destination,
    pre: Option<TcpStream>,
    ctx: &Arc<PipelineCtx>,
    flow: llm_inspector_trace_model::FlowId,
    proc_ident: Option<(u32, String)>,
) -> std::result::Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let authority = authority_str(&dest.host(), dest.port(), "http");
    // 81 号：明文腿同样 1:1——流开始即对原目标建唯一一条上游连接
    // （Resolved 直连该 IP；失败 → 关流，客户端看到真实失败）
    let pin = match dest {
        Destination::Resolved(addr) => Some(*addr),
        Destination::Hostname(_, _) => None,
    };
    let spec = UpstreamSpec {
        scheme: "http".into(),
        host: dest.host(),
        port: dest.port(),
        leg: ProxyLeg::Direct,
        pin,
        alpn_offers: Vec::new(),
        roots: None,
        pre,
    };
    let connect_t0 = std::time::Instant::now();
    let (upstream, _chosen) = connect_upstream(spec)
        .await
        .map_err(|e| format!("上游: {e}"))?;
    let _ = ctx.obs.emit_try(SinkEvent::Flow(ObsEvent::UpstreamConnected {
        flow,
        connect_ms: connect_t0.elapsed().as_millis() as u64,
    }));
    serve_observed(
        peek,
        "http",
        authority,
        ProxyLeg::Direct,
        upstream,
        flow,
        ctx.obs.clone(),
        ctx.obs_gate.clone(),
        proc_ident,
    )
    .await
    .map_err(|e| format!("明文服务: {e}"))
    .map(|()| EndReason::Eof)
}

/// 83 号任务三 + 123 号：盲隧道——ClientHello 原始字节回放 + 双向裸中继。
///
/// 非 HTTP ALPN（webrtc 等）或命中 `mitm_bypass`（静态规则 / 证书拒签自动熔断）的
/// TLS 会话端到端属于应用与真实服务器：
/// 上游 TCP（直连 = `pre`/`pin`；代理腿 = 入口已建隧道 `pre`）拿到后，
/// 把应用的 ClientHello **逐字节**写进去，之后 `copy_bidirectional`。
/// 零观测（我们看不见明文）；连接生命周期与客户端流同生共死（1:1）。
#[allow(clippy::too_many_arguments)]
async fn blind_relay<S>(
    mut peek: PeekIo<S>,
    pre: Option<TcpStream>,
    pin: Option<SocketAddr>,
    host: &str,
    port: u16,
    via: &ProxyLeg,
    raw_hello: &[u8],
    reason_tag: &str,
) -> std::result::Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    use tokio::io::AsyncWriteExt;

    let egress = match via {
        ProxyLeg::Direct => Egress::Direct,
        ProxyLeg::HttpProxy(a) => Egress::ViaHttpProxy(*a),
        ProxyLeg::Socks5(a) => Egress::ViaSocks5(*a),
    };
    let mut tcp = open_tcp(&egress, host, port, pin, pre)
        .await
        .map_err(|e| format!("盲隧道上游: {e}"))?;
    tracing::info!("BLIND_TUNNEL: {}:{} {}（字节透传）", host, port, reason_tag);
    tcp.write_all(raw_hello)
        .await
        .map_err(|e| format!("盲隧道回放 ClientHello: {e}"))?;
    tokio::io::copy_bidirectional(&mut peek, &mut tcp)
        .await
        .map_err(|e| format!("盲隧道中继: {e}"))?;
    Ok(EndReason::Eof)
}

/// 81 号 Per-Flow 1:1 MITM 流水线（延迟 ServerHello）+ 83 号任务三盲隧道：
///
/// 0. **手工读全 ClientHello 原始字节**（rustls 不外露已消费字节；盲隧道
///    回放需要）→ 轻量解析 ALPN 做分叉判定
/// 1. 非 HTTP ALPN（如 webrtc）→ **盲隧道**：上游 TCP（直连 = pre/pin；
///    代理 = 入口已建隧道）回放 ClientHello 原始字节，之后双向裸中继——
///    TLS 会话端到端属于应用与真实服务器，LIS 全程只见字节
/// 2. peek ClientHello（**不向客户端发任何字节**，经 PrefixIo 回喂）→ 真 SNI/ALPN
/// 3. 上游先行：TLS（SNI/ALPN 原样透传）→ 得知上游实际选定的 ALPN
/// 4. 用与上游一致的 ALPN 完成对客户端的握手（H1↔H1 / H2↔H2，不跨协议强转）
/// 5. 在这对 1:1 连接上观测转发（同连接 keep-alive 自然复用）
///
/// 上游建连/TLS 失败 → 客户端从未收到我们的 ServerHello → 看到的是真实的
/// 连接失败（Chrome HTTPS-First 回退等自愈机制复活；probe.rs 已删除——
/// 上游是否说 TLS 由真实握手的结果决定，不再发额外探测连接）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn mitm_1to1<S>(
    mut peek: PeekIo<S>,
    host: &str,
    port: u16,
    pin: Option<SocketAddr>,
    pre: Option<TcpStream>,
    via: ProxyLeg,
    scheme: &str,
    ctx: &Arc<PipelineCtx>,
    flow: llm_inspector_trace_model::FlowId,
    proc_ident: Option<(u32, String)>,
) -> std::result::Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // ⓪ 读全 ClientHello 原始字节（分诊已保证 0x16 0x03；解析失败回落
    // MITM 路径由 rustls 产出如实错误）
    let raw_hello = read_client_hello_records(&mut peek)
        .await
        .map_err(|e| format!("TLS: 读 ClientHello 失败: {e}"))?;
    let parsed = inspect_client_hello(&raw_hello);

    // ① 83 号任务三：客户端显式声明我们不可服务的 ALPN → 盲隧道（1:1 字节透传）
    if let Some(summary) = &parsed {
        if !summary.alpn_offers.is_empty() && servable_alpn(&summary.alpn_offers).is_empty() {
            let tag = format!("non_http_alpn={:?}", summary.alpn_offers);
            return blind_relay(peek, pre, pin, host, port, &via, &raw_hello, &tag).await;
        }
    }

    // ①-b 123 号：静态 mitm_bypass 规则与证书拒签自动熔断旁路判定
    let effective_host = parsed
        .as_ref()
        .and_then(|s| s.sni.as_deref())
        .unwrap_or(host);
    let ch_fp = parsed.as_ref().map(|s| s.ch_fp).unwrap_or(0);
    let proc_name = proc_ident.as_ref().map(|(_, n)| n.as_str());
    let attempt_guard =
        match ctx
            .mitm_bypass
            .check_before_mitm(proc_name, effective_host, port, ch_fp)
        {
            BypassDecision::StaticRule(rule) => {
                let tag = format!("static_bypass(sni={effective_host}, rule={rule})");
                return blind_relay(peek, pre, pin, host, port, &via, &raw_hello, &tag).await;
            }
            BypassDecision::AutoCircuitOpen {
                reason,
                remaining_ms,
            } => {
                let tag = format!(
                    "auto_bypass(sni={effective_host}, ch_fp={ch_fp:016x}, rem={remaining_ms}ms, reason={reason})"
                );
                return blind_relay(peek, pre, pin, host, port, &via, &raw_hello, &tag).await;
            }
            BypassDecision::ProceedMitm(guard) => guard,
        };

    // ② peek ClientHello（peek 语义，零字节外发）——原始字节经 PrefixIo 回喂
    let hello = peek_hello(PrefixIo::new(raw_hello, peek))
        .await
        .map_err(|e| format!("TLS: {e}"))?;
    let sni = hello.sni.clone().unwrap_or_else(|| host.to_string());

    // ③ 上游先行（1:1 唯一一条连接；延迟 ServerHello 的前提）
    let spec = UpstreamSpec {
        scheme: scheme.to_string(),
        host: sni.clone(),
        port,
        leg: via,
        pin,
        pre,
        alpn_offers: hello.alpn_offers.clone(),
        roots: ctx.upstream_roots.clone(),
    };
    let connect_t0 = std::time::Instant::now();
    let (upstream, chosen) = match connect_upstream(spec).await {
        Ok(pair) => {
            let _ = ctx.obs.emit_try(SinkEvent::Flow(ObsEvent::UpstreamConnected {
                flow,
                connect_ms: connect_t0.elapsed().as_millis() as u64,
            }));
            pair
        }
        Err(e) => {
            let msg = e.to_string();
            attempt_guard.record_upstream_err(&msg);
            return Err(format!("上游: {msg}"));
        }
    };

    // ④ 延迟 ServerHello 收口：向客户端只通告上游选定的 ALPN（无选定 →
    // 不通告，h1）——上下游协议强制一致
    let offer: Vec<Vec<u8>> = chosen.map(|c| vec![c.into_bytes()]).unwrap_or_default();
    let intercepted = match complete_tls(&ctx.authority, hello, Some(host), &offer).await {
        Ok(ok) => {
            attempt_guard.record_success();
            ok
        }
        Err(e) => {
            let msg = e.to_string();
            attempt_guard.record_client_tls_err(&msg);
            return Err(format!("TLS: {msg}"));
        }
    };

    let authority = authority_str(&intercepted.server_name, port, scheme);
    serve_observed(
        intercepted.stream,
        scheme,
        authority,
        via,
        upstream,
        flow,
        ctx.obs.clone(),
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
        assert_eq!(
            authority_str("example.com", 8443, "https"),
            "example.com:8443"
        );
        assert_eq!(
            authority_str("example.com", 8080, "http"),
            "example.com:8080"
        );
    }

    #[test]
    fn ipv6_literal_bracketed_with_port() {
        assert_eq!(
            authority_str("2001:db8::1", 8443, "https"),
            "[2001:db8::1]:8443"
        );
        // 默认端口的 IPv6 不拼端口，也就不需要括号
        assert_eq!(authority_str("2001:db8::1", 443, "https"), "2001:db8::1");
    }
}
