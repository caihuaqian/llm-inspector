//! 101 号：SOCKS5 代理腿端到端。
//!
//! 应用 → LIS（真实的 `handle_captured`，站在 SOCKS5 代理的位置上）→ mock SOCKS5 代理
//! （会校验账号密码、会真的转发到上游）→ mock 上游。断言协商的每一步都是应用与
//! 真实代理之间的字节原样往返，LIS 不替任何一方做决定：
//!
//! - 账号密码代理 + TLS MITM：认证原样中继，隧道里的请求响应被完整观测，凭据零痕迹
//! - 密码错误：应用精确收到代理回的 `[0x01, 0x01]`
//! - 免密代理：回归；隧道里是明文 HTTP 时照样观测
//! - 代理选了 LIS 看不透的方法（GSSAPI）：应用发的方法列表原样到达代理，之后盲隧道
//! - 代理没有可接受的方法：应用精确收到 `[0x05, 0xFF]`
//! - BIND 命令：应用收到代理的真实应答，之后的字节照常透传

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use llm_inspector_capture_core::{CapturedConnection, CapturedStream, ConnectionId, Destination};
use llm_inspector_tls_mitm::{CLIENT_ALPN, CaStore, DynamicCertAuthority};
use llm_inspector_trace_model::{HttpObsEvent, ObsEvent};
use llm_inspector_transport::entry::{PipelineCtx, handle_captured};
use llm_inspector_transport::observe::{ObsSink, SinkEvent};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc};

const NO_AUTH: u8 = 0x00;
const GSSAPI: u8 = 0x01;
const USERNAME_PASSWORD: u8 = 0x02;
const NO_ACCEPTABLE: u8 = 0xff;

// ―― mock SOCKS5 代理 ――

#[derive(Clone, Copy)]
struct ProxySpec {
    /// 代理认的方法；应用没提就回 0xFF
    method: u8,
    user: &'static str,
    pass: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    /// 应用发来的方法列表（原样）
    Greeting(Vec<u8>),
    Auth {
        ver: u8,
        user: String,
        pass: String,
    },
    Connect {
        cmd: u8,
        host: String,
        port: u16,
    },
    /// 盲隧道里透传过来的字节
    Raw(String),
}

const OK_V4: &[u8] = &[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0];
const CMD_UNSUPPORTED: &[u8] = &[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0];

type SeenList = Arc<Mutex<Vec<Seen>>>;

async fn spawn_proxy(spec: ProxySpec) -> anyhow::Result<(SocketAddr, SeenList)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let list = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let list = Arc::clone(&list);
            tokio::spawn(async move {
                let _ = serve_proxy(sock, spec, list).await;
            });
        }
    });
    Ok((addr, seen))
}

async fn serve_proxy(mut sock: TcpStream, spec: ProxySpec, seen: SeenList) -> anyhow::Result<()> {
    let mut two = [0u8; 2];
    sock.read_exact(&mut two).await?;
    let mut methods = vec![0u8; two[1] as usize];
    sock.read_exact(&mut methods).await?;
    seen.lock().await.push(Seen::Greeting(methods.clone()));
    let pick = if methods.contains(&spec.method) {
        spec.method
    } else {
        NO_ACCEPTABLE
    };
    sock.write_all(&[0x05, pick]).await?;
    if pick == NO_ACCEPTABLE {
        return Ok(());
    }
    if pick == USERNAME_PASSWORD {
        let mut v = [0u8; 2];
        sock.read_exact(&mut v).await?;
        let mut name = vec![0u8; v[1] as usize];
        sock.read_exact(&mut name).await?;
        let mut len = [0u8; 1];
        sock.read_exact(&mut len).await?;
        let mut pass = vec![0u8; len[0] as usize];
        sock.read_exact(&mut pass).await?;
        let (user, pass) = (String::from_utf8(name)?, String::from_utf8(pass)?);
        let ok = v[0] == 0x01 && user == spec.user && pass == spec.pass;
        seen.lock().await.push(Seen::Auth {
            ver: v[0],
            user,
            pass,
        });
        sock.write_all(&[0x01, u8::from(!ok)]).await?;
        if !ok {
            return Ok(());
        }
    }
    if pick != NO_AUTH && pick != USERNAME_PASSWORD {
        // GSSAPI 之类：之后的内容加了一层我们看不见的壳，原样回显
        return echo(&mut sock, seen).await;
    }
    let mut head = [0u8; 4];
    sock.read_exact(&mut head).await?;
    let (host, port) = read_target(&mut sock, head[3]).await?;
    seen.lock().await.push(Seen::Connect {
        cmd: head[1],
        host: host.clone(),
        port,
    });
    if head[1] != 0x01 {
        sock.write_all(CMD_UNSUPPORTED).await?;
        return echo(&mut sock, seen).await;
    }
    match TcpStream::connect((host.as_str(), port)).await {
        Ok(mut upstream) => {
            sock.write_all(OK_V4).await?;
            tokio::io::copy_bidirectional(&mut sock, &mut upstream).await?;
        }
        Err(_) => {
            sock.write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await?
        }
    }
    Ok(())
}

