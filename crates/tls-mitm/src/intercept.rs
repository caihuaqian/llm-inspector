//! TLS 拦截入口：peek ClientHello → 动态证书 → 握手（09 号）。

use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::LazyConfigAcceptor;
use tokio_rustls::rustls::server::Acceptor;
use tokio_rustls::server::TlsStream;

use crate::ca::DynamicCertAuthority;

/// 一次成功拦截的产物。
pub struct Intercepted<S> {
    /// 实际使用的 server name（SNI 优先，缺失回落 fallback_host）。
    pub server_name: String,
    /// 客户端提供的 ALPN 列表（原始顺序）。
    pub alpn_offers: Vec<String>,
    /// 协商完成后的 ALPN（None = 双方都没提）。
    pub alpn: Option<String>,
    /// 已完成 TLS 握手的明文侧流。
    pub stream: TlsStream<S>,
}

/// 对一条（可能是 TLS 的）流执行 MITM：
///
/// 1. `LazyConfigAcceptor` 等待 ClientHello（不消费后续字节）
/// 2. 取 SNI；无 SNI 时用 `fallback_host`（透明入口的 destination hostname/IP；
///    显式入口的 CONNECT authority）
/// 3. 动态签发叶子证书并完成握手
pub async fn accept_tls<S>(
    authority: &DynamicCertAuthority,
    stream: S,
    fallback_host: Option<&str>,
) -> anyhow::Result<Intercepted<S>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let start = LazyConfigAcceptor::new(Acceptor::default(), stream)
        .await
        .map_err(|e| anyhow::anyhow!("读取 ClientHello 失败: {e}"))?;

    let hello = start.client_hello();
    let server_name = hello
        .server_name()
        .map(str::to_string)
        .or_else(|| fallback_host.map(str::to_string))
        .ok_or_else(|| anyhow::anyhow!("无 SNI 且无回落主机名，无法签发证书"))?;
    let alpn_offers = hello
        .alpn()
        .map(|iter| {
            iter.map(|p| String::from_utf8_lossy(p).into_owned())
                .collect()
        })
        .unwrap_or_default();

    let config = authority.server_config(&server_name).await?;
    let stream = start
        .into_stream(config)
        .await
        .map_err(|e| anyhow::anyhow!("TLS 握手失败（{}）: {e}", server_name))?;

    let negotiated = stream
        .get_ref()
        .1
        .alpn_protocol()
        .map(|p| String::from_utf8_lossy(p).into_owned());

    Ok(Intercepted {
        server_name,
        alpn_offers,
        alpn: negotiated,
        stream,
    })
}
