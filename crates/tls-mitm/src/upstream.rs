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
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::RootCertStore;
use tokio_rustls::rustls::pki_types::ServerName;
use tower_service::Service;
use hyper_util::rt::TokioIo;

/// 出网模式。
#[derive(Clone, Debug)]
pub enum Egress {
    Direct,
    ViaHttpProxy(SocketAddr),
}

impl Egress {
    /// 从环境变量读取：`INSPECTOR_UPSTREAM_PROXY`（空/`direct` = 直连）。
    pub fn from_env() -> Egress {
        match std::env::var("INSPECTOR_UPSTREAM_PROXY") {
            Ok(v) if !v.is_empty() && v != "direct" => match v.parse() {
                Ok(addr) => Egress::ViaHttpProxy(addr),
                Err(_) => {
                    tracing::warn!("INSPECTOR_UPSTREAM_PROXY 格式错误（{v}），回落直连");
                    Egress::Direct
                }
            },
            _ => Egress::Direct,
        }
    }
}

/// 内层连接器：按 Egress 给出一条到目标的 TCP（隧道模式下完成 CONNECT 握手）。
#[derive(Clone)]
pub struct TunnelConnector {
    egress: Egress,
}

impl Service<Uri> for TunnelConnector {
    type Response = TokioIo<TcpStream>;
    type Error = Box<dyn std::error::Error + Send + Sync>;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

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
            let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("http") { 80 } else { 443 });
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
                return Err(format!("proxy CONNECT 失败: {}", head.lines().next().unwrap_or("")).into());
            }
            Ok(s)
        }
    }
}

/// 构建上游连接器（系统根 + `[h2, http/1.1]` ALPN + 环境变量决定出网方式）。
pub fn upstream_connector() -> anyhow::Result<HttpsConnector<TunnelConnector>> {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        roots.add(cert).context("解析系统根证书失败")?;
    }
    Ok(connector_with(roots, Egress::from_env()))
}

/// 测试钩子：自定义信任根 + 出网方式。
pub fn connector_with(
    roots: RootCertStore,
    egress: Egress,
) -> HttpsConnector<TunnelConnector> {
    let mut config = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("上游 TLS 版本配置失败")
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];

    let resolver = |uri: &Uri| -> Result<ServerName<'static>, Box<dyn std::error::Error + Send + Sync>> {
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
