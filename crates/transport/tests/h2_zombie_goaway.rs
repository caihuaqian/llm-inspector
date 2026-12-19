//! 104 号回归测试：H2 上游断连 → 客户端腿同步发 GOAWAY 收尾（根除浏览器僵尸连接池滞留）
//! + 单 H2 连接高并发多路复用 & >16KB 巨型请求/响应头透传。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::Incoming;
use hyper::client::conn::http2;
use hyper::{Request, Response};
use hyper_util::rt::{TokioExecutor, TokioIo};
use llm_inspector_tls_mitm::{
    CLIENT_ALPN, CaMaterial, DynamicCertAuthority, complete_tls, peek_hello,
};
use llm_inspector_transport::forward::{ProxyLeg, serve_observed};
use llm_inspector_transport::observe::ObsSink;
use llm_inspector_transport::upstream_conn::{UpstreamSpec, connect_upstream};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use rustls::RootCertStore;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

struct TestPki {
    leaf: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    ca: CertificateDer<'static>,
}

fn gen_pki() -> TestPki {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "104 upstream CA");
    ca.distinguished_name = dn;
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key).unwrap();

    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "localhost");
    leaf.distinguished_name = dn;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
    TestPki {
        leaf: leaf_cert.der().clone(),
        key: PrivateKeyDer::from(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
        ca: ca_cert.der().clone(),
    }
}

/// 启动可控断连的 H2 上游：第 1 条连接在 `drop_first_conn` 触发时主动关闭连接（模拟
/// Cloudflare / Clash 节点空闲发 GOAWAY / 断流）；后续重连正常服务。
async fn spawn_controllable_h2_upstream(
    pki: &TestPki,
    drop_trigger: Arc<tokio::sync::Notify>,
) -> SocketAddr {
    let mut cfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
    .unwrap();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let first_conn = Arc::new(AtomicBool::new(true));

    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            let is_first = first_conn.swap(false, Ordering::SeqCst);
            let trigger = Arc::clone(&drop_trigger);
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(sock).await else {
                    return;
                };
                let service = hyper::service::service_fn(|req: Request<Incoming>| async move {
                    let big_cookie_len = req.headers().get("cookie").map(|v| v.len()).unwrap_or(0);
                    let resp_big_header = "x".repeat(40 * 1024);
                    Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .status(200)
                            .header("x-seen-cookie-len", big_cookie_len.to_string())
                            .header("x-large-csp", resp_big_header)
                            .body(Full::new(Bytes::from(format!("ok:{}", req.uri().path()))))
                            .unwrap(),
                    )
                });
                let mut builder =
                    hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
                builder
                    .http2()
                    .max_frame_size(1_048_576)
                    .max_header_list_size(1_048_576);
                let conn = builder.serve_connection(TokioIo::new(tls), service);
                tokio::pin!(conn);
                if is_first {
                    tokio::select! {
                        _ = conn.as_mut() => {}
                        _ = trigger.notified() => {
                            conn.as_mut().graceful_shutdown();
                            let _ = tokio::time::timeout(Duration::from_millis(200), conn.as_mut()).await;
                        }
                    }
                } else {
                    let _ = conn.await;
                }
            });
        }
    });
    addr
}

/// 启动 LIS 1:1 MITM + serve_observed 管道入口。
async fn spawn_mitm_pipe(
    up_port: u16,
    authority: Arc<DynamicCertAuthority>,
    upstream_roots: RootCertStore,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (_rx, obs) = ObsSink::new(256);

    tokio::spawn(async move {
        let mut flow_seq = 1u64;
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                break;
            };
            let flow_id = flow_seq;
            flow_seq += 1;
            let authority = Arc::clone(&authority);
            let upstream_roots = upstream_roots.clone();
            let obs = obs.clone();
            tokio::spawn(async move {
                let Ok(hello) = peek_hello(sock).await else {
                    return;
                };
                let Ok((upstream, chosen)) = connect_upstream(UpstreamSpec {
                    scheme: "https".into(),
                    host: "localhost".into(),
                    port: up_port,
                    leg: ProxyLeg::Direct,
                    pin: None,
                    alpn_offers: hello.alpn_offers.clone(),
                    roots: Some(upstream_roots),
                    pre: None,
                })
                .await
                else {
                    return;
                };
                let offer = chosen.map(|c| vec![c.into_bytes()]).unwrap_or_default();
                let Ok(intercepted) =
                    complete_tls(&authority, hello, Some("localhost"), &offer).await
                else {
                    return;
                };
                let _ = serve_observed(
                    intercepted.stream,
                    "https",
                    format!("localhost:{up_port}"),
                    ProxyLeg::Direct,
                    upstream,
                    llm_inspector_trace_model::FlowId(flow_id),
                    obs,
                    None,
                    None,
                )
                .await;
            });
        }
    });
    addr
}

