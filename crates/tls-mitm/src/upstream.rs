//! 上游连接器（09 号 + 出网链式适配）：系统根证书 + http1/http2 ALPN。
//!
//! 两种出网模式（`INSPECTOR_UPSTREAM_PROXY` 环境变量切换）：
//! - 未设置 / `direct`：直连目标（tokio 解析 + TCP）
//! - `host:port`：先 TCP 到该 HTTP 代理，发 `CONNECT host:port`，200 后隧道
//!   （本机国际出网受限的适配；透明场景的 SNI 由 URI host 保证，见 transport/explicit）
//!
//! 实现说明：hyper-rustls 的 `HttpsConnector::new` 接受自定义内层连接器，
//! 内层只负责"给一条到目标（或经隧道）的 TCP"，TLS/ALPN 统一由外层处理。

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Context;
use hyper::Uri;
use hyper_rustls::HttpsConnector;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::RootCertStore;
use tokio_rustls::rustls::pki_types::ServerName;
use tower_service::Service;

/// 出网模式。
///
/// 设计原则（2026-12-03 用户裁定）：**LIS 不携带代理配置**。出网是否走代理、
/// 走哪个代理，由环境表达（环境变量或 macOS 系统代理设置），用户自己选择；
/// LIS 只做"守法网民"——跟随环境。解析顺序（对齐 curl 语义）：
///
/// 1. `INSPECTOR_UPSTREAM_PROXY`：仅测试/调试强制覆盖（非产品配置）
/// 2. `ALL_PROXY` → `HTTPS_PROXY`/`HTTP_PROXY`（含小写变体）+ `NO_PROXY` 排除
/// 3. macOS 系统代理设置（`scutil --proxy`；PAC/SOCKS 不支持时告警跳过）
/// 4. 直连
///
/// `self_listen` 用于自环保护：解析出的代理若指向我们自己的监听地址则忽略
/// （链式部署中环境可能把 HTTPS_PROXY 指向 LIS 自身）。
#[derive(Clone, Debug)]
pub enum Egress {
    Direct,
    ViaHttpProxy(SocketAddr),
}

impl Egress {
    /// 按上述顺序解析当前生效的出网方式。启动时解析一次。
    pub fn resolve(self_listen: Option<SocketAddr>) -> Egress {
        // 1. 测试覆盖钩子
        if let Ok(v) = std::env::var("INSPECTOR_UPSTREAM_PROXY") {
            return match (v.as_str(), v.parse()) {
                ("", _) | ("direct", _) => Egress::Direct,
                (_, Ok(addr)) => Egress::guard(addr, self_listen, "INSPECTOR_UPSTREAM_PROXY"),
                (_, Err(_)) => {
                    tracing::warn!("INSPECTOR_UPSTREAM_PROXY 格式错误（{v}），忽略");
                    Self::from_standard_env(self_listen)
                }
            };
        }
        Self::from_standard_env(self_listen)
    }

    fn from_standard_env(self_listen: Option<SocketAddr>) -> Egress {
        if no_proxy_all() {
            return Egress::Direct;
        }
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        // 2. 标准环境变量（大小写各查一次）
        let candidate = env("ALL_PROXY")
            .or_else(|| env("all_proxy"))
            .or_else(|| env("HTTPS_PROXY"))
            .or_else(|| env("https_proxy"))
            .or_else(|| env("HTTP_PROXY"))
            .or_else(|| env("http_proxy"));
        if let Some(v) = candidate {
            if let Some(addr) = parse_proxy(&v) {
                return Egress::guard(addr, self_listen, "环境变量代理");
            }
            tracing::warn!("代理环境变量格式无法解析（{v}），继续查系统设置");
        }
        // 3. macOS 系统代理设置
        if let Some(addr) = system_https_proxy() {
            return Egress::guard(addr, self_listen, "系统代理设置");
        }
        Egress::Direct
    }

    fn guard(addr: SocketAddr, self_listen: Option<SocketAddr>, src: &str) -> Egress {
        if Some(addr) == self_listen {
            tracing::warn!("{src} 指向 LIS 自身监听地址（{addr}），忽略以避免自环");
            return Egress::Direct;
        }
        Egress::ViaHttpProxy(addr)
    }
}

/// `NO_PROXY` 是否为"全部禁用代理"（'*'）。目标级排除语义 15 号后按目标重审。
fn no_proxy_all() -> bool {
    ["NO_PROXY", "no_proxy"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| v.trim() == "*"))
}

