//! WebSocket e2e（12 号验收；83 号任务一重构：WS 跑在 1:1 上游连接上）。
//!
//! 断言：
//! - 升级请求**全量头**到达上游（Authorization/OpenAI-Beta——83 号前的
//!   tungstenite 独立连接把它们全剥了）
//! - 消息双向透传且内容不变（旁路不改写）
//! - jsonl 出现 WsFrame 记录（方向/opcode/seq）
//! - 上游拒绝升级（非 101）→ 客户端收到**上游的真实状态码**（不合成 502）

use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use llm_inspector_tls_mitm::{
    CLIENT_ALPN, CaMaterial, DynamicCertAuthority, complete_tls, peek_hello,
};
use llm_inspector_transport::forward::ProxyLeg;
use llm_inspector_transport::upstream_conn::{UpstreamSpec, connect_upstream};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use rustls::RootCertStore;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::TcpListener;
use tokio_tungstenite::Connector;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::Request;

struct Pki {
    leaf: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    ca: CertificateDer<'static>,
}

fn pki(cn: &str) -> Pki {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, format!("{cn} ca"));
    ca.distinguished_name = dn;
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key).unwrap();

    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, format!("{cn} leaf"));
    leaf.distinguished_name = dn;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
    Pki {
        leaf: leaf_cert.der().clone(),
        key: PrivateKeyDer::from(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
        ca: ca_cert.der().clone(),
    }
}

/// WSS echo 上游：**捕获升级请求的全量头**（83 号断言核心），收什么回什么。
async fn spawn_ws_echo_upstream(
    p: &Pki,
    captured: Arc<std::sync::Mutex<Vec<(String, String)>>>,
) -> SocketAddr {
    let mut cfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![p.leaf.clone()], p.key.clone_key())
    .unwrap();
    cfg.alpn_protocols = vec![];
    let acceptor = tokio_rustls::server::TlsAcceptor::from(Arc::new(cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                continue;
            };
            let acceptor = acceptor.clone();
            let captured = Arc::clone(&captured);
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(sock).await else {
                    return;
                };
                let callback =
                    |req: &Request,
                     resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                        let mut c = captured.lock().unwrap();
                        for (k, v) in req.headers() {
                            c.push((
                                k.as_str().to_string(),
                                String::from_utf8_lossy(v.as_bytes()).into_owned(),
                            ));
                        }
                        Ok(resp)
                    };
                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(tls, callback).await else {
                    return;
                };
                while let Some(Ok(msg)) = ws.next().await {
                    if let Message::Text(t) = msg {
                        let reply = format!("echo:{t}");
                        if ws.send(Message::Text(reply.into())).await.is_err() {
                            break;
                        }
                    }
                }
            });
        }
    });
    addr
}

/// 拒绝升级的上游：对任何请求回 401（含 WWW-Authenticate——验证真实应答透传）。
async fn spawn_401_upstream(p: &Pki) -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut cfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![p.leaf.clone()], p.key.clone_key())
    .unwrap();
    cfg.alpn_protocols = vec![];
    let acceptor = tokio_rustls::server::TlsAcceptor::from(Arc::new(cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                continue;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut b = [0u8; 1];
                loop {
                    match tls.read_exact(&mut b).await {
                        Ok(_) => {
                            buf.push(b[0]);
                            if buf.ends_with(b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => return,
                    }
                }
                let _ = tls
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\n\
                          WWW-Authenticate: Bearer realm=\"upstream\"\r\n\
                          Content-Length: 0\r\n\r\n",
                    )
                    .await;
            });
        }
    });
    addr
}

/// 管道监听（与产品 TLS 分支同构）：peek → 上游先行 → 延迟 ServerHello → serve。
async fn spawn_pipeline(
    pki_ca: CertificateDer<'static>,
    upstream_port: u16,
    authority: Arc<DynamicCertAuthority>,
    jsonl: std::path::PathBuf,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (rx, obs) = llm_inspector_transport::observe::ObsSink::new(64);
    llm_inspector_transport::observe::spawn_observer(rx, Some(&jsonl)).unwrap();
    let mut up_roots = RootCertStore::empty();
    up_roots.add(pki_ca).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                continue;
            };
            let authority = Arc::clone(&authority);
            let up_roots = up_roots.clone();
            let obs = obs.clone();
            tokio::spawn(async move {
                let Ok(hello) = peek_hello(sock).await else {
                    return;
                };
                let Ok((upstream, chosen)) = connect_upstream(UpstreamSpec {
                    scheme: "https".into(),
                    host: "localhost".into(),
                    port: upstream_port,
                    leg: ProxyLeg::Direct,
                    pin: None,
                    alpn_offers: hello.alpn_offers.clone(),
                    roots: Some(up_roots),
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
                let _ = llm_inspector_transport::forward::serve_observed(
                    intercepted.stream,
                    "https",
                    format!("localhost:{upstream_port}"),
                    ProxyLeg::Direct,
                    upstream,
                    llm_inspector_trace_model::FlowId(7),
                    obs,
                    None,
                    None,
                )
                .await;
            });
        }
    });
    port
}

