//! ClientHello 原始字节留存与轻量解析（83 号任务三：非 HTTP ALPN 盲隧道）。
//!
//! rustls 的 `LazyConfigAcceptor` 会消费 ClientHello 但不外露原始字节；
//! 盲隧道要把它**原样回放**给上游（TLS 会话端到端属于应用与真实服务器），
//! 所以必须在喂给 rustls 之前自己读全 TLS record，留存字节。
//!
//! 轻量解析只服务一个判定：**客户端 ALPN offers 是否全是我们不可服务的**
//! （如 webrtc）——是则走盲隧道，否则把字节经 [`PrefixIo`] 原样喂回
//! `LazyConfigAcceptor`（MITM 路径保持 rustls 解析权威性）。
//! 解析失败一律回落 MITM 路径（让 rustls 产出如实的握手错误）。

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

/// 读全第一条 handshake 消息（ClientHello）覆盖的所有 TLS record。
///
/// 返回原始字节（含 record 头）——盲隧道回放用。分诊已保证首字节 0x16 0x03，
/// 此处防御性校验 record type。上限 8 条 record / 256KB（防御畸形输入）。
pub async fn read_client_hello_records<S: AsyncRead + Unpin>(s: &mut S) -> io::Result<Vec<u8>> {
    let mut raw: Vec<u8> = Vec::with_capacity(1024);
    let mut content = 0usize; // 已读 handshake 载荷字节数（跨 record 累计）
    let mut head = [0u8; 4]; // handshake 消息头（跨 record 拼接——防御分片）
    let mut head_len = 0usize;
    let mut need: Option<usize> = None; // 第一条 handshake 消息总长（4 + body）
    for _ in 0..8 {
        let mut hdr = [0u8; 5];
        s.read_exact(&mut hdr).await?;
        if hdr[0] != 0x16 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "非 TLS 握手记录",
            ));
        }
        let len = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
        if raw.len() + 5 + len > 256 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ClientHello 过大",
            ));
        }
        raw.extend_from_slice(&hdr);
        let start = raw.len();
        raw.resize(start + len, 0);
        s.read_exact(&mut raw[start..]).await?;
        content += len;
        if head_len < 4 {
            let from = raw.len() - len;
            let n = (4 - head_len).min(len);
            head[head_len..head_len + n].copy_from_slice(&raw[from..from + n]);
            head_len += n;
        }
        if need.is_none() && head_len == 4 {
            let l = ((head[1] as usize) << 16) | ((head[2] as usize) << 8) | head[3] as usize;
            need = Some(4 + l);
        }
        if let Some(n) = need {
            if content >= n {
                return Ok(raw);
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "ClientHello record 超限未完结",
    ))
}

/// 轻量解析 ClientHello 的摘要（83 号 ALPN 分流 + 123 号栈指纹隔离）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientHelloSummary {
    pub sni: Option<String>,
    pub alpn_offers: Vec<String>,
    /// 结构指纹（FNV-1a 64-bit）：涵盖 client_version、非 GREASE 密码套件、
    /// 非 GREASE 且排除动态恢复扩展（padding / session_ticket / pre_shared_key）的扩展类型序列、
    /// 以及 ALPN 协议序列。不含 Random / SessionID / SNI，保证同 TLS 客户端栈跨连接恒定。
    pub ch_fp: u64,
}

#[inline]
fn is_grease_u16(v: u16) -> bool {
    (v & 0x0f0f) == 0x0a0a && (v >> 8) == (v & 0xff)
}

#[inline]
fn fnv1a_u8(mut h: u64, b: u8) -> u64 {
    h ^= b as u64;
    h.wrapping_mul(0x100000001b3)
}

#[inline]
fn fnv1a_u16(h: u64, v: u16) -> u64 {
    let [hi, lo] = v.to_be_bytes();
    fnv1a_u8(fnv1a_u8(h, hi), lo)
}

#[inline]
fn fnv1a_bytes(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h = fnv1a_u8(h, b);
    }
    h
}

/// 轻量解析 ClientHello：`(SNI, ALPN offers)`。任何畸形 → `None`（回落 MITM）。
pub fn parse_client_hello(raw: &[u8]) -> Option<(Option<String>, Vec<String>)> {
    let summary = inspect_client_hello(raw)?;
    Some((summary.sni, summary.alpn_offers))
}