/// 解析 `http://host:port` / `host:port`；SOCKS 不支持（告警并按无代理处理）。
fn parse_proxy(v: &str) -> Option<SocketAddr> {
    let v = v.trim();
    if v.starts_with("socks") {
        tracing::warn!("SOCKS 代理暂不支持（{v}），按无代理处理");
        return None;
    }
    let hostport = v.strip_prefix("http://").unwrap_or(v);
    let hostport = if hostport.contains(':') {
        hostport.to_string()
    } else {
        format!("{hostport}:1080")
    };
    match hostport.parse() {
        Ok(addr) => Some(addr),
        Err(_) => {
            tracing::warn!("代理地址无法解析：{v}");
            None
        }
    }
}

/// 读取 macOS 系统代理（`scutil --proxy`）。仅取 HTTPS/HTTP 代理；PAC/SOCKS 告警跳过。
fn system_https_proxy() -> Option<SocketAddr> {
    let out = std::process::Command::new("scutil")
        .arg("--proxy")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let get = |key: &str| -> Option<String> {
        text.lines().find_map(|l| match l.split_once(':') {
            Some((k, v)) if k.trim() == key => Some(v.trim().to_string()),
            _ => None,
        })
    };
    if get("ProxyAutoConfigEnable").as_deref() == Some("1") {
        tracing::warn!("系统代理为 PAC 模式，暂不支持，按直连处理");
        return None;
    }
    if get("SOCKSEnable").as_deref() == Some("1") {
        tracing::warn!("系统代理含 SOCKS，暂不支持（仅识别 HTTP/HTTPS 代理）");
    }
    for (en, host, port) in [
        ("HTTPSEnable", "HTTPSProxy", "HTTPSPort"),
        ("HTTPEnable", "HTTPProxy", "HTTPPort"),
    ] {
        if get(en).as_deref() == Some("1") {
            let Some(h) = get(host) else { continue };
            let Some(p) = get(port) else { continue };
            if let Some(addr) = parse_proxy(&format!("{h}:{p}")) {
                return Some(addr);
            }
        }
    }
    None
}

/// 内层连接器：按 Egress 给出一条到目标的 TCP（隧道模式下完成 CONNECT 握手）。
#[derive(Clone)]
pub struct TunnelConnector {
    egress: Egress,
}

impl Service<Uri> for TunnelConnector {
    type Response = TokioIo<TcpStream>;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let egress = self.egress.clone();
        Box::pin(async move {
            let host = uri.host().ok_or("URI 无 host")?.to_string();
            let port = uri
                .port_u16()
                .unwrap_or(if uri.scheme_str() == Some("http") {
                    80
                } else {
                    443
                });
            let stream = connect(&egress, &host, port).await?;
            Ok(TokioIo::new(stream))
        })
    }
}

async fn connect(
    egress: &Egress,
    host: &str,
    port: u16,
) -> Result<TcpStream, Box<dyn std::error::Error + Send + Sync>> {
    match egress {
        Egress::Direct => Ok(TcpStream::connect((host, port)).await?),
        Egress::ViaHttpProxy(proxy) => {
            let mut s = TcpStream::connect(proxy).await?;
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
            if !(head.starts_with("HTTP/1.") && head.contains(" 200 ")) {
                return Err(
                    format!("proxy CONNECT 失败: {}", head.lines().next().unwrap_or("")).into(),
                );
            }
            Ok(s)
        }
    }
}

/// 构建上游连接器（系统根 + `[h2, http/1.1]` ALPN + 环境感知出网，自环保护见 `Egress::resolve`）。
pub fn upstream_connector(
    self_listen: Option<SocketAddr>,
) -> anyhow::Result<HttpsConnector<TunnelConnector>> {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        roots.add(cert).context("解析系统根证书失败")?;
    }
    Ok(connector_with(roots, Egress::resolve(self_listen)))
}

/// 测试钩子：自定义信任根 + 出网方式。
pub fn connector_with(roots: RootCertStore, egress: Egress) -> HttpsConnector<TunnelConnector> {
    let mut config = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("上游 TLS 版本配置失败")
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    let resolver =
        |uri: &Uri| -> Result<ServerName<'static>, Box<dyn std::error::Error + Send + Sync>> {
            let host = uri.host().ok_or("URI 无 host")?;
            ServerName::try_from(host.to_string()).map_err(|e| Box::new(e) as _)
        };

    HttpsConnector::new(
        TunnelConnector { egress },
        Arc::new(config),
        false, // https_or_http
        Arc::new(resolver),
    )
}
