//! 串联冒烟测试（R04 验收件，`docs/05-architecture-decision.md` §五）。
//!
//! 证明：显式入口与透明入口构造的 `CapturedConnection` 摊平成 `FlowMeta`/`ObsEvent`
//! 后，流经**同一条**观测类型链直至内存 sink。两入口唯一差异是元数据的如实性
//! （process 是否为 None）。trace-model 不依赖 capture-core（依赖方向断言由编译保证）。

use bytes::Bytes;
use llm_inspector_capture_core::{
    CaptureFilter, CapturedConnection, CapturedStream, ConnectionId, Destination, ProcessIdentity,
};
use llm_inspector_trace_model::{
    Completeness, Direction, EndReason, FlowId, FlowMeta, FlowRecord, IncompleteReason, ObsEvent,
};
use std::net::SocketAddr;
use std::pin::Pin;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// 测试用内存双向流（最小实现，满足 AsyncStream blanket impl）
struct DuplexLoopback {
    buf: Vec<u8>,
}

impl AsyncRead for DuplexLoopback {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.buf.is_empty() {
            return std::task::Poll::Pending;
        }
        let n = self.buf.len().min(buf.remaining());
        buf.put_slice(&self.buf[..n]);
        self.buf.drain(..n);
        std::task::Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for DuplexLoopback {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        // 回环写：把写入字节扔回读侧，测试里不真正消费
        let _ = buf;
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// 摊平：CapturedConnection → FlowMeta（上游→trace-model 的纯数据边界）
fn flatten(conn: &CapturedConnection, scheme: &str, alpn: Option<&str>) -> FlowMeta {
    FlowMeta {
        flow: FlowId(conn.id.0),
        pid: conn.process.as_ref().map(|p| p.pid),
        process_name: conn.process.as_ref().and_then(|p| p.name.clone()),
        destination: format!("{}:{}", conn.destination.host(), conn.destination.port()),
        scheme: scheme.to_string(),
        alpn: alpn.map(String::from),
    }
}

/// 模拟观测链的内存 sink：收集 ObsEvent（真实实现是有界等待式队列 + 写线程，A02/A04）
fn collect_events(sink: &mut Vec<ObsEvent>, events: Vec<ObsEvent>) {
    sink.extend(events);
}

fn explicit_entry_connection() -> CapturedConnection {
    // Phase 1 形态：显式代理入口。process = None（如实），目的地来自 CONNECT。
    CapturedConnection {
        id: ConnectionId(1),
        process: None,
        source: "127.0.0.1:54321".parse::<SocketAddr>().unwrap(),
        destination: Destination::Resolved("1.2.3.4:443".parse().unwrap()),
        stream: CapturedStream::new(DuplexLoopback { buf: Vec::new() }),
    }
}

fn transparent_entry_connection() -> CapturedConnection {
    // Phase 3 形态：透明捕获（B2）。process = Some，目的地可能是未解析 hostname。
    CapturedConnection {
        id: ConnectionId(2),
        process: Some(ProcessIdentity {
            pid: 4242,
            name: Some("claude".into()),
            executable: Some("/usr/local/bin/claude".into()),
        }),
        source: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        destination: Destination::Hostname("api.anthropic.com".into(), 443),
        stream: CapturedStream::new(DuplexLoopback { buf: Vec::new() }),
    }
}

#[test]
fn explicit_entry_flows_through_chain() {
    let conn = explicit_entry_connection();
    let meta = flatten(&conn, "https", Some("h2"));

    assert_eq!(meta.pid, None, "显式入口如实无进程归属");
    assert_eq!(meta.destination, "1.2.3.4:443");

    let mut sink = Vec::new();
    collect_events(
        &mut sink,
        vec![
            ObsEvent::FlowStart { flow: meta },
            ObsEvent::Chunk {
                flow: FlowId(1),
                dir: Direction::ClientToServer,
                seq: 0,
                bytes: Bytes::from_static(b"GET /v1/messages"),
            },
            ObsEvent::Chunk {
                flow: FlowId(1),
                dir: Direction::ServerToClient,
                seq: 0,
                bytes: Bytes::from_static(b"HTTP/2 200"),
            },
            ObsEvent::FlowEnd {
                flow: FlowId(1),
                record: FlowRecord {
                    end_reason: EndReason::Eof,
                    completeness: Completeness::Complete,
                },
            },
        ],
    );

    assert_eq!(sink.len(), 4);
    match &sink[3] {
        ObsEvent::FlowEnd { record, .. } => {
            assert_eq!(record.completeness, Completeness::Complete);
        }
        other => panic!("expected FlowEnd, got {other:?}"),
    }
}

#[test]
fn transparent_entry_flows_through_same_chain() {
    let conn = transparent_entry_connection();
    let meta = flatten(&conn, "https", Some("h2"));

    assert_eq!(meta.pid, Some(4242), "透明入口携带进程归属");
    assert_eq!(meta.process_name.as_deref(), Some("claude"));
    assert_eq!(
        meta.destination, "api.anthropic.com:443",
        "hostname 目的地如实"
    );

    let mut sink = Vec::new();
    collect_events(
        &mut sink,
        vec![
            ObsEvent::FlowStart { flow: meta },
            ObsEvent::FlowEnd {
                flow: FlowId(2),
                record: FlowRecord {
                    end_reason: EndReason::Error("connection reset".into()),
                    completeness: Completeness::Incomplete {
                        reason: IncompleteReason::StoreFailed,
                    },
                },
            },
        ],
    );

    match &sink[1] {
        ObsEvent::FlowEnd { record, .. } => {
            assert_eq!(
                record.completeness,
                Completeness::Incomplete {
                    reason: IncompleteReason::StoreFailed
                },
                "存储失败如实标记（A04）"
            );
        }
        other => panic!("expected FlowEnd, got {other:?}"),
    }
}

/// 过滤器类型可用性（语义实现随 15 号；这里锁 API 形状）
#[test]
fn capture_filter_shapes() {
    let filters = [
        CaptureFilter::Pid(1234),
        CaptureFilter::ProcessName("claude".into()),
        CaptureFilter::Any,
    ];
    assert_eq!(filters.len(), 3);
}
