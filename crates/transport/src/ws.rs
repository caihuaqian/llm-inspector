//! WebSocket 透传桥（12 号落地，83 号任务一重构为 1:1，109 号改为字节透传）。
//!
//! **83 号前的形态**（已废弃）：tungstenite 另建 wss 连接——第 2 条连接
//! 破 1:1，新建请求剥掉 Authorization/Cookie/OpenAI-Beta 等全部头、硬编码
//! wss://、绕开原代理腿、失败合成 502。
//!
//! **现在的形态**：HTTP/1.1 Upgrade 直接跑在本流已建好的 1:1 上游连接上：
//! - 原请求**全量头**经 `UpstreamHandle::send` 原样转发（`connection`/
//!   `upgrade` 是 Upgrade 语义的必需件，[`reinstate_upgrade_headers`] 回插）
//! - 上游 101 → 响应**原样透传**（accept、扩展、子协议都由真实服务器决定）；
//!   双侧 `hyper::upgrade::on` hijack 成裸 IO
//! - 之后**只搬字节**：每个方向读到多少就原样写给多少，读到结束把 FIN 也传过去。
//!   业务帧不经任何解码再编码，两端协商了什么扩展都过得去
//! - 旁路挂一个只读的帧切分器，把完整的消息记成 `WsFrame` 事件。
//!   切分器解不了就放弃记录，绝不影响转发
//! - 上游非 101（401/403…）→ 按普通响应走常规路径，绝不合成 502
//!
//! 109 号：旧实现在这里用 tungstenite 解码再转发。tungstenite 无条件拒绝 RSV 位
//! 非零的帧，而 codex 和浏览器都会协商 permessage-deflate（压缩帧的 RSV1 是 1），
//! 于是第一条数据帧到桥就被关。现在协商了扩展时，切分器按方向解压，只为记录：
//! `WsFrame` 的载荷一律是明文。
//!
//! **透明性**（用户裁定，2026-12-18）：原始流量返回啥，咱返回啥。
//! - 桥不合成任何帧。一侧读到结束（或读出错）只把"这一侧结束了"传给对面，
//!   另一方向照常跑到自己结束；没有超时
//! - 原来出错时 tungstenite 会替我们发一个合成的 Close 帧，现在没有了

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::upgrade::OnUpgrade;
use llm_inspector_trace_model::{Direction, FlowId, HttpObsEvent};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::forward::{BoxedBody, ResponseResult};
use crate::observe::{DECODED_LIMIT, Encoding, ObsSink, SinkEvent, StreamDecoder};

/// 判定是否为 WebSocket 升级请求（头语义检测，避免额外依赖）。
pub fn is_ws_upgrade(req: &hyper::Request<Incoming>) -> bool {
    let conn_upgrade = req
        .headers()
        .get(http::header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"));
    let ws = req
        .headers()
        .get(http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("websocket"));
    conn_upgrade && ws
}

/// 83 号：回插 Upgrade 必需件。`connection`/`upgrade` 是连接特定头，
/// 普通路径的 `strip_hop_by_hop` 剥掉了它们（RFC 9110 逐跳）——但 Upgrade
/// 语义里它们就是请求的一部分（**原值**回插：客户端怎么发的就怎么转）。
pub fn reinstate_upgrade_headers(
    headers: &mut http::HeaderMap,
    conn: Option<http::HeaderValue>,
    upgrade: Option<http::HeaderValue>,
) {
    headers.insert(
        http::header::CONNECTION,
        conn.unwrap_or_else(|| http::HeaderValue::from_static("Upgrade")),
    );
    if let Some(u) = upgrade {
        headers.insert(http::header::UPGRADE, u);
    }
}

/// 上游 101 已到：取上游 hijack 句柄，原样回传 101，spawn 双向字节桥。
///
/// 响应头**逐字节原样**（`sec-websocket-accept`、协商出的扩展和子协议都来自
/// 真实服务器——LIS 不本地计算、不改写）。桥任务的句柄放进 `bridge`：
/// 调用方等它结束，这条流才算结束（透明性：连接没完，不报结束）。
pub fn finish_ws_upgrade_1to1(
    mut res: hyper::Response<Incoming>,
    on_client: Option<OnUpgrade>,
    flow: FlowId,
    obs: ObsSink,
    bridge: &std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
) -> ResponseResult {
    let on_upstream = hyper::upgrade::on(&mut res);
    let deflate = res
        .headers()
        .get("sec-websocket-extensions")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("permessage-deflate"));
    let on_client = match on_client {
        Some(h) => h,
        None => {
            // 客户端侧句柄缺失（非升级请求收到 101——畸形但如实透传）
            tracing::debug!("101 响应但客户端请求未带升级句柄");
            return Ok(passthrough_101(res));
        }
    };
    let (parts, _) = res.into_parts();
    let resp = hyper::Response::from_parts(parts, empty_body());
    // spawn：返回响应后 hyper 才完成协议切换
    let task = tokio::spawn(async move {
        let client_io = match on_client.await {
            Ok(u) => u,
            Err(e) => {
                tracing::debug!(error = %e, "客户端 WS 升级失败");
                return;
            }
        };
        let upstream_io = match on_upstream.await {
            Ok(u) => u,
            Err(e) => {
                tracing::debug!(error = %e, "上游 WS 升级失败");
                return;
            }
        };
        // `Upgraded` 实现的是 hyper-util 的读写 trait，包一层才是 tokio 的 IO
        let client_io = hyper_util::rt::TokioIo::new(client_io);
        let upstream_io = hyper_util::rt::TokioIo::new(upstream_io);
        let (client_read, mut client_write) = tokio::io::split(client_io);
        let (upstream_read, mut upstream_write) = tokio::io::split(upstream_io);
        // 两个方向各自独立：一边读到结束只把 FIN 传给对面，另一边照常
        tokio::join!(
            pump(
                client_read,
                &mut upstream_write,
                flow,
                Direction::ClientToServer,
                deflate,
                &obs,
            ),
            pump(
                upstream_read,
                &mut client_write,
                flow,
                Direction::ServerToClient,
                deflate,
                &obs,
            ),
        );
    });
    // 一条连接只会升级一次；真有第二次，前一个桥任务照常跑完（句柄被换掉而已）
    *bridge.lock().unwrap() = Some(task);
    Ok(resp)
}