/// 之后收到的字节原样回显，并记下来
async fn echo(sock: &mut TcpStream, seen: SeenList) -> anyhow::Result<()> {
    let mut buf = [0u8; 512];
    loop {
        let n = match sock.read(&mut buf).await {
            Ok(0) | Err(_) => return Ok(()),
            Ok(n) => n,
        };
        seen.lock()
            .await
            .push(Seen::Raw(String::from_utf8_lossy(&buf[..n]).into_owned()));
        sock.write_all(&buf[..n]).await?;
    }
}

async fn read_target(sock: &mut TcpStream, atyp: u8) -> anyhow::Result<(String, u16)> {
    let host = match atyp {
        0x01 => {
            let mut b = [0u8; 4];
            sock.read_exact(&mut b).await?;
            std::net::Ipv4Addr::from(b).to_string()
        }
        0x04 => {
            let mut b = [0u8; 16];
            sock.read_exact(&mut b).await?;
            std::net::Ipv6Addr::from(b).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            sock.read_exact(&mut len).await?;
            let mut b = vec![0u8; len[0] as usize];
            sock.read_exact(&mut b).await?;
            String::from_utf8(b)?
        }
        other => anyhow::bail!("ATYP {other:#x}"),
    };
    let mut p = [0u8; 2];
    sock.read_exact(&mut p).await?;
    Ok((host, u16::from_be_bytes(p)))
}

// ―― mock 上游：HTTP（可选 TLS），记录请求行，回 200 ――

struct UpstreamTls {
    ca: CertificateDer<'static>,
    server: Arc<tokio_rustls::rustls::ServerConfig>,
}

fn upstream_tls() -> UpstreamTls {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "socks5 upstream ca");
    ca.distinguished_name = dn;
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "socks5 upstream");
    leaf.distinguished_name = dn;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
    let mut server = tokio_rustls::rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf_cert.der().clone()],
        PrivateKeyDer::from(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
    )
    .unwrap();
    server.alpn_protocols = vec![b"http/1.1".to_vec()];
    UpstreamTls {
        ca: ca_cert.der().clone(),
        server: Arc::new(server),
    }
}

const BODY: &str = r#"{"ok":true}"#;

/// 返回 (端口, 收到的请求行)。`linger`：回完之后把连接留多久再关（0 = 立刻关）
async fn spawn_upstream(
    tls: Option<Arc<tokio_rustls::rustls::ServerConfig>>,
    linger: Duration,
) -> anyhow::Result<(u16, Arc<Mutex<Vec<String>>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let reqs = Arc::clone(&requests);
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let reqs = Arc::clone(&reqs);
            let tls = tls.clone();
            tokio::spawn(async move {
                let served = match tls {
                    Some(cfg) => match tokio_rustls::TlsAcceptor::from(cfg).accept(sock).await {
                        Ok(stream) => serve_upstream(stream, reqs, linger).await,
                        Err(e) => Err(e.into()),
                    },
                    None => serve_upstream(sock, reqs, linger).await,
                };
                let _ = served;
            });
        }
    });
    Ok((port, requests))
}

async fn serve_upstream<S>(
    mut stream: S,
    requests: Arc<Mutex<Vec<String>>>,
    linger: Duration,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut b).await?;
        head.push(b[0]);
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    requests
        .lock()
        .await
        .push(text.lines().next().unwrap_or("").to_string());
    let mut body = vec![0u8; content_length(&text)];
    if !body.is_empty() {
        stream.read_exact(&mut body).await?;
    }
    stream
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{BODY}",
                BODY.len()
            )
            .as_bytes(),
        )
        .await?;
    // 连接池里的 keep-alive：回完之后把连接再留一会儿
    tokio::time::sleep(linger).await;
    Ok(())
}

// ―― 管道入口与上下文 ――