/// 轻量解析 ClientHello 完整摘要（含 `ch_fp` 栈指纹）。任何畸形 → `None`（回落 MITM）。
pub fn inspect_client_hello(raw: &[u8]) -> Option<ClientHelloSummary> {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    // 拼接所有 record 载荷为 handshake 字节流
    let mut hs: Vec<u8> = Vec::with_capacity(raw.len());
    let mut off = 0usize;
    while off + 5 <= raw.len() {
        let len = u16::from_be_bytes([raw[off + 3], raw[off + 4]]) as usize;
        let end = off + 5 + len;
        if end > raw.len() {
            return None;
        }
        hs.extend_from_slice(&raw[off + 5..end]);
        off = end;
    }
    // handshake 消息头
    if hs.len() < 4 || hs[0] != 0x01 {
        return None; // 非 ClientHello
    }
    let body_len = ((hs[1] as usize) << 16) | ((hs[2] as usize) << 8) | hs[3] as usize;
    let body = hs.get(4..4usize.checked_add(body_len)?)?;
    let mut p = 0usize;
    fn take<'a>(p: &mut usize, n: usize, body: &'a [u8]) -> Option<&'a [u8]> {
        let slice = body.get(*p..*p + n)?;
        *p += n;
        Some(slice)
    }
    let version = u16::from_be_bytes(take(&mut p, 2, body)?.try_into().ok()?);
    let mut fp = fnv1a_u16(FNV_OFFSET, version);
    let _random = take(&mut p, 32, body)?;
    let sid_len = *take(&mut p, 1, body)?.first()? as usize;
    take(&mut p, sid_len, body)?; // session id
    let cs_len = u16::from_be_bytes(take(&mut p, 2, body)?.try_into().ok()?) as usize;
    if cs_len % 2 != 0 {
        return None;
    }
    let cs_bytes = take(&mut p, cs_len, body)?; // cipher suites
    fp = fnv1a_u8(fp, 0xff); // 段分隔符：cipher suites
    for chunk in cs_bytes.chunks_exact(2) {
        let cs = u16::from_be_bytes([chunk[0], chunk[1]]);
        if !is_grease_u16(cs) {
            fp = fnv1a_u16(fp, cs);
        }
    }
    let comp_len = *take(&mut p, 1, body)?.first()? as usize;
    take(&mut p, comp_len, body)?; // compression
    fp = fnv1a_u8(fp, 0xfe); // 段分隔符：extensions
    if p == body.len() {
        // RFC 5246：ClientHello 末尾无 extensions 字段也是合法形态
        return Some(ClientHelloSummary {
            sni: None,
            alpn_offers: Vec::new(),
            ch_fp: fp,
        });
    }
    let exts_len = u16::from_be_bytes(take(&mut p, 2, body)?.try_into().ok()?) as usize;
    let exts = take(&mut p, exts_len, body)?;

    let mut sni = None;
    let mut alpn = Vec::new();
    // JA4 原则：现代 TLS 栈（rustls 0.23+ / BoringSSL / Chromium / Electron）每次连接都会
    // 随机打乱 ClientHello 扩展顺序以防协议僵化！必须对扩展类型集合排序后再纳入指纹，
    // 否则同一客户端两次重连会算出不同 ch_fp。使用定长栈数组零堆分配排序。
    let mut ext_types = [0u16; 64];
    let mut ext_count = 0usize;
    let mut e = 0usize;
    while e + 4 <= exts.len() {
        let etype = u16::from_be_bytes(exts[e..e + 2].try_into().ok()?);
        let elen = u16::from_be_bytes(exts[e + 2..e + 4].try_into().ok()?) as usize;
        let data = exts.get(e + 4..e + 4 + elen)?;
        e += 4 + elen;
        // 排除 GREASE 及随连接重连动态增减的 padding(0x0015) / session_ticket(0x0023) /
        // pre_shared_key(0x0029) / server_name(0x0000，无 SNI 的 IP 直连与域名连接共享同栈指纹)
        if !is_grease_u16(etype)
            && !matches!(etype, 0x0000 | 0x0015 | 0x0023 | 0x0029)
            && ext_count < ext_types.len()
        {
            ext_types[ext_count] = etype;
            ext_count += 1;
        }
        match etype {
            0x0000 => {
                // ServerNameList：list_len(2B) + entry(type 1B + len 2B + name)
                // 只取首个 host_name 类型（type=0）条目
                if data.len() >= 5 {
                    let list_len = u16::from_be_bytes(data[0..2].try_into().ok()?) as usize;
                    if list_len + 2 <= data.len() && data[2] == 0x00 {
                        let nlen = u16::from_be_bytes(data[3..5].try_into().ok()?) as usize;
                        if data.len() >= 5 + nlen {
                            sni = Some(String::from_utf8_lossy(&data[5..5 + nlen]).into_owned());
                        }
                    }
                }
            }
            0x0010 => {
                // ProtocolNameList：list_len(2B) + (len 1B + proto)*
                let list_len = u16::from_be_bytes(data.get(0..2)?.try_into().ok()?) as usize;
                let list = data.get(2..2usize.checked_add(list_len)?)?;
                let mut q = 0usize;
                while q < list.len() {
                    let plen = *list.get(q)? as usize;
                    let proto = list.get(q + 1..q + 1 + plen)?;
                    alpn.push(String::from_utf8_lossy(proto).into_owned());
                    q += 1 + plen;
                }
                if q != list.len() {
                    return None; // 长度不齐 = 畸形，回落 MITM 路径
                }
            }
            _ => {}
        }
    }
    if e != exts.len() {
        return None;
    }
    let slice = &mut ext_types[..ext_count];
    slice.sort_unstable();
    for &et in slice.iter() {
        fp = fnv1a_u16(fp, et);
    }
    fp = fnv1a_u8(fp, 0xfd); // 段分隔符：alpn protocols
    for proto in &alpn {
        fp = fnv1a_u8(fnv1a_bytes(fp, proto.as_bytes()), 0);
    }
    Some(ClientHelloSummary {
        sni,
        alpn_offers: alpn,
        ch_fp: fp,
    })
}