/// 无客户端句柄时的 101 透传（body 丢弃——101 按协议无 body）。
fn passthrough_101(res: hyper::Response<Incoming>) -> hyper::Response<BoxedBody> {
    let (parts, _) = res.into_parts();
    hyper::Response::from_parts(parts, empty_body())
}

fn empty_body() -> BoxedBody {
    Empty::<bytes::Bytes>::new()
        .map_err(|_| unreachable!())
        .boxed()
}

/// 一个方向：读到多少原样写多少，记录交给旁路的帧切分器。
/// 写不下去（对面已经断了）就直接走，任务退出时两端 IO 一并释放。
async fn pump<R, W>(
    mut from: R,
    to: &mut W,
    flow: FlowId,
    dir: Direction,
    deflate: bool,
    obs: &ObsSink,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut tap = FrameTap::new(deflate);
    let mut seq: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        // 读到结束或读出错，都把本方向的结束传给对面
        let n = match from.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        tap.feed(&buf[..n], &mut |opcode, payload| {
            let _ = obs.emit_try(SinkEvent::Http(HttpObsEvent::WsFrame {
                flow,
                dir,
                opcode,
                seq,
                payload: Bytes::copy_from_slice(payload),
            }));
            seq += 1;
        });
        if to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
    let _ = to.shutdown().await;
}

/// 只读的帧切分器（RFC 6455）：喂一个方向上的字节，吐出完整的消息。
///
/// 它只管记录，字节由泵原样转发。遇到不合协议的帧就标记损坏、不再记录。
struct FrameTap {
    /// 收到但还没解析的字节
    buf: Vec<u8>,
    /// 组装中的数据消息：(opcode, 载荷, 是否压缩)
    message: Option<(u8, Vec<u8>, bool)>,
    /// 本方向的解压器（协商了 permessage-deflate 才有；上下文跨消息延续）
    inflater: Option<StreamDecoder>,
    broken: bool,
}

/// 一帧拆开的样子；`size` 是它在流里占的字节数
struct Frame {
    fin: bool,
    rsv1: bool,
    opcode: u8,
    /// 已解掩码
    payload: Vec<u8>,
    size: usize,
}

enum Next {
    Frame(Frame),
    /// 字节还不够，等下一批
    More,
    /// 不合协议
    Broken,
}

/// permessage-deflate 去掉了消息结尾的同步刷新标记（RFC 7692 §7.2.1），解的时候补回去
const DEFLATE_TAIL: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

impl FrameTap {
    fn new(deflate: bool) -> Self {
        FrameTap {
            buf: Vec::new(),
            message: None,
            inflater: StreamDecoder::new(Encoding::RawDeflate).filter(|_| deflate),
            broken: false,
        }
    }

