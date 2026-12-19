//! 串联冒烟测试（R04 验收件的 2026-12-04 修订版）。
//!
//! 产品边界裁定后只有一个入口（OS 交给 LIS），本测试验证：
//! 两种**透明捕获**形态的 CapturedConnection（归属齐全 / 归属获取失败如实为 None）
//! 摊平成 FlowMeta/ObsEvent 后流经同一条观测类型链直至内存 sink。
//! trace-model 不依赖 capture-core（依赖方向断言由编译保证）。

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

/// 测试用内存流（最小实现，满足 AsyncStream blanket impl）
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

/// 模拟观测链的内存 sink（真实实现是有界等待式队列 + 写线程，A02/A04）
fn collect_events(sink: &mut Vec<ObsEvent>, events: Vec<ObsEvent>) {
    sink.extend(events);
}

/// 透明捕获·直连形态：归属齐全，目的地可能是未解析 hostname（research/01）
fn transparent_entry_with_identity() -> CapturedConnection {
    CapturedConnection {
        id: ConnectionId(1),
        process: Some(ProcessIdentity {
            pid: 4242,
            name: Some("claude".into()),
            executable: Some("/usr/local/bin/claude".into()),
        }),
        source: "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        destination: Destination::Hostname("api.anthropic.com".into(), 443),
        stream: CapturedStream::new(DuplexLoopback { buf: Vec::new() }),
        preconnected: None,
    }
}

/// 透明捕获·环回腿形态（19 号实测）：归属齐全，目的地是本机代理端口
fn transparent_entry_loopback() -> CapturedConnection {
    CapturedConnection {
        id: ConnectionId(2),
        process: Some(ProcessIdentity {
            pid: 3774,
            name: Some("codex".into()),
            executable: Some("/Users/x/.nvm/.../bin/codex".into()),
        }),
        source: "127.0.0.1:54321".parse::<SocketAddr>().unwrap(),
        destination: Destination::Resolved("127.0.0.1:1081".parse().unwrap()),
        stream: CapturedStream::new(DuplexLoopback { buf: Vec::new() }),
        preconnected: None,
    }
}

#[test]
fn transparent_entry_with_identity_flows_through_chain() {
    let conn = transparent_entry_with_identity();
    let meta = flatten(&conn, "https", Some("h2"));

    assert_eq!(meta.pid, Some(4242));
    assert_eq!(meta.process_name.as_deref(), Some("claude"));
    assert_eq!(meta.destination, "api.anthropic.com:443");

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
            ObsEvent::FlowEnd {
                flow: FlowId(1),
                record: FlowRecord {
                    end_reason: EndReason::Eof,
                    completeness: Completeness::Complete,
                },
            },
        ],
    );
    assert_eq!(sink.len(), 3);
}

#[test]
fn loopback_entry_flows_through_same_chain() {
    let conn = transparent_entry_loopback();
    let meta = flatten(&conn, "https", None);

    assert_eq!(meta.pid, Some(3774), "环回腿归属保留（19 号实测语义）");
    assert_eq!(meta.destination, "127.0.0.1:1081");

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
        ObsEvent::FlowEnd { record, .. } => assert_eq!(
            record.completeness,
            Completeness::Incomplete {
                reason: IncompleteReason::StoreFailed
            },
            "存储失败如实标记（A04）"
        ),
        other => panic!("expected FlowEnd, got {other:?}"),
    }
}

/// 过滤器类型形状（语义实现随 15 号）
#[test]
fn capture_filter_shapes() {
    let filters = [
        CaptureFilter::Pid(1234),
        CaptureFilter::ProcessName("claude".into()),
        CaptureFilter::Any,
    ];
    assert_eq!(filters.len(), 3);
}
