//! 明文侧转发与观测 serve（入口无关，10 号起的管道基座）。
//!
//! 接收一条**已终结 TLS 的明文流**（或本就明文的流），在其上提供 h1/h2
//! 服务、tee 观测（旁路，不阻塞转发）、流式转发上游。入口（capture 后端）
//! 由 entry.rs 路由；本模块不监听任何端口（产品边界）。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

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
use llm_inspector_tls_mitm::upstream::{Egress, TunnelConnector, connector_with};
use llm_inspector_trace_model::{Direction, FlowId, HttpObsEvent};

use crate::observe::{FlowBudget, ObsSink, SinkEvent, sanitize_headers};

pub type BoxedBody = BoxBody<Bytes, hyper::Error>;
pub type ResponseResult = std::result::Result<Response<BoxedBody>, std::convert::Infallible>;
pub type UpstreamClient = Client<HttpsConnector<TunnelConnector>, BoxedBody>;

/// 构建上游客户端（直连；根信任与 ALPN 见 tls-mitm::upstream）。
pub fn upstream_client() -> anyhow::Result<UpstreamClient> {
    let c: UpstreamClient =
        Client::builder(TokioExecutor::new()).build(llm_inspector_tls_mitm::upstream_connector()?);
    Ok(c)
}

/// 上游客户端工厂：直连共享一个；`via`（环回代理腿）按地址缓存。
/// via 不是 LIS 的代理决策——是**保存 flow 的原始路径选择**（19 号）。
pub struct UpstreamFactory {
    direct: Arc<UpstreamClient>,
    via_cache: Mutex<HashMap<SocketAddr, Arc<UpstreamClient>>>,
}

impl UpstreamFactory {
    pub fn new() -> anyhow::Result<Self> {
        Ok(UpstreamFactory {
            direct: Arc::new(upstream_client()?),
            via_cache: Mutex::new(HashMap::new()),
        })
    }

    /// 测试钩子：注入受控连接器（自定义根）。
    pub fn with_direct_connector(connector: HttpsConnector<TunnelConnector>) -> Self {
        let direct: UpstreamClient = Client::builder(TokioExecutor::new()).build(connector);
        UpstreamFactory {
            direct: Arc::new(direct),
            via_cache: Mutex::new(HashMap::new()),
        }
    }

    pub async fn client_for(&self, via: Option<SocketAddr>) -> Arc<UpstreamClient> {
        let Some(addr) = via else {
            return Arc::clone(&self.direct);
        };
        if let Some(c) = self.via_cache.lock().unwrap().get(&addr) {
            return Arc::clone(c);
        }
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        for cert in rustls_native_certs::load_native_certs().certs {
            let _ = roots.add(cert);
        }
        let connector = connector_with(roots, Egress::ViaHttpProxy(addr));
        let client: Arc<UpstreamClient> =
            Arc::new(Client::builder(TokioExecutor::new()).build(connector));
        self.via_cache
            .lock()
            .unwrap()
            .insert(addr, Arc::clone(&client));
        client
    }
}

