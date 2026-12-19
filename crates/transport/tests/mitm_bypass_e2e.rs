//! 123 号端到端验收：静态 `mitm_bypass` 规则 + 握手证书拒签自动熔断旁路 + 同主机双 TLS 栈隔离。

use std::net::SocketAddr;
use std::sync::Arc;

use llm_inspector_capture_core::{
    CapturedConnection, CapturedStream, ConnectionId, Destination, ProcessIdentity,
};
use llm_inspector_runtime_config::{BypassRuleSpec, MitmBypassConfig};
use llm_inspector_tls_mitm::{
    CLIENT_ALPN, CaStore, DynamicCertAuthority, read_client_hello_records,
};
use llm_inspector_trace_model::HttpObsEvent;
use llm_inspector_transport::entry::{PipelineCtx, handle_captured};
use llm_inspector_transport::mitm_bypass::MitmBypassController;
use llm_inspector_transport::observe::{ObsSink, SinkEvent};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;

struct MockUpstream {
    addr: SocketAddr,
    ca_der: CertificateDer<'static>,
}

/// 启动一个自签 PKI 的真实 HTTPS/1.1 上游服务器（回 `200 OK` + 回显请求行）。
async fn spawn_https_upstream(sans: &[&str]) -> anyhow::Result<MockUpstream> {
    let ca_key = KeyPair::generate()?;
    let mut ca = CertificateParams::new(Vec::new())?;
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "upstream real ca");
    ca.distinguished_name = dn;
    let ca_cert = ca.self_signed(&ca_key)?;
    let ca_der = ca_cert.der().clone();
    let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key)?;

    let leaf_key = KeyPair::generate()?;
    let mut leaf = CertificateParams::new(sans.iter().map(|s| (*s).to_string()).collect::<Vec<_>>())?;
    let mut ldn = DistinguishedName::new();
    ldn.push(DnType::CommonName, sans.first().copied().unwrap_or("localhost"));
    leaf.distinguished_name = ldn;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer)?;

    let mut scfg = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf_cert.der().clone()],
        PrivateKeyDer::from(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
    )?;
    scfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls::server::TlsAcceptor::from(Arc::new(scfg));

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                break;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(sock).await else {
                    return;
                };
                let mut req = Vec::new();
                let mut b = [0u8; 1];
                while tls.read_exact(&mut b).await.is_ok() {
                    req.push(b[0]);
                    if req.ends_with(b"\r\n\r\n") {
                        break;
                    }
                    if req.len() > 8192 {
                        return;
                    }
                }
                let first_line = String::from_utf8_lossy(&req)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
                let body = format!("UPSTREAM_OK:{first_line}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = tls.write_all(resp.as_bytes()).await;
                let _ = tls.shutdown().await;
            });
        }
    });

    Ok(MockUpstream { addr, ca_der })
}

async fn setup_entry(
    upstream_addr: SocketAddr,
    upstream_ca: CertificateDer<'static>,
    bypass_cfg: MitmBypassConfig,
    proc_name: &'static str,
) -> anyhow::Result<(
    SocketAddr,
    CertificateDer<'static>,
    Arc<MitmBypassController>,
    mpsc::Receiver<SinkEvent>,
)> {
    let dir = tempfile::tempdir()?;
    let material = CaStore::new(dir.path().join("ca")).init_at()?;
    let lis_ca_der = rustls_pemfile_cert(&material.cert_pem)?;
    let (rx, obs) = ObsSink::new(256);

    let mut upstream_roots = RootCertStore::empty();
    upstream_roots.add(upstream_ca)?;
    let ctrl = Arc::new(MitmBypassController::from_config(bypass_cfg));
    let ctx = Arc::new(PipelineCtx {
        authority: Arc::new(DynamicCertAuthority::new(material, CLIENT_ALPN)),
        obs,
        obs_gate: None,
        upstream_roots: Some(upstream_roots),
        mitm_bypass: Arc::clone(&ctrl),
    });

    let entry = TcpListener::bind("127.0.0.1:0").await?;
    let entry_addr = entry.local_addr()?;
    tokio::spawn(async move {
        let mut seq = 1u64;
        loop {
            let Ok((sock, peer)) = entry.accept().await else {
                break;
            };
            let id = ConnectionId(seq);
            seq += 1;
            let conn = CapturedConnection {
                id,
                process: Some(ProcessIdentity {
                    pid: 87822,
                    name: Some(proc_name.to_string()),
                    executable: None,
                }),
                source: peer,
                destination: Destination::Resolved(upstream_addr),
                stream: CapturedStream::new(sock),
                preconnected: None,
            };
            tokio::spawn(handle_captured(conn, Arc::clone(&ctx)));
        }
    });

    Ok((entry_addr, lis_ca_der, ctrl, rx))
}

