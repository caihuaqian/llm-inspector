//! 显式代理入口（Phase 1 验证形态，09 号）。
//!
//! 链路：`CONNECT host:port` → 200 升级 → [`tls_mitm`] 拦截 TLS →
//! 明文侧 hyper h1 服务 → 上游（hyper-rustls）流式转发。
//! 非 CONNECT 的明文代理请求（绝对 URI）直接转发。
//!
//! 本工单不含观测旁路（10 号 tee + ObsEvent）与 H2（11 号）。

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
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
use llm_inspector_tls_mitm::DynamicCertAuthority;
use llm_inspector_tls_mitm::accept_tls;
use llm_inspector_tls_mitm::upstream::TunnelConnector;
use tokio::net::TcpListener;
use tokio::net::TcpStream;

type ProxyClient = Client<HttpsConnector<TunnelConnector>, Incoming>;
pub type BoxedBody = BoxBody<Bytes, hyper::Error>;
pub type ResponseResult = std::result::Result<Response<BoxedBody>, std::convert::Infallible>;

/// 显式代理。
pub struct ExplicitProxy {
    listener: TcpListener,
    authority: Arc<DynamicCertAuthority>,
    client: ProxyClient,
}

impl ExplicitProxy {
    /// 绑定监听并构建（默认上游连接器：系统根 + h1/h2 ALPN）。
    pub async fn bind(listen: SocketAddr, authority: Arc<DynamicCertAuthority>) -> Result<Self> {
        let listener = TcpListener::bind(listen)
            .await
            .with_context(|| format!("监听 {listen} 失败"))?;
        let client = Client::builder(TokioExecutor::new())
            .build(llm_inspector_tls_mitm::upstream_connector(Some(listen))?);
        Ok(Self {
            listener,
            authority,
            client,
        })
    }

    /// 测试钩子：注入自定义上游连接器（e2e 用受控根）。
    pub fn with_upstream_connector(mut self, connector: HttpsConnector<TunnelConnector>) -> Self {
        self.client = Client::builder(TokioExecutor::new()).build(connector);
        self
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listener.local_addr().expect("local addr")
    }

    /// 运行至 listener 关闭。
    pub async fn run(self) -> Result<()> {
        let authority = self.authority;
        let client = self.client;
        loop {
            let (sock, peer) = self.listener.accept().await?;
            let authority = Arc::clone(&authority);
            let client = client.clone();
            tokio::spawn(async move {
                if let Err(e) = handle_conn(sock, peer, authority, client).await {
                    tracing::debug!(%peer, error = %e, "连接处理结束");
                }
            });
        }
    }
}

async fn handle_conn(
    sock: TcpStream,
    _peer: SocketAddr,
    authority: Arc<DynamicCertAuthority>,
    client: ProxyClient,
) -> Result<()> {
    let service = service_fn(move |req| {
        let authority = Arc::clone(&authority);
        let client = client.clone();
        async move { proxy_service(req, authority, client).await }
    });
    ServerBuilder::new(TokioExecutor::new())
        .serve_connection_with_upgrades(TokioIo::new(sock), service)
        .await
        .map_err(|e| anyhow::anyhow!("代理连接服务异常: {e}"))?;
    Ok(())
}

async fn proxy_service(
    req: Request<Incoming>,
    authority: Arc<DynamicCertAuthority>,
    client: ProxyClient,
) -> ResponseResult {
    if req.method() == http::Method::CONNECT {
        handle_connect(req, authority, client).await
    } else {
        // 明文代理请求（绝对 URI，http://）
        forward(client, req, None).await
    }
}

/// CONNECT：回 200，升级后接管字节流做 TLS MITM + 明文 h1 服务。
async fn handle_connect(
    mut req: Request<Incoming>,
    authority: Arc<DynamicCertAuthority>,
    client: ProxyClient,
) -> ResponseResult {
    let authority_str = req.uri().to_string();
    tokio::spawn(async move {
        let upgraded = match hyper::upgrade::on(&mut req).await {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(error = %e, "CONNECT 升级失败");
                return;
            }
        };
        if let Err(e) = handle_upgraded(upgraded, &authority_str, &authority, client).await {
            tracing::debug!(error = %e, "TLS 隧道结束");
        }
    });
    Ok(Response::new(empty_body()))
}

async fn handle_upgraded(
    upgraded: hyper::upgrade::Upgraded,
    authority_str: &str,
    authority: &DynamicCertAuthority,
    client: ProxyClient,
) -> Result<()> {
    let io = TokioIo::new(upgraded);
    // 无 SNI 时的回落主机名：CONNECT authority 的 host 部分
    let fallback_host = authority_str.rsplit_once(':').map(|(h, _)| h.to_string());
    let intercepted = accept_tls(authority, io, fallback_host.as_deref()).await?;

    // 上游 URI：SNI 主机名 + CONNECT authority 的端口。
    // 透明捕获场景 destination 是已解析 IP——若用 IP 当 SNI/Host，
    // 上游证书通常不含 IP SAN 会导致验证失败（baidu 实测踩坑）。
    let sni_host = intercepted.server_name.clone();
    let port = authority_str
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok());
    let uri_authority = match port {
        Some(p) if p != 443 => format!("{sni_host}:{p}"),
        _ => sni_host,
    };
    let service = service_fn(move |req| {
        let client = client.clone();
        let authority = uri_authority.clone();
        async move { forward(client, req, Some(authority)).await }
    });
    ServerBuilder::new(TokioExecutor::new())
        .serve_connection(TokioIo::new(intercepted.stream), service)
        .await
        .map_err(|e| anyhow::anyhow!("TLS 侧连接服务异常: {e}"))?;
    Ok(())
}

/// 转发请求到上游；`authority` 存在时补全 https 绝对 URI（MITM 后的 origin-form）。
async fn forward(
    client: ProxyClient,
    req: Request<Incoming>,
    authority: Option<String>,
) -> ResponseResult {
    let (mut parts, body) = req.into_parts();
    if let Some(authority) = &authority {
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
    }
    let req = Request::from_parts(parts, body);
    // 临时观测预览（10 号旁路管道的先行版）：INSPECTOR_PREVIEW=1 时打印请求行与响应状态
    let preview = std::env::var("INSPECTOR_PREVIEW").is_ok_and(|v| v == "1");
    if preview {
        eprintln!(
            "[preview] → {} {} (client={})",
            req.method(),
            req.uri(),
            req.extensions()
                .get::<SocketAddr>()
                .map(|a| a.to_string())
                .unwrap_or_else(|| "unknown".into())
        );
    }
    match client.request(req).await {
        Ok(res) => {
            if preview {
                eprintln!("[preview] ← {} {:?}", res.status(), res.version());
            }
            Ok(res.map(|b| b.boxed()))
        }
        Err(e) => {
            let mut chain = e.to_string();
            let mut src = std::error::Error::source(&e);
            while let Some(s) = src {
                chain.push_str(" ← ");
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
