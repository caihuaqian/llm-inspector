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
/// `ViaHttpProxy` **仅**保留给 e2e 测试注入受控出网路径（[`connector_with`]），
/// 不存在任何生产代码路径会主动构造它。
#[derive(Clone, Debug)]
pub enum Egress {
    Direct,
    ViaHttpProxy(std::net::SocketAddr),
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
    }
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