fn client_tls_cfg(roots: RootCertStore) -> Arc<rustls::ClientConfig> {
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(cfg)
}

fn temp_jsonl(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "li-{tag}-{}-{}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ))
}

fn trust_ca(ca_pem: &str) -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots
        .add(
            CertificateDer::pem_slice_iter(ca_pem.as_bytes())
                .next()
                .transpose()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
    roots
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ws_upgrade_rides_1to1_with_full_headers_and_records() {
    // 上游 PKI + echo server（捕获头）
    let up = pki("ws-upstream");
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let upstream_addr = spawn_ws_echo_upstream(&up, Arc::clone(&captured)).await;

    // MITM CA + 管道
    let material = CaMaterial::generate().unwrap();
    let ca_pem = material.cert_pem.clone();
    let authority = Arc::new(DynamicCertAuthority::new(material, CLIENT_ALPN));
    let jsonl = temp_jsonl("ws");
    let port = spawn_pipeline(
        up.ca.clone(),
        upstream_addr.port(),
        Arc::clone(&authority),
        jsonl.clone(),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // 客户端：wss 直连管道，带 Authorization / OpenAI-Beta（83 号前会被剥掉）
    let mut req = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
        &format!("wss://localhost:{port}/chat"),
    )
    .unwrap();
    req.headers_mut().insert(
        "authorization",
        "Bearer lis-83-upstream-must-see-this".parse().unwrap(),
    );
    req.headers_mut()
        .insert("openai-beta", "realtime=v1".parse().unwrap());

    let (mut ws, _resp) = tokio_tungstenite::connect_async_tls_with_config(
        req,
        None,
        false,
        Some(Connector::Rustls(client_tls_cfg(trust_ca(&ca_pem)))),
    )
    .await
    .expect("客户端 WS 握手（经管道 MITM）失败");

    // 收发三条
    for i in 1..=3u32 {
        let payload = format!("hello-{i}");
        ws.send(Message::Text(payload.clone().into()))
            .await
            .unwrap();
        let echoed = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .expect("echo 超时")
            .expect("流关闭")
            .expect("echo 错误");
        match echoed {
            Message::Text(t) => assert_eq!(t.as_str(), format!("echo:{payload}")),
            other => panic!("期望文本帧，得 {other:?}"),
        }
    }
    let _ = ws.close(None).await;

    // 上游看到全量头（83 号：1:1 连接上的 Upgrade 不再剥头）
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let headers = captured.lock().unwrap().clone();
    let auth = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    assert_eq!(auth, "Bearer lis-83-upstream-must-see-this");
    assert!(
        headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("openai-beta") && v == "realtime=v1")
    );

    // jsonl：等观测排空后检查 WsFrame 记录
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    let content = std::fs::read_to_string(&jsonl).unwrap_or_default();
    let _ = std::fs::remove_file(&jsonl);
    let c2s = content.matches("\"WsFrame\"").count();
    assert!(
        c2s >= 6,
        "应记录双向帧（3 请求 + 3 回显），实得 {c2s} 条:\n{content}"
    );
    assert!(content.contains("\"opcode\":1"), "文本帧 opcode=1");
    assert!(
        content.contains("hello-1"),
        "帧 payload 应含原文（旁路不改写）"
    );
    assert!(content.contains("echo:hello-1"), "回显帧应被记录");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ws_upgrade_refused_relays_real_status() {
    // 上游对升级请求回 401
    let up = pki("ws-401");
    let upstream_addr = spawn_401_upstream(&up).await;

    let material = CaMaterial::generate().unwrap();
    let ca_pem = material.cert_pem.clone();
    let authority = Arc::new(DynamicCertAuthority::new(material, CLIENT_ALPN));
    let jsonl = temp_jsonl("ws401");
    let port = spawn_pipeline(
        up.ca.clone(),
        upstream_addr.port(),
        Arc::clone(&authority),
        jsonl.clone(),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    let req = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
        &format!("wss://localhost:{port}/chat"),
    )
    .unwrap();

    let err = tokio_tungstenite::connect_async_tls_with_config(
        req,
        None,
        false,
        Some(Connector::Rustls(client_tls_cfg(trust_ca(&ca_pem)))),
    )
    .await
    .expect_err("上游 401，握手必须失败");

    // 83 号：客户端看到的是上游的真实 401——不是合成 502
    match err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), 401, "应透传上游真实状态码");
            assert_eq!(
                resp.headers()
                    .get("www-authenticate")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .split('"')
                    .nth(1)
                    .unwrap_or_default(),
                "upstream",
                "应透传上游真实响应头"
            );
        }
        other => panic!("期望 Http(401)，得 {other:?}"),
    }
    let _ = std::fs::remove_file(&jsonl);
}