    fn feed(&mut self, bytes: &[u8], emit: &mut dyn FnMut(u8, &[u8])) {
        if self.broken {
            return;
        }
        self.buf.extend_from_slice(bytes);
        let mut pos = 0;
        loop {
            let frame = match self.frame_at(pos) {
                Next::Frame(f) => f,
                Next::More => break,
                Next::Broken => {
                    tracing::warn!("WebSocket 帧不合协议：这个方向不再记录，字节照常转发");
                    self.broken = true;
                    break;
                }
            };
            pos += frame.size;
            self.take(frame, emit);
            if self.broken {
                break;
            }
        }
        if self.broken {
            self.buf = Vec::new();
        } else {
            self.buf.drain(..pos);
        }
    }

    /// 从 `pos` 起解析一帧
    fn frame_at(&self, pos: usize) -> Next {
        let (b0, b1) = match (self.buf.get(pos), self.buf.get(pos + 1)) {
            (Some(a), Some(b)) => (*a, *b),
            _ => return Next::More,
        };
        let opcode = b0 & 0x0f;
        // 数据 opcode 只有 1（文本）、2（二进制）、0（续帧）；RSV2、RSV3 没有注册的用途
        if !matches!(opcode, 0..=2 | 8..=10) || (b0 & 0x30) != 0 {
            return Next::Broken;
        }
        let masked = (b1 & 0x80) != 0;
        let mut p = pos + 2;
        let mut len = u64::from(b1 & 0x7f);
        if len == 126 {
            let Some(raw) = self.buf.get(p..p + 2) else {
                return Next::More;
            };
            len = u64::from(u16::from_be_bytes(raw.try_into().unwrap()));
            p += 2;
        } else if len == 127 {
            let Some(raw) = self.buf.get(p..p + 8) else {
                return Next::More;
            };
            len = u64::from_be_bytes(raw.try_into().unwrap());
            if len >> 63 != 0 {
                return Next::Broken;
            }
            p += 8;
        }
        // 控制帧必须不分片、不超过 125 字节；长度不许超过上限（不给畸形帧撑内存的机会）
        let control = opcode >= 0x8;
        if len > DECODED_LIMIT as u64 || (control && (len > 125 || (b0 & 0x80) == 0)) {
            return Next::Broken;
        }
        let len = len as usize;
        if masked {
            if self.buf.len() < p + 4 {
                return Next::More;
            }
            p += 4;
        }
        let Some(raw) = self.buf.get(p..p + len) else {
            return Next::More;
        };
        let payload = if masked {
            let key = &self.buf[p - 4..p];
            raw.iter()
                .enumerate()
                .map(|(i, b)| b ^ key[i % 4])
                .collect()
        } else {
            raw.to_vec()
        };
        Next::Frame(Frame {
            fin: (b0 & 0x80) != 0,
            rsv1: (b0 & 0x40) != 0,
            opcode,
            payload,
            size: p + len - pos,
        })
    }

    /// 一帧：控制帧只记 opcode；数据帧按分片组装成消息，压缩的解开后才记
    fn take(&mut self, f: Frame, emit: &mut dyn FnMut(u8, &[u8])) {
        let Frame {
            fin,
            rsv1,
            opcode,
            payload,
            size: _,
        } = f;
        if opcode >= 0x8 {
            emit(opcode, &[]);
            return;
        }
        let valid = if opcode != 0 {
            // 起始帧。上一条消息还没结束就来了新的，不合协议
            self.message.replace((opcode, Vec::new(), rsv1)).is_none()
        } else {
            self.message.is_some()
        };
        let Some((_, body, _)) = self.message.as_mut().filter(|_| valid) else {
            self.broken = true;
            return;
        };
        body.extend_from_slice(&payload);
        if !fin {
            return;
        }
        let (opcode, body, compressed) = self.message.take().unwrap();
        if !compressed {
            emit(opcode, &body);
            return;
        }
        let Some(plain) = self.inflate(&body) else {
            return;
        };
        emit(opcode, &plain);
    }

