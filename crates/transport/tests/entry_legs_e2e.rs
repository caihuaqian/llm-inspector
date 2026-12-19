//! 入口腿 1:1 收口验收（83 号任务二/任务三）。
//!
//! - `connect_refusal_relayed_verbatim`：mock 代理对 CONNECT 回 407 ——
//!   应用收到**代理的真实应答字节**（不再是我们抢先伪造的 200）
//! - `non_http_alpn_blind_tunnel`：客户端声明 webrtc ALPN —— ClientHello
//!   原始字节回放 + 双向盲中继，TLS 会话端到端属于客户端与真实服务器

use std::sync::Arc;

use llm_inspector_capture_core::{CapturedConnection, CapturedStream, ConnectionId, Destination};
use llm_inspector_tls_mitm::{CLIENT_ALPN, CaMaterial, DynamicCertAuthority};
use llm_inspector_transport::entry::{PipelineCtx, handle_captured};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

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

async fn read_http_head<S: AsyncReadExt + Unpin>(s: &mut S) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    loop {
        s.read_exact(&mut b).await?;
        buf.push(b[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
        anyhow::ensure!(buf.len() < 8192, "HTTP 头过长");
    }
    Ok(buf)
}

/// mock HTTP 代理：读 CONNECT，回固定应答（407 或任意注入字节）。
async fn spawn_mock_proxy(
    reply: &'static [u8],
) -> std::io::Result<(std::net::SocketAddr, Arc<tokio::sync::Mutex<Vec<u8>>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let seen_ret = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                continue;
            };
            let head = match read_http_head(&mut sock).await {
                Ok(h) => h,
                Err(_) => continue,
            };
            *seen.lock().await = head;
            let _ = sock.write_all(reply).await;
            // 应答后保持连接到对端关闭（与真实代理一致）
            let mut sink = [0u8; 64];
            let _ = sock.read(&mut sink).await;
        }
    });
    Ok((addr, seen_ret))
}

async fn make_ctx() -> anyhow::Result<Arc<PipelineCtx>> {
    let dir = tempfile::tempdir()?;
    let store = llm_inspector_tls_mitm::CaStore::new(dir.path().join("ca"));
    let material = store.init_at()?;
    let (rx, obs) = llm_inspector_transport::observe::ObsSink::new(64);
    llm_inspector_transport::observe::spawn_observer(rx, Some(&temp_jsonl("legs")))?;
    Ok(Arc::new(PipelineCtx {
        authority: Arc::new(DynamicCertAuthority::new(material, CLIENT_ALPN)),
        obs,
        obs_gate: None,
        upstream_roots: None,
        mitm_bypass: Arc::new(llm_inspector_transport::mitm_bypass::MitmBypassController::default()),
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connect_refusal_relayed_verbatim() {
    // 83 号任务二：代理 407 → 应用收到真实应答（不是伪造 200 后断连）
    const REPLY: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\n\
         Proxy-Authenticate: Basic realm=\"mock\"\r\n\r\n";
    let (proxy_addr, seen) = spawn_mock_proxy(REPLY).await.unwrap();
    let ctx = make_ctx().await.unwrap();

    let (mut client, server_io) = tokio::io::duplex(4096);
    let conn = CapturedConnection {
        id: ConnectionId(1),
        process: None,
        source: "127.0.0.1:0".parse().unwrap(),
        destination: Destination::Resolved(proxy_addr),
        stream: CapturedStream::new(server_io),
        preconnected: None,
    };
    let task = tokio::spawn(handle_captured(conn, ctx));

    // 应用发 CONNECT（原始字节，代理应原样收到）
    let request = b"CONNECT upstream.example:443 HTTP/1.1\r\nHost: upstream.example:443\r\n\r\n";
    client.write_all(request).await.unwrap();

    // 应用收到代理的真实 407（逐字节）
    let mut got = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while got.len() < REPLY.len() && std::time::Instant::now() < deadline {
        let mut chunk = [0u8; 256];
        match tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut chunk)).await
        {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => got.extend_from_slice(&chunk[..n]),
        }
    }
    assert_eq!(&got, REPLY, "应用的 CONNECT 应答必须是代理的真实字节");
    // 代理收到的请求与应用所发逐字节一致（verbatim 中继）
    assert_eq!(&*seen.lock().await, request);
    drop(client);
    let _ = task.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn non_http_alpn_blind_tunnel() -> anyhow::Result<()> {
    // 83 号任务三：webrtc ALPN → 盲隧道，TLS 端到端
    // 上游 PKI
    let ca_key = KeyPair::generate()?;
    let mut ca = CertificateParams::new(Vec::new())?;
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "blind ca");
    ca.distinguished_name = dn;
    let ca_cert = ca.self_signed(&ca_key)?;
    let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key)?;

    let leaf_key = KeyPair::generate()?;
    let mut leaf = CertificateParams::new(vec!["localhost".to_string()])?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "blind leaf");
    leaf.distinguished_name = dn;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer)?;

    let mut cfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf_cert.der().clone()],
        PrivateKeyDer::from(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
    )?;
    cfg.alpn_protocols = vec![b"webrtc".to_vec()];
    let acceptor = tokio_rustls::server::TlsAcceptor::from(Arc::new(cfg));

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let upstream_addr = listener.local_addr().unwrap();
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
                // 回显服务（明文 TLS 后）
                let mut buf = [0u8; 128];
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                loop {
                    match tls.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tls.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });

    // 管道入口（真实 handle_captured，含盲隧道分叉）
    let entry = TcpListener::bind("127.0.0.1:0").await?;
    let entry_addr = entry.local_addr().unwrap();
    let ctx = make_ctx().await?;
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = entry.accept().await else {
                continue;
            };
            let peer = sock.peer_addr().ok();
            let conn = CapturedConnection {
                id: ConnectionId(9),
                process: None,
                source: peer.unwrap_or("127.0.0.1:0".parse().unwrap()),
                destination: Destination::Resolved(upstream_addr),
                stream: CapturedStream::new(sock),
                preconnected: None,
            };
            let ctx = Arc::clone(&ctx);
            tokio::spawn(handle_captured(conn, ctx));
        }
    });

    // 客户端：rustls，ALPN 只声明 webrtc——LIS 不可服务 → 必须盲隧道
    let mut roots = RootCertStore::empty();
    roots.add(ca_cert.der().clone())?;
    let mut ccfg = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    ccfg.alpn_protocols = vec![b"webrtc".to_vec()];
    let connector = TlsConnector::from(Arc::new(ccfg));

    let tcp = TcpStream::connect(entry_addr).await?;
    let mut tls = connector
        .connect(ServerName::try_from("localhost".to_string())?, tcp)
        .await
        .expect("盲隧道下端到端 TLS 握手必须成功");

    // 端到端回显
    tls.write_all(b"blind-ping").await?;
    let mut buf = [0u8; 16];
    let n = tokio::time::timeout(std::time::Duration::from_secs(5), tls.read(&mut buf))
        .await
        .expect("回显超时")?;
    assert_eq!(&buf[..n], b"blind-ping");
    // 协商出的 ALPN 是端到端的（LIS 没有参与 TLS）
    assert_eq!(
        tls.get_ref().1.alpn_protocol(),
        Some(&b"webrtc"[..]),
        "ALPN 端到端协商，LIS 不篡改"
    );
    Ok(())
}
