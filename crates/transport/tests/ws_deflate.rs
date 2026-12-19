//! 109 号：两端协商了 permessage-deflate 的 WebSocket 经 LIS 帧桥后被关。
//!
//! 线上形态（2026-12-17 实测）：codex 的 Responses WebSocket、Edge 里 ChatGPT 网页的
//! WebSocket，升级请求都带 `Sec-WebSocket-Extensions: permessage-deflate`；101 之后
//! 客户端→服务端方向一帧都没记到，服务端方向只回了一个空 close。
//!
//! 两端都用裸 TLS 读写原始帧（tokio-tungstenite 0.27 没有压缩特性，造不出压缩帧）。
//!
//! 用例 A 只把 RSV1 置位、载荷不压缩（桥不得因为 RSV 位拒帧）；
//! 用例 B 发真正压缩的消息（分两片），断言：字节原样过桥、记录是明文、
//! 关闭握手如实、`serve_observed` 等连接真正结束才返回（透明性）。

use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use llm_inspector_tls_mitm::{CLIENT_ALPN, CaMaterial, DynamicCertAuthority};
use llm_inspector_transport::forward::ProxyLeg;
use llm_inspector_transport::upstream_conn::{UpstreamSpec, connect_upstream};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};

struct Pki {
    leaf: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
    ca: CertificateDer<'static>,
}

fn pki() -> Pki {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "deflate ca");
    ca.distinguished_name = dn;
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key).unwrap();

    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "deflate leaf");
    leaf.distinguished_name = dn;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
    Pki {
        leaf: leaf_cert.der().clone(),
        key: PrivateKeyDer::from(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
        ca: ca_cert.der().clone(),
    }
}

fn server_cfg(p: &Pki) -> Arc<ServerConfig> {
    let mut cfg = ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![p.leaf.clone()], p.key.clone_key())
    .unwrap();
    cfg.alpn_protocols = vec![];
    Arc::new(cfg)
}