/// LIS 自己的 CA（应用要信任它）；给了上游 CA 时 LIS 也信任 mock 上游
async fn make_ctx(
    upstream_ca: Option<CertificateDer<'static>>,
) -> anyhow::Result<(Arc<PipelineCtx>, mpsc::Receiver<SinkEvent>, String)> {
    let dir = tempfile::tempdir()?;
    let material = CaStore::new(dir.path().join("ca")).init_at()?;
    let cert_pem = material.cert_pem.clone();
    let (rx, obs) = ObsSink::new(1024);
    let roots = upstream_ca.map(|ca| {
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        roots.add(ca).unwrap();
        roots
    });
    Ok((
        Arc::new(PipelineCtx {
            authority: Arc::new(DynamicCertAuthority::new(material, CLIENT_ALPN)),
            obs,
            obs_gate: None,
            upstream_roots: roots,
            mitm_bypass: Arc::new(llm_inspector_transport::mitm_bypass::MitmBypassController::default()),
        }),
        rx,
        cert_pem,
    ))
}

/// 每条进来的连接都当成"应用连 SOCKS5 代理"
async fn spawn_entry(proxy_addr: SocketAddr, ctx: Arc<PipelineCtx>) -> anyhow::Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        let mut next = 0;
        while let Ok((sock, _)) = listener.accept().await {
            next += 1;
            let ctx = Arc::clone(&ctx);
            tokio::spawn(handle_captured(
                CapturedConnection {
                    id: ConnectionId(next),
                    process: None,
                    source: "127.0.0.1:0".parse().unwrap(),
                    destination: Destination::Resolved(proxy_addr),
                    stream: CapturedStream::new(sock),
                    preconnected: None,
                },
                ctx,
            ));
        }
    });
    Ok(addr)
}

// ―― 应用这一侧的小工具 ――

/// 发一段、收回 `n` 字节
async fn ask(app: &mut TcpStream, bytes: &[u8], n: usize) -> anyhow::Result<Vec<u8>> {
    app.write_all(bytes).await?;
    let mut got = vec![0u8; n];
    tokio::time::timeout(Duration::from_secs(5), app.read_exact(&mut got)).await??;
    Ok(got)
}

fn auth_request(user: &str, pass: &str) -> Vec<u8> {
    let mut req = vec![0x01, user.len() as u8];
    req.extend_from_slice(user.as_bytes());
    req.push(pass.len() as u8);
    req.extend_from_slice(pass.as_bytes());
    req
}

fn connect_request(cmd: u8, host: &str, port: u16) -> Vec<u8> {
    let mut req = vec![0x05, cmd, 0x00, 0x03, host.len() as u8];
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    req
}

/// 读完一个带 Content-Length 的 HTTP 响应
async fn http_round_trip(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    request: &str,
) -> anyhow::Result<String> {
    stream.write_all(request.as_bytes()).await?;
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut b).await?;
        head.push(b[0]);
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut body = vec![0u8; content_length(&text)];
    stream.read_exact(&mut body).await?;
    Ok(text.lines().next().unwrap_or("").to_string())
}

fn content_length(head: &str) -> usize {
    for line in head.lines() {
        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            return v.trim().parse().unwrap_or(0);
        }
    }
    0
}