fn rustls_pemfile_cert(pem: &str) -> anyhow::Result<CertificateDer<'static>> {
    use rustls::pki_types::pem::PemObject;
    Ok(CertificateDer::from_pem_slice(pem.as_bytes())?)
}

fn make_connector(trust_ca: CertificateDer<'static>, alpn: &[&[u8]]) -> anyhow::Result<TlsConnector> {
    let mut roots = RootCertStore::empty();
    roots.add(trust_ca)?;
    let mut ccfg = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    ccfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok(TlsConnector::from(Arc::new(ccfg)))
}

async fn https_get(
    connector: &TlsConnector,
    entry_addr: SocketAddr,
    sni: &str,
    path: &str,
) -> anyhow::Result<String> {
    let tcp = TcpStream::connect(entry_addr).await?;
    let mut tls = connector
        .connect(ServerName::try_from(sni.to_string())?, tcp)
        .await?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {sni}\r\nConnection: close\r\n\r\n");
    tls.write_all(req.as_bytes()).await?;
    let mut resp = Vec::new();
    tls.read_to_end(&mut resp).await?;
    Ok(String::from_utf8_lossy(&resp).into_owned())
}

fn count_observed_http_requests(rx: &mut mpsc::Receiver<SinkEvent>) -> Vec<String> {
    let mut paths = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let SinkEvent::Http(HttpObsEvent::RequestStart { path, .. }) = ev {
            paths.push(path);
        }
    }
    paths
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn static_mitm_bypass_zero_touch_blind_tunnel() -> anyhow::Result<()> {
    let upstream = spawn_https_upstream(&["credits.pinned.local"]).await?;
    let cfg = MitmBypassConfig {
        version: 1,
        auto_bypass: false,
        rules: vec![BypassRuleSpec::Host("*.pinned.local".into())],
    };
    let (entry_addr, _lis_ca, _ctrl, mut rx) =
        setup_entry(upstream.addr, upstream.ca_der.clone(), cfg, "WorkBuddy AI").await?;

    // 客户端只信任上游真实证书（不信任 LIS CA）：首条请求即命中静态规则走盲隧道端到端成功
    let pinned_client = make_connector(upstream.ca_der, &[b"http/1.1"])?;
    let resp = https_get(&pinned_client, entry_addr, "credits.pinned.local", "/api/credits")
        .await
        .expect("静态 mitm_bypass 下首条 Pinning 请求必须原生握手成功");
    assert!(resp.contains("UPSTREAM_OK:GET /api/credits HTTP/1.1"), "{resp}");
    assert!(
        count_observed_http_requests(&mut rx).is_empty(),
        "盲隧道连接不应产出明文 HTTP 观测事件"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auto_bypass_heals_on_fatal_alert_and_silent_eof() -> anyhow::Result<()> {
    let upstream =
        spawn_https_upstream(&["alert.workbuddy.local", "silent.workbuddy.local"]).await?;
    let (entry_addr, _lis_ca, ctrl, _rx) = setup_entry(
        upstream.addr,
        upstream.ca_der.clone(),
        MitmBypassConfig::default(),
        "WorkBuddy AI",
    )
    .await?;

    let pinned_client = make_connector(upstream.ca_der.clone(), &[b"http/1.1"])?;

    // 路径 1：标准 TLS 客户端收到 LIS 证书回 UnknownCA Fatal Alert → 单次失败即熔断，第 2 次重试直通！
    assert!(
        https_get(&pinned_client, entry_addr, "alert.workbuddy.local", "/api/login")
            .await
            .is_err(),
        "第 1 次尝试 MITM 被 Pinning 客户端拒签"
    );
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    let healed = https_get(&pinned_client, entry_addr, "alert.workbuddy.local", "/api/login")
        .await
        .expect("第 2 次重试必须命中自动熔断走盲隧道自愈成功");
    assert!(healed.contains("UPSTREAM_OK:GET /api/login HTTP/1.1"), "{healed}");

    // 路径 2：模拟 WorkBuddy Node 子进程静默关流（收到 LIS ServerHello 后不发 Alert 直接 EOF）
    // 先捕获一条 pinned_client 真实的 ClientHello 字节，保证与第 3 次重试拥有完全一致的 ch_fp
    let (mut probe_client, mut probe_server) = tokio::io::duplex(8192);
    let pc = pinned_client.clone();
    tokio::spawn(async move {
        let _ = pc
            .connect(
                ServerName::try_from("silent.workbuddy.local".to_string()).unwrap(),
                &mut probe_client,
            )
            .await;
    });
    let real_hello = read_client_hello_records(&mut probe_server).await?;

    for _ in 0..2 {
        let mut raw_tcp = TcpStream::connect(entry_addr).await?;
        raw_tcp.write_all(&real_hello).await?;
        // 读到 LIS 发来的首字节 ServerHello 后立即静默丢弃 socket（触发 tls handshake eof）
        let mut one = [0u8; 1];
        let _ = raw_tcp.read_exact(&mut one).await;
        drop(raw_tcp);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    }

    // 连续 2 次静默 EOF 后熔断器已 Open → 第 3 次真实客户端连接直接走盲隧道成功！
    let healed_eof =
        https_get(&pinned_client, entry_addr, "silent.workbuddy.local", "/api/credits")
            .await
            .expect("连续 2 次静默握手 EOF 后第 3 次重连必须走盲隧道成功");
    assert!(
        healed_eof.contains("UPSTREAM_OK:GET /api/credits HTTP/1.1"),
        "{healed_eof}"
    );

    let snapshot = ctrl.build_applied(llm_inspector_transport::mitm_bypass::now_ms());
    assert_eq!(snapshot.auto_tripped.len(), 2, "两个自动熔断主机均出现在回执快照中");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_host_dual_stack_isolation_for_workbuddy() -> anyhow::Result<()> {
    // 122 号真实场景：同进程连同一主机 www.workbuddy.local，
    // 栈 2（仅 http/1.1，不信任 LIS CA）拉积分，栈 1（h2 + http/1.1，信任 LIS CA）调 /v2/chat/completions
    let upstream = spawn_https_upstream(&["www.workbuddy.local"]).await?;
    let (entry_addr, lis_ca_der, _ctrl, mut rx) = setup_entry(
        upstream.addr,
        upstream.ca_der.clone(),
        MitmBypassConfig::default(),
        "WorkBuddy AI",
    )
    .await?;

    let llm_client = make_connector(lis_ca_der, &[b"h2", b"http/1.1"])?;
    let credits_pinned_client = make_connector(upstream.ca_der, &[b"http/1.1"])?;

    // 1) 积分客户端第 1 次被拒 → 触发 (WorkBuddy AI, www.workbuddy.local, ch_fp_2) 熔断
    assert!(
        https_get(&credits_pinned_client, entry_addr, "www.workbuddy.local", "/api/credits")
            .await
            .is_err()
    );
    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    // 2) 积分客户端重试 → 走盲隧道成功拿到积分！
    let credits_resp =
        https_get(&credits_pinned_client, entry_addr, "www.workbuddy.local", "/api/credits")
            .await
            .expect("积分客户端重试应经盲隧道成功");
    assert!(credits_resp.contains("UPSTREAM_OK:GET /api/credits HTTP/1.1"));

    // 3) 同一时刻，LLM 客户端连同一个 www.workbuddy.local 发模型调用 → ch_fp 不同，100% 照常 MITM 解密！
    let llm_resp =
        https_get(&llm_client, entry_addr, "www.workbuddy.local", "/v2/chat/completions")
            .await
            .expect("LLM 客户端信任 LIS CA 必须正常走 MITM 成功");
    assert!(llm_resp.contains("UPSTREAM_OK:GET /v2/chat/completions HTTP/1.1"));

    // 给异步旁路一点时间投递观测事件
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let observed = count_observed_http_requests(&mut rx);
    assert_eq!(observed.len(), 1, "只应观测到被解密的 LLM 请求: {observed:?}");
    assert!(
        observed[0].ends_with("/v2/chat/completions"),
        "LLM 请求明文路径必须被完整捕获: {observed:?}"
    );
    Ok(())
}