fn client_cfg(roots: RootCertStore) -> Arc<ClientConfig> {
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

// ―― 原始帧读写 ――

/// 一条完整消息；压缩位只看起始帧，payload 已解掩码（压缩的不解压）
struct Frame {
    rsv1: bool,
    opcode: u8,
    payload: Vec<u8>,
}

async fn bytes<R: AsyncRead + Unpin>(io: &mut R, n: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    io.read_exact(&mut buf).await?;
    Ok(buf)
}

async fn read_frame<R: AsyncRead + Unpin>(io: &mut R) -> std::io::Result<(bool, Frame)> {
    let h = bytes(io, 2).await?;
    let masked = h[1] & 0x80 != 0;
    let len = match h[1] & 0x7f {
        126 => u16::from_be_bytes([bytes(io, 1).await?[0], bytes(io, 1).await?[0]]) as usize,
        n => n as usize,
    };
    let mask: Vec<u8> = if masked {
        bytes(io, 4).await?
    } else {
        vec![0; 4]
    };
    let mut payload = bytes(io, len).await?;
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    Ok((
        h[0] & 0x80 != 0,
        Frame {
            rsv1: h[0] & 0x40 != 0,
            opcode: h[0] & 0x0f,
            payload,
        },
    ))
}

/// 读一条完整消息：分片的按顺序拼起来
async fn read_message<R: AsyncRead + Unpin>(io: &mut R) -> std::io::Result<Frame> {
    let mut msg = Frame {
        rsv1: false,
        opcode: 0,
        payload: Vec::new(),
    };
    loop {
        let (fin, f) = read_frame(io).await?;
        if msg.opcode == 0 {
            msg.opcode = f.opcode;
            msg.rsv1 = f.rsv1;
        }
        msg.payload.extend(f.payload);
        if fin {
            return Ok(msg);
        }
    }
}

/// 写一帧：`rsv1` 置位 = 压缩帧；`fin` 为假 = 分片消息的起始帧；客户端方向的帧带掩码
fn part(fin: bool, rsv1: bool, opcode: u8, payload: &[u8], mask: bool) -> Vec<u8> {
    let mut out = vec![(u8::from(fin) << 7) | (u8::from(rsv1) << 6) | opcode];
    let flag = if mask { 0x80 } else { 0 };
    if payload.len() < 126 {
        out.push(flag | payload.len() as u8);
    } else {
        out.push(flag | 126);
        out.extend((payload.len() as u16).to_be_bytes());
    }
    if mask {
        out.extend([1, 2, 3, 4]);
        out.extend(
            payload
                .iter()
                .enumerate()
                .map(|(i, b)| b ^ [1, 2, 3, 4][i % 4]),
        );
    } else {
        out.extend(payload);
    }
    out
}

fn encode(rsv1: bool, opcode: u8, payload: &[u8], mask: bool) -> Vec<u8> {
    part(true, rsv1, opcode, payload, mask)
}

async fn read_head<R: AsyncRead + Unpin>(io: &mut R) -> std::io::Result<String> {
    let mut buf = Vec::new();
    while !buf.ends_with(b"\r\n\r\n") {
        buf.extend(bytes(io, 1).await?);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

// ―― permessage-deflate ――

const DEFLATE_TAIL: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

/// 一条压缩消息：裸 deflate + 同步刷新标记，去掉结尾 4 字节（RFC 7692 §7.2.1）
fn deflate_message(plain: &[u8]) -> Vec<u8> {
    let mut c = flate2::Compress::new(Default::default(), false);
    let mut out = Vec::new();
    let mut scratch = vec![0u8; 1024];
    let mut pos = 0;
    while pos < plain.len() || !out.ends_with(&DEFLATE_TAIL) {
        let (in0, out0) = (c.total_in(), c.total_out());
        c.compress(&plain[pos..], &mut scratch, flate2::FlushCompress::Sync)
            .unwrap();
        out.extend(&scratch[..(c.total_out() - out0) as usize]);
        pos += (c.total_in() - in0) as usize;
    }
    out.truncate(out.len() - 4);
    out
}

/// 解一条压缩消息：补回同步刷新标记，再补一个空的结束块——否则整体解压器会报
/// "incomplete deflate stream"（这种消息按协议就是不带结束块的流）
fn inflate_message(packed: &[u8]) -> Option<Vec<u8>> {
    let mut src = packed.to_vec();
    src.extend(DEFLATE_TAIL);
    src.extend([0x03, 0x00]);
    let mut plain = Vec::new();
    flate2::read::DeflateDecoder::new(&src[..])
        .read_to_end(&mut plain)
        .ok()?;
    Some(plain)
}

// ―― 上游与管道 ――

/// 上游收到数据帧后怎么回
#[derive(Clone, Copy)]
enum Reply {
    /// 原样回一个同样的帧（标了压缩就照样标）
    Echo,
    /// 回一个**真正压缩**的文本帧——协商成功后真实服务器的行为
    Compressed,
}

/// 上游：接受升级并**接受压缩**，把之后收到的每条消息记下来（记明文），
/// 按 `reply` 回；close 回 close 然后关 TCP——真实服务器的行为。
async fn spawn_deflate_upstream(
    p: &Pki,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
    reply: Reply,
) -> u16 {
    let acceptor = tokio_rustls::TlsAcceptor::from(server_cfg(p));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(sock).await.unwrap();
        let req = read_head(&mut tls).await.unwrap();
        assert!(
            req.to_ascii_lowercase().contains("permessage-deflate"),
            "升级请求应带压缩扩展"
        );
        tls.write_all(
            b"HTTP/1.1 101 Switching Protocols\r\n\
              Upgrade: websocket\r\n\
              Connection: Upgrade\r\n\
              Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\
              Sec-WebSocket-Extensions: permessage-deflate\r\n\r\n",
        )
        .await
        .unwrap();
        while let Ok(f) = read_message(&mut tls).await {
            if f.opcode == 0x8 {
                seen.lock().unwrap().push("CLOSE".to_string());
                let _ = tls.write_all(&encode(false, 0x8, &f.payload, false)).await;
                let _ = tls.shutdown().await;
                break;
            }
            let text = |b: Vec<u8>| String::from_utf8_lossy(&b).into_owned();
            let plain = match reply {
                // 用例 A 的帧标了压缩位但没压缩：按原文记
                Reply::Echo => text(f.payload.clone()),
                Reply::Compressed => String::from_utf8(
                    inflate_message(&f.payload).expect("客户端的压缩消息应能解开"),
                )
                .unwrap(),
            };
            seen.lock()
                .unwrap()
                .push(format!("DATA rsv1={} {plain}", f.rsv1));
            let out = match reply {
                Reply::Echo => encode(f.rsv1, f.opcode, &f.payload, false),
                Reply::Compressed => {
                    encode(true, 0x1, &deflate_message(b"response.completed"), false)
                }
            };
            if tls.write_all(&out).await.is_err() {
                break;
            }
        }
    });
    port
}

/// 与产品 TLS 分支同构的管道：peek → 上游先行 → 延迟 ServerHello → serve。
/// `served` 在 `serve_observed` 返回后置位（用例 B 断言它不提前返回）。
async fn spawn_pipeline(
    p: &Pki,
    upstream_port: u16,
    jsonl: Option<&Path>,
    served: Arc<AtomicBool>,
) -> (u16, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (rx, obs) = llm_inspector_transport::observe::ObsSink::new(64);
    llm_inspector_transport::observe::spawn_observer(rx, jsonl).unwrap();
    let mut up_roots = RootCertStore::empty();
    up_roots.add(p.ca.clone()).unwrap();
    let material = CaMaterial::generate().unwrap();
    let ca_pem = material.cert_pem.clone();
    let authority = Arc::new(DynamicCertAuthority::new(material, CLIENT_ALPN));
    tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let Ok(hello) = llm_inspector_tls_mitm::peek_hello(sock).await else {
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
            llm_inspector_tls_mitm::complete_tls(&authority, hello, Some("localhost"), &offer)
                .await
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
        served.store(true, Ordering::SeqCst);
    });
    (port, ca_pem)
}