/// 前缀回喂流：先把 `prefix` 读尽，再透传 `rest`；写直达 `rest`。
///
/// 用途：`read_client_hello_records` 已从流里读走了 ClientHello，MITM 路径
/// 需要把它原样还给 `LazyConfigAcceptor`。
pub struct PrefixIo<S> {
    prefix: io::Cursor<Vec<u8>>,
    rest: S,
}

impl<S> PrefixIo<S> {
    pub fn new(prefix: Vec<u8>, rest: S) -> Self {
        PrefixIo {
            prefix: io::Cursor::new(prefix),
            rest,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixIo<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        // 前缀未读尽：先读前缀（一次 poll 拷贝，不合并两次读——简单优先）
        let total = self.prefix.get_ref().len() as u64;
        let pos = self.prefix.position();
        if pos < total {
            let remaining = &self.prefix.get_ref()[pos as usize..];
            let n = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..n]);
            self.prefix.set_position(pos + n as u64);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.rest).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixIo<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.rest).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.rest).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.rest).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一条最小可解析的 ClientHello record（无扩展）
    fn minimal_hello(exts: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"\x03\x03"); // legacy_version
        body.extend_from_slice(&[0u8; 32]); // random
        body.push(0); // session_id_len
        body.extend_from_slice(&[0, 2]); // cipher_suites_len=2（一个套件占 2 字节）
        body.extend_from_slice(&[0x13, 0x01]); // TLS_AES_128_GCM_SHA256
        body.push(1); // compression_len
        body.push(0); // null
        body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        body.extend_from_slice(exts);
        let mut hs = vec![0x01]; // ClientHello
        hs.extend_from_slice(&[
            (body.len() >> 16) as u8,
            (body.len() >> 8) as u8,
            body.len() as u8,
        ]);
        hs.extend_from_slice(&body);
        let mut rec = vec![0x16, 0x03, 0x01];
        rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        rec.extend_from_slice(&hs);
        rec
    }

    fn sni_ext(name: &str) -> Vec<u8> {
        let mut entry = vec![0x00];
        entry.extend_from_slice(&(name.len() as u16).to_be_bytes());
        entry.extend_from_slice(name.as_bytes());
        let mut list = Vec::new();
        list.extend_from_slice(&(entry.len() as u16).to_be_bytes());
        list.extend_from_slice(&entry);
        let mut ext = vec![0x00, 0x00];
        ext.extend_from_slice(&(list.len() as u16).to_be_bytes());
        ext.extend_from_slice(&list);
        ext
    }

    fn alpn_ext(protos: &[&str]) -> Vec<u8> {
        // RFC 7301 wire 格式：ext_data = list_len(2B) + (len 1B + proto)*
        let mut entries = Vec::new();
        for p in protos {
            entries.push(p.len() as u8);
            entries.extend_from_slice(p.as_bytes());
        }
        let mut payload = Vec::new();
        payload.extend_from_slice(&(entries.len() as u16).to_be_bytes());
        payload.extend_from_slice(&entries);
        let mut ext = vec![0x00, 0x10];
        ext.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        ext.extend_from_slice(&payload);
        ext
    }

    /// 2026-12-10 生产回归：真 wire 形态的 [h2, http/1.1] 必须解析成两个
    /// 干净协议名（初版把列表长度字节混进名字 → 误判非 HTTP → 盲隧道）。
    #[test]
    fn alpn_wire_list_length_is_skipped() {
        let mut exts = sni_ext("daily-cloudcode-pa.googleapis.com");
        exts.extend(alpn_ext(&["h2", "http/1.1"]));
        let raw = minimal_hello(&exts);
        let (sni, alpn) = parse_client_hello(&raw).expect("可解析");
        assert_eq!(sni.as_deref(), Some("daily-cloudcode-pa.googleapis.com"));
        assert_eq!(alpn, vec!["h2", "http/1.1"]);
    }

    /// 畸形 ALPN（条目长度不齐）→ 整体 None（回落 MITM，由 rustls 定夺）。
    #[test]
    fn malformed_alpn_falls_back_to_mitm() {
        // ext_data = list_len 声称 3，实际条目只有 2 字节
        let bad = [0x00, 0x03, 0x02, b'h'];
        let mut ext = vec![0x00, 0x10];
        ext.extend_from_slice(&(bad.len() as u16).to_be_bytes());
        ext.extend_from_slice(&bad);
        let raw = minimal_hello(&ext);
        assert!(parse_client_hello(&raw).is_none());
    }

    #[test]
    fn parse_sni_and_alpn() {
        let mut exts = sni_ext("open.bigmodel.cn");
        exts.extend(alpn_ext(&["h2", "http/1.1"]));
        let raw = minimal_hello(&exts);
        let (sni, alpn) = parse_client_hello(&raw).expect("可解析");
        assert_eq!(sni.as_deref(), Some("open.bigmodel.cn"));
        assert_eq!(alpn, vec!["h2", "http/1.1"]);
    }

    #[test]
    fn parse_no_extensions() {
        let raw = minimal_hello(&[]);
        let (sni, alpn) = parse_client_hello(&raw).expect("可解析");
        assert!(sni.is_none());
        assert!(alpn.is_empty());
    }

    #[test]
    fn malformed_falls_to_none() {
        assert!(parse_client_hello(b"\x16\x03\x01\x00\x01\x00").is_none());
        // record 声明长度超出实际
        let raw = minimal_hello(&[]);
        let mut broken = raw.clone();
        broken[3] = 0xff;
        assert!(parse_client_hello(&broken).is_none());
    }

    #[tokio::test]
    async fn read_records_roundtrip_multi_record() {
        // 把一个较长的 hello 切成两条 record，验证跨 record 读取
        let mut exts = sni_ext(&"a-very-long-host-name-for-split.example.org");
        exts.extend(alpn_ext(&["webrtc"]));
        let raw = minimal_hello(&exts);
        let payload = &raw[5..];
        let mid = payload.len() / 2;
        let mut r1 = raw[..5].to_vec();
        r1.extend_from_slice(&payload[..mid]);
        r1[3..5].copy_from_slice(&(mid as u16).to_be_bytes());
        let mut r2 = vec![0x16, 0x03, 0x01];
        r2.extend_from_slice(&((payload.len() - mid) as u16).to_be_bytes());
        r2.extend_from_slice(&payload[mid..]);
        let mut stream = std::io::Cursor::new(r1.clone());
        stream.get_mut().extend_from_slice(&r2);
        // Cursor 是 AsyncRead（tokio 为 &mut Cursor 实现）——直接读
        let mut io = stream;
        let read = read_client_hello_records(&mut io).await.unwrap();
        let (sni, alpn) = parse_client_hello(&read).unwrap();
        assert_eq!(
            sni.as_deref(),
            Some("a-very-long-host-name-for-split.example.org")
        );
        assert_eq!(alpn, vec!["webrtc"]);
    }

    #[tokio::test]
    async fn prefix_io_feeds_back_then_rest() {
        let (mut peer, rest) = tokio::io::duplex(64);
        // prefix 读尽后透传 rest；对端写入可经 PrefixIo 读到
        let mut io = PrefixIo::new(b"HELLO".to_vec(), rest);
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = [0u8; 5];
        io.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"HELLO");
        peer.write_all(b"WORLD").await.unwrap();
        let mut buf2 = [0u8; 5];
        io.read_exact(&mut buf2).await.unwrap();
        assert_eq!(&buf2, b"WORLD");
    }

    fn custom_hello(
        random: [u8; 32],
        session_id: &[u8],
        ciphers: &[u16],
        exts: &[u8],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"\x03\x03");
        body.extend_from_slice(&random);
        body.push(session_id.len() as u8);
        body.extend_from_slice(session_id);
        body.extend_from_slice(&((ciphers.len() * 2) as u16).to_be_bytes());
        for &c in ciphers {
            body.extend_from_slice(&c.to_be_bytes());
        }
        body.push(1);
        body.push(0);
        body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        body.extend_from_slice(exts);
        let mut hs = vec![0x01];
        hs.extend_from_slice(&[
            (body.len() >> 16) as u8,
            (body.len() >> 8) as u8,
            body.len() as u8,
        ]);
        hs.extend_from_slice(&body);
        let mut rec = vec![0x16, 0x03, 0x01];
        rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        rec.extend_from_slice(&hs);
        rec
    }

    #[test]
    fn ch_fp_stable_across_random_session_sni_grease_and_ticket() {
        let mut exts1 = sni_ext("www.workbuddy.ai");
        exts1.extend(alpn_ext(&["h2", "http/1.1"]));
        // 支持的组扩展 0x000a
        exts1.extend_from_slice(&[0x00, 0x0a, 0x00, 0x02, 0x00, 0x1d]);

        let mut exts2 = Vec::new();
        // 插入 GREASE 扩展 0x2a2a + padding 0x0015 + session_ticket 0x0023 + pre_shared_key 0x0029 + 不同 SNI
        exts2.extend_from_slice(&[0x2a, 0x2a, 0x00, 0x00]);
        exts2.extend(sni_ext("sg.tgalileo.com"));
        exts2.extend(alpn_ext(&["h2", "http/1.1"]));
        exts2.extend_from_slice(&[0x00, 0x23, 0x00, 0x04, 1, 2, 3, 4]);
        exts2.extend_from_slice(&[0x00, 0x0a, 0x00, 0x02, 0x00, 0x1d]);
        exts2.extend_from_slice(&[0x00, 0x15, 0x00, 0x02, 0, 0]);
        exts2.extend_from_slice(&[0x00, 0x29, 0x00, 0x02, 9, 9]);

        let h1 = custom_hello([0x11; 32], &[1, 2, 3, 4], &[0x1301, 0x1302], &exts1);
        let h2 = custom_hello(
            [0x99; 32],
            &[8; 32],
            &[0x1a1a, 0x1301, 0xfeed & 0x0a0a, 0x1302], // wait: let's use real GREASE 0x3a3a
            &exts2,
        );
        // 用真实 GREASE 值 0x1a1a 与 0x3a3a
        let h2_clean = custom_hello([0x99; 32], &[8; 32], &[0x1a1a, 0x1301, 0x3a3a, 0x1302], &exts2);
        let _ = h2;

        let s1 = inspect_client_hello(&h1).unwrap();
        let s2 = inspect_client_hello(&h2_clean).unwrap();
        assert_eq!(s1.ch_fp, s2.ch_fp, "同栈跨重连/不同 SNI/GREASE 指纹应恒定");

        // 不同 ALPN（仅 http/1.1）或不同密码套件 → 指纹必须区分开
        let mut exts_h1_only = sni_ext("www.workbuddy.ai");
        exts_h1_only.extend(alpn_ext(&["http/1.1"]));
        exts_h1_only.extend_from_slice(&[0x00, 0x0a, 0x00, 0x02, 0x00, 0x1d]);
        let h_alpn_diff = custom_hello([0x11; 32], &[], &[0x1301, 0x1302], &exts_h1_only);
        let h_cipher_diff = custom_hello([0x11; 32], &[], &[0x1301, 0x1303], &exts1);

        assert_ne!(s1.ch_fp, inspect_client_hello(&h_alpn_diff).unwrap().ch_fp);
        assert_ne!(s1.ch_fp, inspect_client_hello(&h_cipher_diff).unwrap().ch_fp);

        // 扩展顺序打乱（模拟 Chromium / BoringSSL / rustls 0.23 每次重连随机洗牌扩展顺序）→ 指纹必须恒定
        let mut exts_shuffled = Vec::new();
        exts_shuffled.extend_from_slice(&[0x00, 0x0a, 0x00, 0x02, 0x00, 0x1d]);
        exts_shuffled.extend(alpn_ext(&["h2", "http/1.1"]));
        exts_shuffled.extend(sni_ext("www.workbuddy.ai"));
        let h_shuffled = custom_hello([0x55; 32], &[], &[0x1301, 0x1302], &exts_shuffled);
        assert_eq!(
            s1.ch_fp,
            inspect_client_hello(&h_shuffled).unwrap().ch_fp,
            "扩展洗牌后 ch_fp 必须恒定（JA4 语义）"
        );
    }
}
