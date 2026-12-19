//! MITM 核心验收（2026-12-04 修订：零监听、内存直驱，无任何代理入口）。
//!
//! 拓扑：rustls 客户端 ⇄ tokio duplex ⇄ accept_tls（动态证书）⇄ serve_proxied
//!       ⇄ 上游客户端（受控根）⇄ 本地 TLS h1 上游。
//!
//! 断言：信任 CA 时全链路往返；不信任 CA 时客户端握手失败。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use llm_inspector_tls_mitm::{CaMaterial, CaStore, DynamicCertAuthority, complete_tls, peek_hello};
use llm_inspector_transport::forward::ProxyLeg;
use llm_inspector_transport::upstream_conn::{UpstreamSpec, connect_upstream};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::server::TlsAcceptor;

const BODY_MARKER: &str = "upstream-ok-09";

/// 上游测试 PKI：CA + localhost 叶子（只生成一次，服务端证书与信任根同源）。
struct UpstreamPki {
    leaf: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    ca: CertificateDer<'static>,
}

fn upstream_pki() -> UpstreamPki {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "upstream test CA");
    ca_params.distinguished_name = dn;
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key).unwrap();

    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "upstream leaf");
    leaf.distinguished_name = dn;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();

    UpstreamPki {
        leaf: leaf_cert.der().clone(),
        key: PrivateKeyDer::from(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
        ca: ca_cert.der().clone(),
    }
}

/// 极简 TLS h1 上游：读一个请求，回固定响应。
async fn spawn_upstream(pki: &UpstreamPki) -> SocketAddr {
    let (leaf, key) = (pki.leaf.clone(), pki.key.clone_key());
    let mut cfg = ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![leaf], key)
    .unwrap();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(cfg));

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
                let (mut rd, mut wr) = tokio::io::split(tls);
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match rd.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    BODY_MARKER.len(),
                    BODY_MARKER
                );
                let _ = wr.write_all(resp.as_bytes()).await;
            });
        }
    });
    addr
}

fn client_cfg_with(roots: RootCertStore) -> Arc<ClientConfig> {
    let mut cfg = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(cfg)
}

/// 内存直驱：客户端 ⇄ duplex ⇄ MITM 管道 ⇄ 上游。
/// `material` 由调用方生成一次（客户端信任根与签证方必须同源——双生成=BadSignature）
async fn roundtrip(client_cfg: Arc<ClientConfig>, material: CaMaterial) -> Result<String> {
    // 1. MITM 材料与上游
    let authority = DynamicCertAuthority::new(material, &[b"http/1.1"]);
    let pki = upstream_pki();
    let upstream_addr = spawn_upstream(&pki).await;

    // 2. duplex：一端给客户端，一端给 MITM 管道（观测版 serve，无消费者也可跑——
    //    配额初始即满，测试流量极小）
    let (_obs_rx, obs) = llm_inspector_transport::observe::ObsSink::new(64);
    let mut upstream_roots = RootCertStore::empty();
    upstream_roots.add(pki.ca.clone()).unwrap();
    let (client_io, server_io) = tokio::io::duplex(8192);

    // 服务侧：81 号 1:1 流水线（peek → 上游先行 → 延迟 ServerHello → serve）
    let server_task = tokio::spawn(async move {
        let hello = peek_hello(server_io).await?;
        let (upstream, chosen) = connect_upstream(UpstreamSpec {
            scheme: "https".into(),
            host: "localhost".into(),
            port: upstream_addr.port(),
            leg: ProxyLeg::Direct,
            pin: None,
            alpn_offers: hello.alpn_offers.clone(),
            roots: Some(upstream_roots),
            pre: None,
        })
        .await?;
        let offer = chosen.map(|c| vec![c.into_bytes()]).unwrap_or_default();
        let intercepted = complete_tls(&authority, hello, Some("localhost"), &offer).await?;
        llm_inspector_transport::forward::serve_observed(
            intercepted.stream,
            "https",
            format!("localhost:{}", upstream_addr.port()),
            ProxyLeg::Direct,
            upstream,
            llm_inspector_trace_model::FlowId(1),
            obs,
            None,
            None,
        )
        .await
    });

    // 3. 客户端：TLS 握手（信任/不信任 proxy CA 由 cfg 决定）+ h1 GET
    let connector = TlsConnector::from(client_cfg);
    let mut tls = connector
        .connect(ServerName::try_from("localhost".to_string())?, client_io)
        .await?;
    tls.write_all(b"GET /echo HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut resp = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), tls.read_to_end(&mut resp)).await??;
    server_task.await??;
    Ok(String::from_utf8_lossy(&resp).into_owned())
}

#[tokio::test]
async fn mitm_roundtrip_with_trusted_ca() {
    // 客户端信任根与 MITM 签证方同源（同一份 CaMaterial）
    let material = CaMaterial::generate().unwrap();
    let pem = material.cert_pem.clone();
    let mut roots = RootCertStore::empty();
    roots
        .add(
            CertificateDer::pem_slice_iter(pem.as_bytes())
                .next()
                .transpose()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
    let resp = roundtrip(client_cfg_with(roots), material)
        .await
        .expect("MITM 往返失败");
    assert!(resp.starts_with("HTTP/1.1 200"), "响应行异常：{resp}");
    assert!(resp.contains(BODY_MARKER), "响应体缺失标记：{resp}");
}

#[tokio::test]
async fn mitm_fails_with_untrusted_ca() {
    // 空信任根 → 客户端拒绝我们的动态证书 → 握手失败
    let err = roundtrip(
        client_cfg_with(RootCertStore::empty()),
        CaMaterial::generate().unwrap(),
    )
    .await;
    assert!(err.is_err(), "未信任 CA 时握手不应成功");
}

/// CaStore 落盘往返（权限语义在 09 手动验收覆盖）
#[tokio::test]
async fn ca_store_roundtrip() {
    let dir = std::env::temp_dir().join(format!("li-ca-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = CaStore::new(&dir);
    let m = store.init_at().unwrap();
    let fp = m.fingerprint();
    let loaded = store.load_at().unwrap();
    assert_eq!(fp, loaded.fingerprint());
    let _ = std::fs::remove_dir_all(&dir);
}