    /// 解压器按方向持有（上下文跨消息延续）。解不了：告警，这个方向不再记录。
    fn inflate(&mut self, payload: &[u8]) -> Option<Vec<u8>> {
        let Some(inflater) = self.inflater.as_mut() else {
            tracing::warn!(
                "WebSocket 帧带压缩位，但握手没协商 permessage-deflate：这个方向不再记录"
            );
            self.broken = true;
            return None;
        };
        let mut packed = payload.to_vec();
        packed.extend_from_slice(&DEFLATE_TAIL);
        match inflater.push(&packed) {
            Ok(plain) => Some(plain),
            Err(e) => {
                tracing::warn!(error = ?e, "permessage-deflate 解压失败：这个方向不再记录");
                self.broken = true;
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 一帧的字节：`rsv1` 置位 = 压缩帧；客户端方向的帧带掩码
    fn frame(fin: bool, rsv1: bool, opcode: u8, payload: &[u8], mask: bool) -> Vec<u8> {
        let mut out = vec![(u8::from(fin) << 7) | (u8::from(rsv1) << 6) | opcode];
        let flag = if mask { 0x80 } else { 0 };
        match payload.len() {
            n if n < 126 => out.push(flag | n as u8),
            n if n <= u16::MAX as usize => {
                out.push(flag | 126);
                out.extend((n as u16).to_be_bytes());
            }
            n => {
                out.push(flag | 127);
                out.extend((n as u64).to_be_bytes());
            }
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

    /// permessage-deflate 的一条压缩消息：同一个压缩器连着压，上下文跨消息延续
    fn deflate_message(c: &mut flate2::Compress, plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut scratch = vec![0u8; 1024];
        let mut pos = 0;
        // 输出缓冲可能不够用：按"吃进多少、吐出多少"循环，直到整段压完、以同步刷新标记结尾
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

    fn run(tap: &mut FrameTap, bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut got = Vec::new();
        tap.feed(bytes, &mut |op, p| got.push((op, p.to_vec())));
        got
    }

    fn v(op: u8, payload: &[u8]) -> (u8, Vec<u8>) {
        (op, payload.to_vec())
    }

    #[test]
    fn tap_records_messages_control_frames_and_fragments() {
        let mut tap = FrameTap::new(false);
        let big = vec![7u8; 70_000]; // 走 64 位长度
        let mut bytes = frame(true, false, 1, "你好".as_bytes(), false);
        bytes.extend(frame(true, false, 9, b"ping", false));
        // 二进制消息分两片：起始帧 FIN=0，续帧 opcode=0
        bytes.extend(frame(false, false, 2, b"ab", false));
        bytes.extend(frame(true, false, 0, b"cd", false));
        bytes.extend(frame(true, false, 0x8, b"", false));
        bytes.extend(frame(true, false, 2, &big, false));
        assert_eq!(
            run(&mut tap, &bytes),
            vec![
                v(1, "你好".as_bytes()),
                v(9, b""),
                v(2, b"abcd"),
                v(8, b""),
                v(2, &big),
            ]
        );
    }

    #[test]
    fn tap_unmasks_client_frames_at_any_chunking() {
        let bytes = frame(true, false, 1, "在不？".as_bytes(), true);
        for size in [1usize, 3, 500] {
            let mut tap = FrameTap::new(false);
            let mut got = Vec::new();
            for c in bytes.chunks(size) {
                got.extend(run(&mut tap, c));
            }
            assert_eq!(got, vec![v(1, "在不？".as_bytes())], "每块 {size} 字节");
        }
    }

    #[test]
    fn tap_inflates_permessage_deflate_with_shared_context() {
        let mut c = flate2::Compress::new(Default::default(), false);
        let long = "同一段话反复出现，后一条消息会引用前一条。".repeat(40);
        let first = deflate_message(&mut c, long.as_bytes());
        let second = deflate_message(&mut c, long.as_bytes());
        assert!(
            second.len() < first.len() / 2,
            "夹具自检：第二条引用了第一条的上下文（{} vs {}）",
            second.len(),
            first.len()
        );
        let mut tap = FrameTap::new(true);
        // 第一条分两片：起始帧带压缩位，续帧不带；第二条是单帧
        let (a, b) = first.split_at(first.len() / 2);
        let mut bytes = frame(false, true, 1, a, true);
        bytes.extend(frame(true, false, 0, b, true));
        bytes.extend(frame(true, true, 1, &second, true));
        let want = vec![v(1, long.as_bytes()), v(1, long.as_bytes())];
        assert_eq!(run(&mut tap, &bytes), want);
    }

    #[test]
    fn tap_stops_recording_on_invalid_input() {
        // 没协商压缩却来了压缩帧
        let mut tap = FrameTap::new(false);
        assert!(run(&mut tap, &frame(true, true, 1, b"x", false)).is_empty());
        // 之后正常的帧也不再记录（字节仍由泵透传）
        assert!(run(&mut tap, &frame(true, false, 1, b"ok", false)).is_empty());

        // 不认识的 opcode
        let mut tap = FrameTap::new(false);
        assert!(run(&mut tap, &frame(true, false, 0xf, b"", false)).is_empty());
        assert!(tap.broken);

        // 续帧前面没有起始帧
        let mut tap = FrameTap::new(false);
        assert!(run(&mut tap, &frame(true, false, 0, b"cd", false)).is_empty());
        assert!(tap.broken);

        // 控制帧超过 125 字节
        let mut tap = FrameTap::new(false);
        assert!(run(&mut tap, &frame(true, false, 9, &[0u8; 126], false)).is_empty());
        assert!(tap.broken);
    }
}
