//! 上游 TLS 连接器（09 号）：系统根证书 + http1/http2 ALPN。

use std::sync::Arc;

use anyhow::Context;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::RootCertStore;

/// 构建指向真实 provider 的连接器（rustls + 系统根）。
///
/// ALPN 通告 `[h2, http/1.1]`——09 号 client 腿仅 http/1.1，但上游侧无害且
/// 11 号（H2）直接受益（research/03 实测四组合可用的同一配置）。
pub fn upstream_connector() -> anyhow::Result<HttpsConnector<HttpConnector>> {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        roots.add(cert).context("解析系统根证书失败")?;
    }

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("上游 TLS 版本配置失败")?
        .with_root_certificates(roots)
        .with_no_client_auth();

    Ok(hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(config)
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build())
}