/// 在明文流上提供 h1/h2 服务、观测并转发，直到流关闭。
#[allow(clippy::too_many_arguments)]
pub async fn serve_observed<S>(
    stream: S,
    scheme: &str,
    authority: String,
    via: Option<SocketAddr>,
    flow: FlowId,
    obs: ObsSink,
    budget: Arc<FlowBudget>,
    factory: &UpstreamFactory,
    ws_connector: Option<tokio_tungstenite::Connector>,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let client = factory.client_for(via).await;

    let service = service_fn(move |req: Request<Incoming>| {
        let client = Arc::clone(&client);
        let obs = obs.clone();
        let budget = Arc::clone(&budget);
        let authority = authority.clone();
        let scheme = scheme.to_string();
        let ws_connector = ws_connector.clone();
        async move {
            // WS 升级：走专用桥（Codex prefer_websockets 的硬需求——透传不降级）
            if crate::ws::is_ws_upgrade(&req) {
                return crate::ws::handle_ws_upgrade(
                    req,
                    &authority,
                    flow,
                    obs,
                    Arc::clone(&budget),
                    ws_connector,
                )
                .await;
            }
            let (mut parts, body) = req.into_parts();
            let headers = sanitize_headers(&header_vec(&parts.headers));
            obs.emit(SinkEvent::Http(HttpObsEvent::RequestStart {
                flow,
                method: parts.method.as_str().to_string(),
                path: parts
                    .uri
                    .path_and_query()
                    .map(|p| p.as_str().to_string())
                    .unwrap_or_else(|| "/".into()),
                headers,
                scheme,
            }))
            .await;

            let req_body = tee_body(
                body,
                obs.clone(),
                budget.clone(),
                flow,
                Direction::ClientToServer,
            );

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
            // 版本归一：入站可能是 h2，上游连接可能是 h1——hyper 按连接协商，
            // 请求对象必须重置为 h1，否则 h2 请求进 h1 连接报 UserUnsupportedVersion
            parts.version = hyper::Version::HTTP_11;
            let req = Request::from_parts(parts, req_body);

            match client.request(req).await {
                Ok(res) => {
                    obs.emit(SinkEvent::Http(HttpObsEvent::ResponseStart {
                        flow,
                        status: res.status().as_u16(),
                        headers: sanitize_headers(&header_vec(res.headers())),
                    }))
                    .await;
                    // 保留上游响应 parts（状态+头）；只替换 body 为 tee 版
                    let (parts, body) = res.into_parts();
                    let resp_body = tee_body(body, obs, budget, flow, Direction::ServerToClient);
                    Ok(Response::from_parts(parts, resp_body))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "上游请求失败");
                    error_response(StatusCode::BAD_GATEWAY, &e.to_string())
                }
            }
        }
    });
    ServerBuilder::new(TokioExecutor::new())
        .serve_connection_with_upgrades(TokioIo::new(stream), service)
        .await
        .map_err(|e| anyhow::anyhow!("观测服务异常: {e}"))?;
    Ok(())
}

fn header_vec(h: &http::HeaderMap) -> Vec<(String, String)> {
    h.iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect()
}

/// body 的 tee 包装：逐 frame 转发 + 旁路发射 chunk 事件（poll 不阻塞）。
fn tee_body<B>(
    body: B,
    obs: ObsSink,
    budget: Arc<FlowBudget>,
    flow: FlowId,
    dir: Direction,
) -> BoxedBody
where
    B: hyper::body::Body<Data = Bytes, Error = hyper::Error> + Send + Sync + 'static,
{
    struct Tee<B> {
        inner: std::pin::Pin<Box<B>>,
        obs: ObsSink,
        budget: Arc<FlowBudget>,
        flow: FlowId,
        dir: Direction,
        seq: AtomicU64,
    }
    impl<B> hyper::body::Body for Tee<B>
    where
        B: hyper::body::Body<Data = Bytes, Error = hyper::Error> + Send + Sync + 'static,
    {
        type Data = Bytes;
        type Error = hyper::Error;
        fn poll_frame(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
            let this = &mut *self;
            match this.inner.as_mut().poll_frame(cx) {
                std::task::Poll::Ready(Some(Ok(frame))) => {
                    if let Some(data) = frame.data_ref() {
                        // 单 flow 预算（契约 4）：超限即停发（FlowEnd 标 Truncated）
                        if this.budget.charge(data.len() as u64) {
                            let seq = this.seq.fetch_add(1, Ordering::Relaxed);
                            let ev = match this.dir {
                                Direction::ClientToServer => HttpObsEvent::RequestChunk {
                                    flow: this.flow,
                                    seq,
                                    bytes: data.clone(),
                                },
                                Direction::ServerToClient => HttpObsEvent::ResponseChunk {
                                    flow: this.flow,
                                    seq,
                                    bytes: data.clone(),
                                },
                            };
                            this.obs.emit_spawn(SinkEvent::Http(ev));
                        }
                    }
                    std::task::Poll::Ready(Some(Ok(frame)))
                }
                other => other,
            }
        }
    }
    Tee {
        inner: Box::pin(body),
        obs,
        budget,
        flow,
        dir,
        seq: AtomicU64::new(0),
    }
    .boxed()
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
        .body(Empty::<Bytes>::new().map_err(|_| unreachable!()).boxed())
        .expect("静态构建的响应不会失败"))
}
