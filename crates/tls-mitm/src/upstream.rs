//! 上游连接（81 号 Per-Flow 1:1 重构）：一条客户端流 = 一条上游 TCP/TLS 连接。
//!
//! 出网原则（2026-12-03 用户两次裁定）：**LIS 对代理零感知**——
//! 不读环境变量、不读系统代理设置、自身无任何代理配置。
//! 生产路径永远直连（普通 `TcpStream::connect`）。出网是否经过代理
//! 由**网络层**决定（例如 clash TUN 模式在 IP 层路由全机流量），
//! 那是用户与网络环境的事，与 LIS 无关。
//!
//! 透明性铁律（81 号）：
//! - 原应用在 connect() 前已做完 DNS 与 Happy Eyeballs——NE 给我们的就是
//!   它选定的 `SocketAddr`。Direct 腿带 `pin` 时**只连该地址，绝不重做 DNS**
//!   （79 号根因：SNI 覆盖 IP → 重解析 → 踩坏地址 → 10s 掐死）。
//! - Direct 建连**无超时**（OS 默认 ~75s，与直连同语义；79 号教训：超时是
//!   透明性的敌人）。代理腿仅保留 75s 兜底防泄漏（对齐 OS keepinit）。
//! - 上游 TLS 的 SNI 与 ALPN 原样来自客户端 ClientHello，不由 LIS 拍脑袋。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::RootCertStore;
use tokio_rustls::rustls::pki_types::ServerName;

/// 出网模式。
///
/// `ViaHttpProxy`/`ViaSocks5` **仅**保留给入口腿还原的出网路径
/// （原应用连的就是本机代理，透明捕获保存原始路径，19 号），
/// 不存在任何生产代码路径会主动构造它们。
#[derive(Clone, Debug)]
pub enum Egress {
    Direct,
    ViaHttpProxy(SocketAddr),
    ViaSocks5(SocketAddr),
}

/// 代理腿握手兜底上限（对齐 macOS `net.inet.tcp.keepinit` ~75s）。
/// 仅用于防泄漏；Direct 腿无任何超时。
const PROXY_HANDSHAKE_GUARD: Duration = Duration::from_secs(75);

type BoxErr = Box<dyn std::error::Error + Send + Sync>;

/// 打开一条到目标的上游 TCP 连接（每流一次，绝不复用跨流）。
///
/// - `pre`：入口已建好的**端到端就绪**连接（81 号 TCP 延迟 open + 83 号
///   verbatim 隧道握手）——直接用，**绝不再发第二次 connect、不再做代理
///   握手**（Direct 腿 = 到最终目标的裸 TCP；代理腿 = CONNECT/SOCKS5
///   已由入口与真实代理完成、收到 200 后的隧道）
/// - `Direct` + `pin`：只连原应用选定的 `SocketAddr`（无 DNS、无超时）
/// - `Direct` 无 `pin`：罕见的未解析目标——按 `(host, port)` 连（无超时）
/// - 代理腿（无 `pre` 的回退路径）：连代理地址并完成 `CONNECT` / SOCKS5
///   握手（75s 兜底；此时无法 verbatim 中继代理应答——回退专用）
pub async fn open_tcp(
    egress: &Egress,
    host: &str,
    port: u16,
    pin: Option<SocketAddr>,
    pre: Option<TcpStream>,
) -> Result<TcpStream, BoxErr> {
    let started = std::time::Instant::now();
    tracing::info!(
        "TUNNEL: {} port={} egress={:?} pin={:?} pre={}",
        host,
        port,
        egress,
        pin,
        pre.is_some()
    );
    let stream = match pre {
        // 1:1：入口已建好（直连目标或已与真实代理完成握手的隧道）——
        // 零额外 connect、零额外握手
        Some(mut s) => {
            s.set_nodelay(true).ok();
            s
        }
        None => match egress {
            Egress::Direct => match pin {
                // 1:1：原应用选好的 IP 直连——单地址单连接，OS 默认超时
                Some(addr) => TcpStream::connect(addr).await?,
                None => TcpStream::connect((host, port)).await?,
            },
            Egress::ViaHttpProxy(proxy) => {
                let tcp = TcpStream::connect(proxy).await?;
                let s = tokio::time::timeout(
                    PROXY_HANDSHAKE_GUARD,
                    connect_via_http_proxy(tcp, host, port),
                )
                .await
                .map_err(|_| -> BoxErr {
                    "代理 CONNECT 握手超时（75s 兜底）".into()
                })??;
                // TCP_NODELAY：代理隧道与直连同语义（小包 SSE 不被 Nagle 拖慢）
                s.set_nodelay(true).ok();
                s
            }
            Egress::ViaSocks5(proxy) => {
                let s = tokio::time::timeout(PROXY_HANDSHAKE_GUARD, async {
                    let mut s = TcpStream::connect(proxy).await?;
                    socks5_handshake(&mut s, host, port).await?;
                    Ok::<TcpStream, BoxErr>(s)
                })
                .await
                .map_err(|_| -> BoxErr { "SOCKS5 握手超时（75s 兜底）".into() })??;
                s.set_nodelay(true).ok();
                s
            }
        },
    };
    tracing::info!(
        "TUNNEL_OK: {}:{} ({}ms)",
        host,
        port,
        started.elapsed().as_millis()
    );
    Ok(stream)
}

