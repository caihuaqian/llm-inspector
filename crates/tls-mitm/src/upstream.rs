//! 上游连接器（09 号）：系统根证书 + http1/http2 ALPN。
//!
//! 出网原则（2026-12-03 用户两次裁定）：**LIS 对代理零感知**——
//! 不读环境变量、不读系统代理设置、自身无任何代理配置。
//! 生产路径永远直连（普通 `TcpStream::connect`）。出网是否经过代理
//! 由**网络层**决定（例如 clash TUN 模式在 IP 层路由全机流量），
//! 那是用户与网络环境的事，与 LIS 无关。

use std::future::Future;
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
/// `ViaHttpProxy`/`ViaSocks5` **仅**保留给入口腿还原的出网路径（[`connector_with`]），
/// 不存在任何生产代码路径会主动构造它们（透明捕获保存原始路径，19 号）。
#[derive(Clone, Debug)]
pub enum Egress {
    Direct,
    ViaHttpProxy(std::net::SocketAddr),
    ViaSocks5(std::net::SocketAddr),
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
            tracing::info!("TUNNEL: {} port={} egress={:?}", host, uri.port_u16().unwrap_or(443), egress);
            let port = uri
                .port_u16()
                .unwrap_or(if uri.scheme_str() == Some("http") {
                    80
                } else {
                    443
                });
            let stream = connect(&egress, &host, port).await?;
            tracing::info!("TUNNEL_OK: {}:{}", host, port);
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
        Egress::ViaSocks5(proxy) => {
            let mut s = TcpStream::connect(proxy).await?;
            socks5_handshake(&mut s, &host, port).await?;
            Ok(s)
        }
    }
}

/// SOCKS5 客户端握手（RFC 1928，无认证）：
/// greeting → 选法 → CONNECT(域名优先 ATYP=03) → 应答。之后为裸 TCP。
async fn socks5_handshake(
    s: &mut TcpStream,
    host: &str,
    port: u16,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // ① 打招呼：支持无认证
    s.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut rep = [0u8; 2];
    s.read_exact(&mut rep).await?;
    if rep[0] != 0x05 || rep[1] != 0x00 {
        return Err(format!("SOCKS5 代理不接受无认证（method={:#x}）", rep[1]).into());
    }
    // ② CONNECT 请求：域名能用 ATYP=03 就用（IP 字面量走 01/04）
    let mut req = vec![0x05, 0x01, 0x00];
    if let Ok(v4) = host.parse::<std::net::Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&v4.octets());
    } else if let Ok(v6) = host.parse::<std::net::Ipv6Addr>() {
        req.push(0x04);
        req.extend_from_slice(&v6.octets());
    } else {
        let name = host.as_bytes();
        if name.len() > 255 {
            return Err("SOCKS5 目标域名超长".into());
        }
        req.push(0x03);
        req.push(name.len() as u8);
        req.extend_from_slice(name);
    }
    req.extend_from_slice(&port.to_be_bytes());
    s.write_all(&req).await?;
    // ③ 应答：VER REP RSV ATYP + ADDR(最大 16+2) + PORT
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Err("非 SOCKS5 应答".into());
    }
    if head[1] != 0x00 {
        return Err(format!("SOCKS5 CONNECT 被拒（REP={:#x}）", head[1]).into());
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

/// 构建上游连接器（系统根 + `[h2, http/1.1]` ALPN + **永远直连**）。
pub fn upstream_connector() -> anyhow::Result<HttpsConnector<TunnelConnector>> {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        roots.add(cert).context("解析系统根证书失败")?;
    }
    Ok(connector_with(roots, Egress::Direct))
}

/// 测试钩子：自定义信任根 + 出网方式（e2e 专用；生产路径恒为 Direct）。
pub fn connector_with(roots: RootCertStore, egress: Egress) -> HttpsConnector<TunnelConnector> {
    let mut config = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("上游 TLS 版本配置失败")
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()]; // 方案 C 诊断中：spike 已证裸 H2 过隧道无问题，复测产品路径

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