async fn drain(rx: &mut mpsc::Receiver<SinkEvent>) -> Vec<SinkEvent> {
    // 等观测事件排到队列里
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

fn has_request(events: &[SinkEvent], method: &str, path: &str) -> bool {
    events.iter().any(|ev| {
        matches!(
            ev,
            SinkEvent::Http(HttpObsEvent::RequestStart {
                method: m,
                path: p,
                ..
            }) if m == method && p == path
        )
    })
}

fn count(events: &[SinkEvent], want: fn(&HttpObsEvent) -> bool) -> usize {
    events
        .iter()
        .filter(|ev| matches!(ev, SinkEvent::Http(e) if want(e)))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn username_password_proxy_then_tls_mitm_is_observed() -> anyhow::Result<()> {
    let up = upstream_tls();
    let (up_port, requests) =
        spawn_upstream(Some(Arc::clone(&up.server)), Duration::from_secs(3)).await?;
    let (proxy_addr, seen) = spawn_proxy(ProxySpec {
        method: USERNAME_PASSWORD,
        user: "alice",
        pass: "s3cr3t",
    })
    .await?;
    let (ctx, mut events, lis_ca) = make_ctx(Some(up.ca.clone())).await?;
    let entry = spawn_entry(proxy_addr, ctx).await?;

    let mut app = TcpStream::connect(entry).await?;
    // greeting：应用提了免密和账号密码两种；代理要的是账号密码
    assert_eq!(
        ask(&mut app, &[0x05, 0x02, NO_AUTH, USERNAME_PASSWORD], 2).await?,
        [0x05, USERNAME_PASSWORD],
        "代理选了什么应用就收到什么",
    );
    // RFC 1929 子握手原样往返
    assert_eq!(
        ask(&mut app, &auth_request("alice", "s3cr3t"), 2).await?,
        [0x01, 0x00]
    );
    // CONNECT localhost:<上游>：代理回的应答是 IPv4 地址型，10 字节
    let reply = ask(&mut app, &connect_request(0x01, "localhost", up_port), 10).await?;
    assert_eq!(reply.as_slice(), OK_V4);

    // 隧道里跑 TLS + HTTP
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.add(
        CertificateDer::pem_slice_iter(lis_ca.as_bytes())
            .next()
            .unwrap()
            .unwrap(),
    )?;
    let mut cfg = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
    let mut tls = connector
        .connect(ServerName::try_from("localhost")?, app)
        .await
        .expect("隧道里的 TLS 握手（经 LIS）应当成功");
    let body = r#"{"model":"claude-x","max_tokens":16,"messages":[]}"#;
    let status = http_round_trip(
        &mut tls,
        &format!(
            "POST /v1/messages HTTP/1.1\r\nHost: localhost:{up_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ),
    )
    .await?;
    assert!(status.contains("200"), "应用应收到上游的 200：{status}");
    assert_eq!(
        requests.lock().await.last().map(String::as_str),
        Some("POST /v1/messages HTTP/1.1"),
        "上游收到明文请求"
    );

    // 观测：明文的请求与响应都记到了
    let events = drain(&mut events).await;
    assert!(has_request(&events, "POST", "/v1/messages"), "{events:#?}");
    let is_chunk = |e: &HttpObsEvent| {
        matches!(
            e,
            HttpObsEvent::RequestChunk { .. } | HttpObsEvent::ResponseChunk { .. }
        )
    };
    assert!(count(&events, is_chunk) >= 2, "{events:#?}");
    // 结案信号：响应带 Content-Length、连接还没关（上游的 keep-alive 还开着），
    // 这一次调用也必须当场结案，不能等连接关闭
    assert_eq!(
        count(&events, |e| matches!(
            e,
            HttpObsEvent::RequestComplete { .. }
        )),
        1,
        "{events:#?}"
    );
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, SinkEvent::Flow(ObsEvent::FlowEnd { .. }))),
        "连接还开着，不该有 FlowEnd"
    );
    assert!(matches!(
        events[0],
        SinkEvent::Flow(ObsEvent::FlowStart { .. })
    ));

    // 凭据零痕迹：观测事件里一个字节都不能出现
    let dump = format!("{events:#?}");
    assert!(
        !dump.contains("s3cr3t") && !dump.contains("alice"),
        "观测事件里出现了凭据"
    );

    // 代理看到的都是应用的原话
    let seen = seen.lock().await.clone();
    assert!(seen.contains(&Seen::Greeting(vec![NO_AUTH, USERNAME_PASSWORD])));
    assert!(seen.contains(&Seen::Auth {
        ver: 0x01,
        user: "alice".into(),
        pass: "s3cr3t".into()
    }));
    assert!(seen.contains(&Seen::Connect {
        cmd: 0x01,
        host: "localhost".into(),
        port: up_port
    }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wrong_password_is_relayed_verbatim() -> anyhow::Result<()> {
    let (proxy_addr, seen) = spawn_proxy(ProxySpec {
        method: USERNAME_PASSWORD,
        user: "alice",
        pass: "s3cr3t",
    })
    .await?;
    let (ctx, _events, _ca) = make_ctx(None).await?;
    let entry = spawn_entry(proxy_addr, ctx).await?;

    let mut app = TcpStream::connect(entry).await?;
    assert_eq!(
        ask(&mut app, &[0x05, 0x01, USERNAME_PASSWORD], 2).await?,
        [0x05, USERNAME_PASSWORD]
    );
    // 密码错了：应用精确收到代理回的 [0x01, 0x01]，不是连接被提前掐断，也不是 0xFF
    assert_eq!(
        ask(&mut app, &auth_request("alice", "wrong"), 2).await?,
        [0x01, 0x01]
    );
    // 之后连接结束
    let mut one = [0u8; 1];
    let ended = tokio::time::timeout(Duration::from_secs(5), app.read(&mut one)).await;
    assert!(matches!(ended, Ok(Ok(0))), "应用应看到连接结束：{ended:?}");
    assert!(seen.lock().await.contains(&Seen::Auth {
        ver: 0x01,
        user: "alice".into(),
        pass: "wrong".into()
    }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn noauth_proxy_and_plain_http_in_tunnel() -> anyhow::Result<()> {
    let (up_port, requests) = spawn_upstream(None, Duration::ZERO).await?;
    let (proxy_addr, seen) = spawn_proxy(ProxySpec {
        method: NO_AUTH,
        user: "",
        pass: "",
    })
    .await?;
    let (ctx, mut events, _ca) = make_ctx(None).await?;
    let entry = spawn_entry(proxy_addr, ctx).await?;

    let mut app = TcpStream::connect(entry).await?;
    assert_eq!(
        ask(&mut app, &[0x05, 0x01, NO_AUTH], 2).await?,
        [0x05, NO_AUTH]
    );
    assert_eq!(
        ask(&mut app, &connect_request(0x01, "localhost", up_port), 10).await?,
        OK_V4
    );
    // 隧道里是明文 HTTP：照样观测（与直连腿同一个分诊）
    let status = http_round_trip(
        &mut app,
        &format!("GET /v1/models HTTP/1.1\r\nHost: localhost:{up_port}\r\n\r\n"),
    )
    .await?;
    assert!(status.contains("200"), "{status}");
    assert_eq!(
        requests.lock().await.last().map(String::as_str),
        Some("GET /v1/models HTTP/1.1")
    );
    let events = drain(&mut events).await;
    assert!(has_request(&events, "GET", "/v1/models"), "{events:#?}");
    assert!(seen.lock().await.contains(&Seen::Connect {
        cmd: 0x01,
        host: "localhost".into(),
        port: up_port
    }));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn opaque_method_keeps_greeting_verbatim_and_blinds() -> anyhow::Result<()> {
    // 代理认 GSSAPI；应用提了 GSSAPI 和免密。LIS 不改写应用的方法列表——代理选了
    // GSSAPI，隧道里是密文，剩余字节盲隧道
    let (proxy_addr, seen) = spawn_proxy(ProxySpec {
        method: GSSAPI,
        user: "",
        pass: "",
    })
    .await?;
    let (ctx, mut events, _ca) = make_ctx(None).await?;
    let entry = spawn_entry(proxy_addr, ctx).await?;

    let mut app = TcpStream::connect(entry).await?;
    assert_eq!(
        ask(&mut app, &[0x05, 0x02, GSSAPI, NO_AUTH], 2).await?,
        [0x05, GSSAPI]
    );
    assert_eq!(
        ask(&mut app, b"kerberos-wrapped", 16).await?,
        b"kerberos-wrapped"
    );
    assert!(
        seen.lock()
            .await
            .contains(&Seen::Greeting(vec![GSSAPI, NO_AUTH])),
        "方法列表原样到达代理"
    );
    let events = drain(&mut events).await;
    assert!(
        !events.iter().any(|ev| matches!(ev, SinkEvent::Http(_))),
        "盲隧道零观测：{events:#?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_acceptable_method_reaches_the_app_verbatim() -> anyhow::Result<()> {
    let (proxy_addr, _seen) = spawn_proxy(ProxySpec {
        method: USERNAME_PASSWORD,
        user: "alice",
        pass: "s3cr3t",
    })
    .await?;
    let (ctx, _events, _ca) = make_ctx(None).await?;
    let entry = spawn_entry(proxy_addr, ctx).await?;

    let mut app = TcpStream::connect(entry).await?;
    // 应用只提免密，代理只认账号密码
    assert_eq!(
        ask(&mut app, &[0x05, 0x01, NO_AUTH], 2).await?,
        [0x05, NO_ACCEPTABLE]
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bind_command_gets_the_real_reply_then_blinds() -> anyhow::Result<()> {
    let (proxy_addr, seen) = spawn_proxy(ProxySpec {
        method: NO_AUTH,
        user: "",
        pass: "",
    })
    .await?;
    let (ctx, _events, _ca) = make_ctx(None).await?;
    let entry = spawn_entry(proxy_addr, ctx).await?;

    let mut app = TcpStream::connect(entry).await?;
    assert_eq!(
        ask(&mut app, &[0x05, 0x01, NO_AUTH], 2).await?,
        [0x05, NO_AUTH]
    );
    // BIND：代理的真实应答（"不支持该命令"）原样到达应用，连接没有被提前掐断
    assert_eq!(
        ask(&mut app, &connect_request(0x02, "localhost", 80), 10).await?,
        CMD_UNSUPPORTED
    );
    assert_eq!(ask(&mut app, b"bind-followup", 13).await?, b"bind-followup");
    assert!(seen.lock().await.contains(&Seen::Connect {
        cmd: 0x02,
        host: "localhost".into(),
        port: 80
    }));
    assert!(
        seen.lock()
            .await
            .contains(&Seen::Raw("bind-followup".into()))
    );
    Ok(())
}
