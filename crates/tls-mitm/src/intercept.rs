//! TLS 拦截入口：peek ClientHello → 动态证书 → 握手（09 号；81 号拆两段）。
//!
//! 81 号拆分动机（延迟 ServerHello）：先把 ClientHello 读出来（不向客户端
//! 发任何字节），等**上游 TLS 握手成功、得知上游选定的 ALPN** 之后，才用
//! 与上游一致的 ALPN 完成对客户端的握手——上下游协议 100% 一致，且上游
//! 失败时客户端从未收到我们的假 ServerHello（看到的是真实的连接失败，
//! Chrome HTTPS-First 回退等自愈机制复活）。

use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::LazyConfigAcceptor;
use tokio_rustls::StartHandshake;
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

/// [`peek_hello`] 的产物：已消费 ClientHello、尚未回任何字节的半握手。
///
/// 持有它期间可以慢慢做上游连接/握手；客户端只会等待——与直连时
/// 等真实服务器 ServerHello 的体验一致。
pub struct PeekedHello<S> {
    pub(crate) start: StartHandshake<S>,
    /// 客户端 ClientHello 里的 SNI（可能缺失）。
    pub sni: Option<String>,
    /// 客户端提供的 ALPN 列表（原始顺序）。
    pub alpn_offers: Vec<String>,
}

/// 第 1 段：读出 ClientHello（peek 语义，不向客户端发送任何字节）。
pub async fn peek_hello<S>(stream: S) -> anyhow::Result<PeekedHello<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let start = LazyConfigAcceptor::new(Acceptor::default(), stream)
        .await
        .map_err(|e| anyhow::anyhow!("读取 ClientHello 失败: {e}"))?;
    let sni = start.client_hello().server_name().map(str::to_string);
    let alpn_offers = start
        .client_hello()
        .alpn()
        .map(|iter| {
            iter.map(|p| String::from_utf8_lossy(p).into_owned())
                .collect()
        })
        .unwrap_or_default();
    Ok(PeekedHello {
        start,
        sni,
        alpn_offers,
    })
}

/// 第 2 段：用给定 ALPN 完成对客户端的握手（延迟 ServerHello 的收口）。
///
/// - SNI 缺失时回落 `fallback_host`（透明入口的 destination / CONNECT authority）
/// - `offer_alpn`：向客户端通告的协议（81 号：与上游协商结果一致，
///   强制上下游 H1↔H1 / H2↔H2，不做跨协议强转）
pub async fn complete_tls<S>(
    authority: &DynamicCertAuthority,
    hello: PeekedHello<S>,
    fallback_host: Option<&str>,
    offer_alpn: &[Vec<u8>],
) -> anyhow::Result<Intercepted<S>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let PeekedHello {
        start,
        sni,
        alpn_offers,
    } = hello;
    let server_name = sni
        .or_else(|| fallback_host.map(str::to_string))
        .ok_or_else(|| anyhow::anyhow!("无 SNI 且无回落主机名，无法签发证书"))?;

    let config = authority
        .server_config_for(&server_name, offer_alpn)
        .await?;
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

/// 一步到位的 MITM（peek → 动态证书 → 握手；CA 默认 ALPN）。
///
/// 81 号后生产路径走 [`peek_hello`] + [`complete_tls`] 两段式（延迟
/// ServerHello）；此函数保留给测试与无需上游对齐的场景。
pub async fn accept_tls<S>(
    authority: &DynamicCertAuthority,
    stream: S,
    fallback_host: Option<&str>,
) -> anyhow::Result<Intercepted<S>>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let hello = peek_hello(stream).await?;
    complete_tls(authority, hello, fallback_host, &authority.default_alpn()).await
}