/// 经本机 HTTP 代理建隧道：CONNECT → 状态行第 2 字段精确判 200
/// （81 号：修 `contains(" 200 ")` 把 `HTTP/1.1 2000` 也放过的瑕疵）。
/// 入参 `s` 为已连到代理的 TCP（入口预建或本函数调用方自连）。
async fn connect_via_http_proxy(
    mut s: TcpStream,
    host: &str,
    port: u16,
) -> Result<TcpStream, BoxErr> {
    let req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
    s.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        s.read_exact(&mut byte).await?;
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if buf.len() > 8192 {
            return Err("proxy CONNECT 响应过大".into());
        }
    }
    let head = String::from_utf8_lossy(&buf);
    // 状态行 = `HTTP/1.x <code> ...`——只认第 2 个字段等于 200
    let status_ok = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .is_some_and(|code| code == "200");
    if !status_ok {
        return Err(format!("proxy CONNECT 失败: {}", head.lines().next().unwrap_or("")).into());
    }
    Ok(s)
}

/// SOCKS5 客户端握手（RFC 1928，无认证）：
/// greeting → 选法 → CONNECT(域名优先 ATYP=03) → 应答。之后为裸 TCP。
///
/// 只是 `pre == None` 时的无状态兜底。正常路径上 SOCKS5 的协商（含 101 号的
/// 用户名/密码认证）已在 `transport::socks5` 里对着真实代理做完，建好的隧道经
/// `pre` 传入——这里拿不到凭据，也不会被走到。
async fn socks5_handshake(s: &mut TcpStream, host: &str, port: u16) -> Result<(), BoxErr> {
    // ① 打招呼：支持无认证
    s.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut rep = [0u8; 2];
    s.read_exact(&mut rep).await?;
    if rep[0] != 0x05 || rep[1] != 0x00 {
        return Err(format!("SOCKS5 拒绝无认证（{rep:?}）").into());
    }
    // ② CONNECT：域名优先（代理负责解析——我们不做 DNS）
    let mut req = vec![0x05, 0x01, 0x00, 0x03];
    req.push(host.len() as u8);
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req).await?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await?;
    if head[1] != 0x00 {
        return Err(format!("SOCKS5 CONNECT 失败（rep={}）", head[1]).into());
    }
    let skip = match head[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut l = [0u8; 1];
            s.read_exact(&mut l).await?;
            l[0] as usize + 2
        }
        other => return Err(format!("SOCKS5 应答 ATYP 未知（{other:#x}）").into()),
    };
    let mut rest = vec![0u8; skip];
    s.read_exact(&mut rest).await?;
    Ok(())
}

/// 系统根缓存（进程级一次加载）。
static NATIVE_ROOTS: std::sync::OnceLock<RootCertStore> = std::sync::OnceLock::new();

fn native_roots() -> &'static RootCertStore {
    NATIVE_ROOTS.get_or_init(|| {
        let mut roots = RootCertStore::empty();
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(cert);
        }
        roots
    })
}

/// 在**已连通**的 TCP 上完成上游 TLS 握手。
///
/// - `host`：SNI + 证书校验名（原应用的 SNI；IP 字面量 → IpAddress，不发 SNI）
/// - `alpn`：客户端 ClientHello 的 offers 过滤结果（原样透传，不拍脑袋）
/// - `roots`：`None` = 系统根（与原应用同信任源）；测试可注入受控根
///
/// 返回 (TLS 流, 协商出的 ALPN)。
pub async fn tls_connect(
    tcp: TcpStream,
    host: &str,
    alpn: &[Vec<u8>],
    roots: Option<&RootCertStore>,
) -> anyhow::Result<(TlsStream<TcpStream>, Option<Vec<u8>>)> {
    let roots = roots.unwrap_or_else(|| native_roots());
    let mut config = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| anyhow::anyhow!("上游 TLS 版本配置失败: {e}"))?
    .with_root_certificates(roots.clone())
    .with_no_client_auth();
    config.alpn_protocols = alpn.to_vec();

    let server_name = ServerName::try_from(host.to_string())
        .map_err(|e| anyhow::anyhow!("上游主机名无法作为 SNI（{host}）: {e}"))?;
    let connector = TlsConnector::from(Arc::new(config));
    let stream = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| anyhow::anyhow!("上游 TLS 握手失败（{host}）: {e}"))?;
    let alpn_chosen = stream.get_ref().1.alpn_protocol().map(Vec::from);
    Ok((stream, alpn_chosen))
}