async fn connect_h2_client(
    pipe_addr: SocketAddr,
    mitm_ca_der: CertificateDer<'static>,
) -> http2::SendRequest<Empty<Bytes>> {
    let mut roots = RootCertStore::empty();
    roots.add(mitm_ca_der).unwrap();
    let mut tls_cfg = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls_cfg.alpn_protocols = vec![b"h2".to_vec()];
    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let tcp = TcpStream::connect(pipe_addr).await.unwrap();
    let tls = connector
        .connect("localhost".try_into().unwrap(), tcp)
        .await
        .unwrap();
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));

    let mut builder = http2::Builder::new(TokioExecutor::new());
    builder
        .max_frame_size(1_048_576)
        .max_header_list_size(1_048_576);
    let (tx, conn) = builder.handshake(TokioIo::new(tls)).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    tx
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upstream_h2_disconnect_propagates_goaway_no_zombie_session() {
    let pki = gen_pki();
    let mut upstream_roots = RootCertStore::empty();
    upstream_roots.add(pki.ca.clone()).unwrap();

    let material = CaMaterial::generate().unwrap();
    let mitm_ca_der = material.cert_der.clone();
    let authority = Arc::new(DynamicCertAuthority::new(material, CLIENT_ALPN));

    let drop_trigger = Arc::new(tokio::sync::Notify::new());
    let up_addr = spawn_controllable_h2_upstream(&pki, Arc::clone(&drop_trigger)).await;
    let pipe_addr = spawn_mitm_pipe(up_addr.port(), authority, upstream_roots).await;

    // 1. 模拟浏览器建第 1 条 H2 会话并发出首请求 → 200 OK
    let mut tx1 = connect_h2_client(pipe_addr, mitm_ca_der.clone()).await;
    tx1.ready().await.unwrap();
    let req1 = Request::builder()
        .method("GET")
        .uri("https://localhost/c/6b2341c5")
        .body(Empty::new())
        .unwrap();
    let res1 = tx1.send_request(req1).await.unwrap();
    assert_eq!(res1.status(), 200);
    let body1 = res1.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body1[..], b"ok:/c/6b2341c5");

    // 2. 模拟上游 Cloudflare / 代理节点主动发 GOAWAY 并关闭第 1 条上游连接
    drop_trigger.notify_one();

    // 3. 核心断言（104 号修复前此处永远超时——tx1 永远不 close 沦为僵尸连接！）：
    //    LIS 必须在极短时间内向客户端转递 GOAWAY 并关闭客户端 H2 会话，使客户端连接池摘除 tx1。
    tokio::time::timeout(Duration::from_secs(2), async {
        while !tx1.is_closed() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("上游 H2 断开后，客户端 H2 连接应在 2s 内收到 GOAWAY 并关闭（不得沦为僵尸连接）");

    // 4. 客户端感知旧连接已关闭，像浏览器连接池一样新建第 2 条连接重发请求 → 立即 200 OK
    let mut tx2 = connect_h2_client(pipe_addr, mitm_ca_der).await;
    tx2.ready().await.unwrap();
    let req2 = Request::builder()
        .method("GET")
        .uri("https://localhost/c/6b2341c5-refresh")
        .body(Empty::new())
        .unwrap();
    let res2 = tx2.send_request(req2).await.unwrap();
    assert_eq!(res2.status(), 200);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h2_burst_30_concurrent_streams_with_40kb_headers_succeed() {
    let pki = gen_pki();
    let mut upstream_roots = RootCertStore::empty();
    upstream_roots.add(pki.ca.clone()).unwrap();

    let material = CaMaterial::generate().unwrap();
    let mitm_ca_der = material.cert_der.clone();
    let authority = Arc::new(DynamicCertAuthority::new(material, CLIENT_ALPN));

    let drop_trigger = Arc::new(tokio::sync::Notify::new());
    let up_addr = spawn_controllable_h2_upstream(&pki, drop_trigger).await;
    let pipe_addr = spawn_mitm_pipe(up_addr.port(), authority, upstream_roots).await;

    let tx = connect_h2_client(pipe_addr, mitm_ca_der).await;
    let huge_cookie = "c=".to_string() + &"a".repeat(40 * 1024);

    // 单连接同时突发 30 个 H2 Stream，且请求与响应均带 40KB 大头（> 默认 16KB 帧上限）
    let mut tasks = Vec::new();
    for i in 0..30 {
        let mut t = tx.clone();
        let cookie = huge_cookie.clone();
        tasks.push(tokio::spawn(async move {
            t.ready().await.expect("h2 ready");
            let req = Request::builder()
                .method("GET")
                .uri(format!("https://localhost/stream/{i}"))
                .header("cookie", cookie)
                .body(Empty::new())
                .unwrap();
            let res = t.send_request(req).await.expect("h2 send_request");
            assert_eq!(res.status(), 200);
            assert_eq!(
                res.headers().get("x-large-csp").map(|v| v.len()),
                Some(40 * 1024)
            );
            let b = res.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(b, format!("ok:/stream/{i}"));
        }));
    }
    for h in tasks {
        h.await.unwrap();
    }
}