type Ws = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

/// 客户端：请求压缩扩展，拿到 101
async fn open_deflate_ws(port: u16, ca_pem: &str) -> Ws {
    let mut roots = RootCertStore::empty();
    roots
        .add(
            CertificateDer::pem_slice_iter(ca_pem.as_bytes())
                .next()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
    let connector = tokio_rustls::TlsConnector::from(client_cfg(roots));
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let mut tls = connector.connect(name, tcp).await.unwrap();
    tls.write_all(
        b"GET /chat HTTP/1.1\r\n\
          Host: localhost\r\n\
          Upgrade: websocket\r\n\
          Connection: Upgrade\r\n\
          Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
          Sec-WebSocket-Version: 13\r\n\
          Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\n\r\n",
    )
    .await
    .unwrap();
    let head = read_head(&mut tls).await.unwrap();
    assert!(head.starts_with("HTTP/1.1 101"), "应升级成功：{head}");
    assert!(
        head.to_ascii_lowercase().contains("permessage-deflate"),
        "扩展头应原样到达客户端"
    );
    tls
}

/// 等到 JSONL 里出现含 `needle` 的行（观测是异步写的），返回全部行
async fn wait_jsonl(path: &Path, needle: &str) -> Vec<String> {
    for _ in 0..200 {
        let lines: Vec<String> = std::fs::read_to_string(path)
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default();
        if lines.iter().any(|l| l.contains(needle)) {
            return lines;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "JSONL 里没有出现 {needle}：\n{}",
        std::fs::read_to_string(path).unwrap_or_default()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_passes_permessage_deflate_frames() {
    let p = pki();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let upstream_port = spawn_deflate_upstream(&p, Arc::clone(&seen), Reply::Echo).await;
    let (port, ca_pem) = spawn_pipeline(&p, upstream_port, None, Arc::default()).await;
    let mut tls = open_deflate_ws(port, &ca_pem).await;

    // 客户端发一个 RSV1=1 的文本帧，等回应
    tls.write_all(&encode(true, 0x1, b"response.create", true))
        .await
        .unwrap();
    let got = tokio::time::timeout(Duration::from_secs(3), read_message(&mut tls))
        .await
        .expect("桥没有回任何帧")
        .expect("客户端腿读帧出错");

    assert_eq!(
        (got.opcode, got.rsv1, got.payload.as_slice()),
        (1, true, b"response.create".as_slice()),
        "客户端应收到上游的原样回帧，而不是 close"
    );
    assert_eq!(
        seen.lock().unwrap().clone(),
        ["DATA rsv1=true response.create".to_string()],
        "上游应原样收到这一帧"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bridge_records_deflated_frames_as_plaintext_and_ends_with_connection() {
    let p = pki();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let upstream_port = spawn_deflate_upstream(&p, Arc::clone(&seen), Reply::Compressed).await;
    let dir = tempfile::tempdir().unwrap();
    let jsonl = dir.path().join("trace.jsonl");
    let served = Arc::new(AtomicBool::new(false));
    let (port, ca_pem) = spawn_pipeline(&p, upstream_port, Some(&jsonl), Arc::clone(&served)).await;
    let mut tls = open_deflate_ws(port, &ca_pem).await;

    // 客户端发一条真正压缩的消息，分两片：起始帧带压缩位，续帧不带
    let plain = r#"{"type":"response.create","input":"把这几行改成主动语态"}"#;
    let packed = deflate_message(plain.as_bytes());
    let (a, b) = packed.split_at(packed.len() / 2);
    let mut frames = part(false, true, 0x1, a, true);
    frames.extend(part(true, false, 0x0, b, true));
    tls.write_all(&frames).await.unwrap();

    let got = tokio::time::timeout(Duration::from_secs(3), read_message(&mut tls))
        .await
        .expect("桥没有回任何帧")
        .expect("客户端腿读帧出错");
    assert_eq!(got.opcode, 1);
    assert!(got.rsv1, "上游回的是压缩帧，桥应原样交给客户端");
    assert_eq!(
        inflate_message(&got.payload).as_deref(),
        Some(b"response.completed".as_slice())
    );
    assert_eq!(
        seen.lock().unwrap().clone(),
        [format!("DATA rsv1=true {plain}")],
        "上游应原样收到压缩字节"
    );

    // 透明性：连接还在用，serve_observed 不能已经返回
    assert!(
        !served.load(Ordering::SeqCst),
        "连接还开着，serve_observed 不该返回"
    );

    // 关闭握手：客户端发 close，上游回同样的 close 然后关 TCP
    tls.write_all(&encode(false, 0x8, &[0x03, 0xe8], true))
        .await
        .unwrap();
    let close = tokio::time::timeout(Duration::from_secs(3), read_message(&mut tls))
        .await
        .expect("没收到上游的 close")
        .expect("客户端腿读帧出错");
    assert_eq!(
        (close.opcode, close.payload.as_slice()),
        (0x8, &[0x03, 0xe8][..]),
        "桥不得改写 close 帧"
    );
    // 上游关了 TCP：结束如实传到客户端（FIN，或 TLS 层的提前结束）
    let mut one = [0u8; 1];
    let ended = match tls.read(&mut one).await {
        Ok(0) => true,
        Err(e) => e.kind() == std::io::ErrorKind::UnexpectedEof,
        Ok(_) => false,
    };
    assert!(ended, "客户端应看到连接结束");

    // 记录：两个方向的压缩帧都是明文
    let lines = wait_jsonl(&jsonl, "response.completed").await;
    let has = |dir: &str, needle: &str| {
        lines
            .iter()
            .any(|l| l.contains(needle) && l.contains(&format!(r#""dir":"{dir}""#)))
    };
    assert!(
        has("c2s", "response.create"),
        "客户端→上游的压缩帧应记成明文：{lines:#?}"
    );
    assert!(
        has("c2s", "改成主动语态"),
        "分片的续帧内容不能丢：{lines:#?}"
    );
    assert!(
        has("s2c", "response.completed"),
        "上游→客户端的压缩帧应记成明文：{lines:#?}"
    );

    // 关闭帧照记（只记 opcode，载荷为空）
    let lines = wait_jsonl(&jsonl, r#""opcode":8"#).await;
    assert!(
        lines.iter().filter(|l| l.contains(r#""opcode":8"#)).count() >= 2,
        "两个方向的 close 都应记到：{lines:#?}"
    );

    // 透明性：服务端关了、客户端还没关——只传结束信号，不替它关，也不报流结束
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !served.load(Ordering::SeqCst),
        "客户端还开着，serve_observed 不该返回"
    );

    // 客户端也关了：连接真正结束，serve_observed 这才返回
    drop(tls);
    for _ in 0..200 {
        if served.load(Ordering::SeqCst) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("连接两端都关了，serve_observed 仍未返回");
}
