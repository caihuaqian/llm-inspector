//! 明文侧转发（入口无关，10 号起的管道基座之一）。
//!
//! 接收一条**已终结 TLS 的明文流**（来自 tls-mitm 的 `accept_tls` 产物），
//! 在其上提供 h1 服务并把请求流式转发到上游。
//! 入口（capture 后端）由 10 号的 SpikeBackend / 15 号的 capture-macos 供给，
//! 本模块不监听任何端口（产品边界：LIS 不对外提供服务端口语义）。

use std::sync::Arc;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as ServerBuilder;
use llm_inspector_tls_mitm::upstream::TunnelConnector;

pub type BoxedBody = BoxBody<Bytes, hyper::Error>;
pub type ResponseResult = std::result::Result<Response<BoxedBody>, std::convert::Infallible>;

pub type UpstreamClient = Client<HttpsConnector<TunnelConnector>, Incoming>;

/// 构建上游客户端（直连；根信任与 ALPN 见 tls-mitm::upstream）。
pub fn upstream_client() -> anyhow::Result<UpstreamClient> {
    Ok(Client::builder(TokioExecutor::new()).build(llm_inspector_tls_mitm::upstream_connector()?))
}

/// 在明文流上提供 h1 服务并转发上游，直到流关闭。
/// `authority`：目标 host:port（来自 CapturedConnection.destination 或 CONNECT 行解析）。
pub async fn serve_proxied<S>(
    stream: S,
    authority: String,
    client: Arc<UpstreamClient>,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |req| {
        let client = Arc::clone(&client);
        let authority = authority.clone();
        async move { forward(client, req, authority).await }
    });
    ServerBuilder::new(TokioExecutor::new())
        .serve_connection_with_upgrades(TokioIo::new(stream), service)
        .await
        .map_err(|e| anyhow::anyhow!("明文侧服务异常: {e}"))?;
    Ok(())
}

/// 转发请求到上游；URI 补全 https + authority（MITM 后的 origin-form）。
async fn forward(
    client: Arc<UpstreamClient>,
    req: Request<Incoming>,
    authority: String,
) -> ResponseResult {
    let (mut parts, body) = req.into_parts();
    let uri = http::Uri::builder()
        .scheme("https")
        .authority(authority.as_str())
        .path_and_query(
            parts
                .uri
                .path_and_query()
                .map(|p| p.as_str())
                .unwrap_or("/"),
        )
        .build()
        .unwrap_or_else(|_| parts.uri.clone());
    parts.uri = uri;
    let req = Request::from_parts(parts, body);
    match client.request(req).await {
        Ok(res) => Ok(res.map(|b| b.boxed())),
        Err(e) => {
            let mut chain = e.to_string();
            let mut src = std::error::Error::source(&e);
            while let Some(s) = src {
                chain.push_str(" <- ");
                chain.push_str(&s.to_string());
                src = s.source();
            }
            tracing::warn!(error = %chain, "上游请求失败");
            error_response(StatusCode::BAD_GATEWAY, &chain)
        }
    }
}

fn error_response(status: StatusCode, detail: &str) -> ResponseResult {
    let sanitized: String = detail
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect();
    Ok(Response::builder()
        .status(status)
        .header("x-inspector-error", sanitized)
        .body(empty_body())
        .expect("静态构建的响应不会失败"))
}

fn empty_body() -> BoxedBody {
    Empty::<Bytes>::new().map_err(|_| unreachable!()).boxed()
}
