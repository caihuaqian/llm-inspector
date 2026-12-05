//! H2 四组合矩阵（11 号验收）：客户端腿（h1/h2）× 上游腿（h1/h2）。
//!
//! 拓扑（直连腿形态，与产品 capture 的 TLS 分支一致）：
//!   curl --resolve（--http1.1/--http2）→ [测试监听] → accept_tls（ALPN [h2,http/1.1]）
//!   → serve_observed → 本地 TLS 上游（ALPN 锁死 h2-only / h1-only）
//! 测试监听仅为测试环境的入口替身（产品入口是 capture 后端，无监听）。
//!
//! 断言：curl 200 + 上游回显 X-Upstream-Proto 正确（两腿独立协商）。

use std::net::SocketAddr;
use std::sync::Arc;

use llm_inspector_tls_mitm::upstream::{Egress, connector_with};
use llm_inspector_transport::forward::ProxyLeg;
use llm_inspector_tls_mitm::{CLIENT_ALPN, CaMaterial, DynamicCertAuthority, accept_tls};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use rustls::RootCertStore;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::TcpListener;
use tokio_rustls::server::TlsAcceptor;

struct UpstreamPki {
    leaf: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    ca: CertificateDer<'static>,
}

fn upstream_pki() -> UpstreamPki {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "matrix upstream CA");
    ca.distinguished_name = dn;
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key).unwrap();

    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "matrix upstream leaf");
    leaf.distinguished_name = dn;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
    UpstreamPki {
        leaf: leaf_cert.der().clone(),
        key: PrivateKeyDer::from(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
        ca: ca_cert.der().clone(),
    }
}

/// 真·上游：hyper auto server（h1/h2 由 ALPN 锁定），回显实际协议版本。
async fn spawn_tls_upstream(pki: &UpstreamPki, alpn_h2_only: bool) -> SocketAddr {
    let (leaf, key) = (pki.leaf.clone(), pki.key.clone_key());
    let mut cfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![leaf], key)
    .unwrap();
    cfg.alpn_protocols = if alpn_h2_only {
        vec![b"h2".to_vec()]
    } else {
        vec![b"http/1.1".to_vec()]
    };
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
                let service = hyper::service::service_fn(
                    |req: hyper::Request<hyper::body::Incoming>| async move {
                        let ver = format!("{:?}", req.version());
                        Ok::<_, std::convert::Infallible>(
                            hyper::Response::builder()
                                .status(200)
                                .header("x-upstream-proto", ver)
                                .header("content-type", "text/plain")
                                .body(http_body_util::Full::<bytes::Bytes>::new(
                                    bytes::Bytes::from_static(b"matrix-ok"),
                                ))
                                .unwrap(),
                        )
                    },
                );
                let _ = hyper_util::server::conn::auto::Builder::new(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .serve_connection(hyper_util::rt::TokioIo::new(tls), service)
                .await;
            });
        }
    });
    addr
}

fn write_temp_pem(pem: &str) -> String {
    let path = std::env::temp_dir().join(format!(
        "li-h2-ca-{}-{}.pem",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    std::fs::write(&path, pem).unwrap();
    path.to_string_lossy().into_owned()
}

async fn run_combo(
    curl_flag: &str,
    upstream_h2: bool,
    pki: &UpstreamPki,
    ca_pem: &str,
    authority: &Arc<DynamicCertAuthority>,
    factory: &Arc<llm_inspector_transport::forward::UpstreamFactory>,
) -> (String, String) {
    let upstream_addr = spawn_tls_upstream(pki, upstream_h2).await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pipe_port = listener.local_addr().unwrap().port();
    let (_rx, _budget, obs) = llm_inspector_transport::observe::ObsSink::new(64, 1 << 20);
    let flow_budget = Arc::new(llm_inspector_transport::observe::FlowBudget::new(1 << 20));
    let authority = Arc::clone(authority);
    let factory = Arc::clone(factory);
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
            tokio::spawn(async move {
                let Ok(intercepted) = accept_tls(&authority, sock, Some("localhost")).await else {
                    return;
                };
                let _ = llm_inspector_transport::forward::serve_observed(
                    intercepted.stream,
                    "https",
                    format!("localhost:{up_port}"),
                    ProxyLeg::Direct,
                    llm_inspector_trace_model::FlowId(1),
                    obs,
                    fb,
                    &factory,
                    None,
                )
                .await;
            });
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let out = tokio::process::Command::new("curl")
        .env_remove("https_proxy")
        .env_remove("http_proxy")
        .env_remove("all_proxy")
        .env_remove("HTTPS_PROXY")
        .env_remove("HTTP_PROXY")
        .env_remove("ALL_PROXY")
        .args([
            "-s",
            "-o",
            "/dev/null",
            "-D",
            "-",
            "-w",
            "\nCURLVER %{http_version} %{http_code}\n",
            "--max-time",
            "15",
            "--cacert",
        ])
        .arg(write_temp_pem(ca_pem))
        .arg(curl_flag)
        .arg("--resolve")
        .arg(format!("localhost:{pipe_port}:127.0.0.1"))
        .arg(format!("https://localhost:{pipe_port}/"))
        .output()
        .await
        .expect("spawn curl");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();

    eprintln!("=== {curl_flag}/{upstream_h2} stdout:\n{stdout}");
    let client_ver = stdout
        .lines()
        .find_map(|l| l.strip_prefix("CURLVER "))
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string();
    let upstream_ver = stdout
        .lines()
        .find_map(|l| {
            let low = l.to_ascii_lowercase();
            low.starts_with("x-upstream-proto:")
                .then(|| l.split(':').nth(1).unwrap_or("").trim().to_string())
        })
        .unwrap_or_default();
    (client_ver, upstream_ver)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h2_matrix_four_combos() {
    // 单一上游 PKI（服务端证书与 factory 信任根同源）
    let pki = upstream_pki();
    let mut upstream_roots = RootCertStore::empty();
    upstream_roots.add(pki.ca.clone()).unwrap();
    let factory = Arc::new(
        llm_inspector_transport::forward::UpstreamFactory::with_direct_connector(connector_with(
            upstream_roots,
            Egress::Direct,
        )),
    );

    // MITM CA（单次生成：curl 信任根 = 签证方）
    let material = CaMaterial::generate().unwrap();
    let pem = material.cert_pem.clone();
    let authority = Arc::new(DynamicCertAuthority::new(material, CLIENT_ALPN));

    let combos: [(&str, bool, &str, &str); 4] = [
        ("--http1.1", false, "1.1", "HTTP/1.1"),
        ("--http1.1", true, "1.1", "HTTP/2.0"),
        ("--http2", true, "2", "HTTP/2.0"),
        ("--http2", false, "2", "HTTP/1.1"),
    ];
    for (flag, up_h2, expect_c, expect_u) in combos {
        let (cv, uv) = run_combo(flag, up_h2, &pki, &pem, &authority, &factory).await;
        assert!(
            cv.starts_with(expect_c),
            "client 腿 {flag} 期望 {expect_c} 实得 {cv}"
        );
        assert_eq!(
            uv, expect_u,
            "upstream 腿（h2_only={up_h2}）期望 {expect_u} 实得 {uv}"
        );
    }
}
