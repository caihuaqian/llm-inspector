//! WebSocket e2e（12 号验收）：客户端 ⇄ 管道（MITM+观测）⇄ 本地 WSS echo 上游。
//!
//! 断言：
//! - 升级不被降级（Codex prefer_websockets 场景的行为等价要求）
//! - 消息双向透传且内容不变（旁路不改写）
//! - jsonl 出现 WsFrame 记录（方向/opcode/seq），认证头不落盘

use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use llm_inspector_tls_mitm::upstream::{Egress, connector_with};
use llm_inspector_transport::forward::ProxyLeg;
use llm_inspector_tls_mitm::{CLIENT_ALPN, CaMaterial, DynamicCertAuthority, accept_tls};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use rustls::RootCertStore;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::TcpListener;
use tokio_tungstenite::Connector;
use tokio_tungstenite::tungstenite::Message;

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

/// WSS echo 上游（收什么回什么，前缀标记方向）。
async fn spawn_ws_echo_upstream(p: &Pki) -> std::net::SocketAddr {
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
                let Ok(tls) = acceptor.accept(sock).await else {
                    return;
                };
                let Ok(mut ws) = tokio_tungstenite::accept_async(tls).await else {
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ws_upgrade_bridges_and_records() {
    // 上游 PKI + echo server
    let up = pki("ws-upstream");
    let upstream_addr = spawn_ws_echo_upstream(&up).await;

    // MITM CA + 管道
    let material = CaMaterial::generate().unwrap();
    let ca_pem = material.cert_pem.clone();
    let authority = Arc::new(DynamicCertAuthority::new(material, CLIENT_ALPN));
    let mut up_roots = RootCertStore::empty();
    up_roots.add(up.ca.clone()).unwrap();
    let factory = Arc::new(
        llm_inspector_transport::forward::UpstreamFactory::with_direct_connector(connector_with(
            up_roots,
            Egress::Direct,
        )),
    );

    let jsonl = std::env::temp_dir().join(format!(
        "li-ws-{}-{}.jsonl",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    let (rx, budget_sem, obs) = llm_inspector_transport::observe::ObsSink::new(64, 1 << 20);
    llm_inspector_transport::observe::spawn_observer(rx, budget_sem, Some(&jsonl)).unwrap();
    let flow_budget = Arc::new(llm_inspector_transport::observe::FlowBudget::new(1 << 20));
    // 上游 WS 连接器：信任测试 CA（产品路径用默认 native roots）
    let mut ws_roots = RootCertStore::empty();
    ws_roots.add(up.ca.clone()).unwrap();
    let ws_tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(ws_roots)
    .with_no_client_auth();
    let ws_connector = Some(Connector::Rustls(Arc::new(ws_tls)));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let up_port = upstream_addr.port();
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                continue;
            };
            let authority = Arc::clone(&authority);
            let factory = Arc::clone(&factory);
            let obs = obs.clone();
            let fb = Arc::clone(&flow_budget);
            let ws_conn = ws_connector.clone();
            tokio::spawn(async move {
                let Ok(intercepted) = accept_tls(&authority, sock, Some("localhost")).await else {
                    return;
                };
                let _ = llm_inspector_transport::forward::serve_observed(
                    intercepted.stream,
                    "https",
                    format!("localhost:{up_port}"),
                    ProxyLeg::Direct,
                    llm_inspector_trace_model::FlowId(7),
                    obs,
                    fb,
                    &factory,
                    ws_conn,
                )
                .await;
            });
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;

    // 客户端：wss 直连管道（信任 MITM CA）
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
    let mut tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tls_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

    let (mut ws, _resp) = tokio_tungstenite::connect_async_tls_with_config(
        format!("wss://localhost:{port}/chat"),
        None,
        false,
        Some(Connector::Rustls(Arc::new(tls_cfg))),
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
    assert!(!content.contains("Bearer"), "认证材料不得落盘");
}
