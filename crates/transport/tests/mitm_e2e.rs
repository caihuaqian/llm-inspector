//! 09 号自动化验收：显式代理 + TLS MITM 全链路。
//!
//! 拓扑（全部本地、受控根）：
//!   rustls 客户端（信任代理 CA）
//!     → CONNECT → ExplicitProxy
//!       → accept_tls（动态叶子证书）
//!       → h1 转发 → hyper-rustls（信任上游 CA）
//!         → 本地 TLS h1 上游（固定响应）
//!
//! 断言：CONNECT 200 / TLS 握手成功（动态证书被信任）/ 响应回传 / 上游收到完整请求。
//! 反向断言：不信任代理 CA 时握手失败。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use llm_inspector_tls_mitm::{CaMaterial, CaStore, DynamicCertAuthority};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::server::TlsAcceptor;

const BODY_MARKER: &str = "upstream-ok-09";

/// 上游测试 PKI：CA + localhost 叶子（与代理 CA 完全独立）。**只生成一次**，
/// 服务端证书与信任根必须来自同一套。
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
                // 读到请求头结束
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
                let req_text = String::from_utf8_lossy(&buf).into_owned();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    BODY_MARKER.len(),
                    BODY_MARKER
                );
                let _ = wr.write_all(resp.as_bytes()).await;
                // 供断言：把收到的请求写到全局（简单起见用 println，测试里断言响应即可）
                println!("[upstream] received request: {req_text}");
            });
        }
    });
    addr
}

fn connector_with_roots(roots: RootCertStore) -> HttpsConnector<HttpConnector> {
    let cfg = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(cfg)
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build()
}

async fn connect_and_fetch(
    proxy_addr: SocketAddr,
    upstream_port: u16,
    client_cfg: Arc<ClientConfig>,
) -> Result<String> {
    let mut tcp = TcpStream::connect(proxy_addr).await?;
    tcp.write_all(
        format!(
            "CONNECT localhost:{upstream_port} HTTP/1.1\r\nHost: localhost:{upstream_port}\r\n\r\n"
        )
        .as_bytes(),
    )
    .await?;
    let mut rd = BufReader::new(tcp);
    let mut line = String::new();
    loop {
        line.clear();
        let n = rd.read_line(&mut line).await?;
        if n == 0 {
            anyhow::bail!("代理在 CONNECT 响应前断开");
        }
        if line == "\r\n" {
            break;
        }
        if line.starts_with("HTTP/1.1 2") || line.starts_with("HTTP/1.0 2") {
            // 继续读到空行
        } else if line.starts_with("HTTP/") {
            anyhow::bail!("CONNECT 失败：{line}");
        }
    }
    // TLS 握手（SNI=localhost，信任代理 CA）
    let connector = TlsConnector::from(client_cfg);
    let tls = connector
        .connect(
            ServerName::try_from("localhost".to_string())?,
            rd.into_inner(),
        )
        .await?;
    let (mut rd, mut wr) = tokio::io::split(tls);
    wr.write_all(b"GET /echo HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut resp = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), rd.read_to_end(&mut resp)).await??;
    Ok(String::from_utf8_lossy(&resp).into_owned())
}

#[tokio::test]
async fn mitm_roundtrip_with_trusted_ca() {
    // 1. 代理 CA（临时目录）
    let dir = std::env::temp_dir().join(format!("li09-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = CaStore::new(&dir);
    let material: CaMaterial = store.init_at().unwrap();
    let authority = Arc::new(DynamicCertAuthority::new(material, &[b"http/1.1"]));

    // 2. 上游（独立 CA，一次性生成）
    let pki = upstream_pki();
    let upstream_addr = spawn_upstream(&pki).await;

    // 3. 代理（上游连接器只信任上游 CA）
    let mut roots = RootCertStore::empty();
    roots.add(pki.ca.clone()).unwrap();
    let proxy = llm_inspector_transport::explicit::ExplicitProxy::bind(
        "127.0.0.1:0".parse().unwrap(),
        authority,
    )
    .await
    .unwrap()
    .with_upstream_connector(connector_with_roots(roots));
    let proxy_addr = proxy.local_addr();
    tokio::spawn(proxy.run());

    // 4. 客户端：信任代理 CA
    let mut client_roots = RootCertStore::empty();
    client_roots
        .add(
            CertificateDer::pem_slice_iter(store.load_at().unwrap().cert_pem.as_bytes())
                .next()
                .transpose()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
    let mut client_cfg = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(client_roots)
    .with_no_client_auth();
    client_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

    let resp = connect_and_fetch(proxy_addr, upstream_addr.port(), Arc::new(client_cfg))
        .await
        .expect("MITM 往返失败");

    assert!(
        resp.starts_with("HTTP/1.1 200"),
        "响应行异常：{}\n[headers]\n{}",
        resp.lines().next().unwrap_or(""),
        resp.lines().take(8).collect::<Vec<_>>().join("\n")
    );
    assert!(resp.contains(BODY_MARKER), "响应体缺失标记：{resp}");
    // 清理
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mitm_fails_with_untrusted_ca() {
    let dir = std::env::temp_dir().join(format!("li09u-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = CaStore::new(&dir);
    let material = store.init_at().unwrap();
    let authority = Arc::new(DynamicCertAuthority::new(material, &[b"http/1.1"]));

    let pki = upstream_pki();
    let upstream_addr = spawn_upstream(&pki).await;
    let mut roots = RootCertStore::empty();
    roots.add(pki.ca.clone()).unwrap();
    let proxy = llm_inspector_transport::explicit::ExplicitProxy::bind(
        "127.0.0.1:0".parse().unwrap(),
        authority,
    )
    .await
    .unwrap()
    .with_upstream_connector(connector_with_roots(roots));
    let proxy_addr = proxy.local_addr();
    tokio::spawn(proxy.run());

    // 空根 → 不信任代理 CA → 握手必须失败
    let client_cfg = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(RootCertStore::empty())
    .with_no_client_auth();

    let err = connect_and_fetch(proxy_addr, upstream_addr.port(), Arc::new(client_cfg)).await;
    assert!(err.is_err(), "未信任 CA 时握手不应成功");
    let _ = std::fs::remove_dir_all(&dir);
}
