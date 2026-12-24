//! 消费者：重组栈的 Incoming → CapturedConnection。
//!
//! 81 号 TCP 延迟 open + 133 号并发建连与取消联动：
//! - 每条入站 SYN 在独立的异步任务中并发发起上游 `TcpStream::connect`（彻底根除单条慢/黑洞 IPv6 SYN
//!   卡死全局新连接 127s 的队头阻塞）；
//! - 受 `FdBudget` 两级配额（总活跃上限 + 单地址族建连期上限）保护，满槽时诚实 `refuse()`；
//! - 门控期同时监听 `inc.cancelled()`：一旦客户端发来 RST 放弃连接，立即中止上游建连并释放配额。

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};

use llm_inspector_capture_core::{
    CapturedConnection, CapturedStream, ConnectionId, Destination, ProcessIdentity,
};
use llm_inspector_tcp_reassembly::{Incoming, ReassembledStream};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::config::{ActiveGuard, CaptureCounters};

static NEXT_FLOW_ID: AtomicU64 = AtomicU64::new(1);

/// 将 `ActiveGuard` 生命周期绑定到交付给观测管线的字节流上，流关闭析构时自动归还活跃槽位。
struct GuardedReassembledStream {
    inner: ReassembledStream,
    _active: ActiveGuard,
}

impl AsyncRead for GuardedReassembledStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for GuardedReassembledStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn(
    mut incoming_rx: tokio::sync::mpsc::Receiver<Incoming>,
    conn_tx: tokio::sync::mpsc::Sender<CapturedConnection>,
    parts: Arc<crate::SessionParts>,
    orig_by_port: Arc<std::sync::Mutex<crate::bpf::OrigByPort>>,
    counters: Arc<CaptureCounters>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        tracing::info!("capture-linux consumer 启动（TUN={}）", parts.tun_name);
        let mut tasks = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = tasks.join_next(), if !tasks.is_empty() => {}
                inc = incoming_rx.recv() => {
                    let Some(inc) = inc else { break };
                    let orig_by_port = Arc::clone(&orig_by_port);
                    let counters = Arc::clone(&counters);
                    let conn_tx = conn_tx.clone();
                    tasks.spawn(async move {
                        handle_one(inc, orig_by_port, counters, conn_tx).await;
                    });
                }
            }
        }
        tasks.shutdown().await;
        // parts 在此 drop → eBPF detach + v6 规则清理
    });
}

/// FAKE 地址（connect 钩子改写目的地用；见 ebpf crate）。
fn is_fake(dst: std::net::SocketAddr) -> bool {
    match dst.ip() {
        std::net::IpAddr::V4(v4) => v4.octets() == capture_linux_ebpf_common::FAKE_V4,
        std::net::IpAddr::V6(v6) => v6.octets() == capture_linux_ebpf_common::FAKE_V6,
    }
}

async fn handle_one(
    mut inc: Incoming,
    orig_by_port: Arc<std::sync::Mutex<crate::bpf::OrigByPort>>,
    counters: Arc<CaptureCounters>,
    conn_tx: tokio::sync::mpsc::Sender<CapturedConnection>,
) {
    let id = ConnectionId(NEXT_FLOW_ID.fetch_add(1, Ordering::Relaxed));
    let mut dst = inc.dst;
    let src = inc.src;
    // v2：目的地是 FAKE → 还原真实目的地（sockops 发布表；读完即删）
    // 91 §2.4.2：entry 自带 connect 时刻的 tgid——归属直取，免扫 /proc/net/tcp
    let mut owner_tgid: Option<u32> = None;
    if is_fake(dst) {
        let port_key = src.port() as u32;
        let entry = {
            let mut map = orig_by_port.lock().unwrap();
            let got = map.get(&port_key, 0).map(|w| w.0);
            if got.is_ok() {
                let _ = map.remove(&port_key);
            }
            got
        };
        if let Ok(entry) = entry {
            owner_tgid = Some(entry.tgid);
            let ip = match entry.family {
                2 => std::net::IpAddr::V4(std::net::Ipv4Addr::new(
                    entry.ip[0],
                    entry.ip[1],
                    entry.ip[2],
                    entry.ip[3],
                )),
                _ => {
                    let mut o = [0u8; 16];
                    o.copy_from_slice(&entry.ip);
                    std::net::IpAddr::V6(o.into())
                }
            };
            tracing::debug!("fake→real: {} → {ip}:{}", entry.port, src.port());
            dst = std::net::SocketAddr::new(ip, entry.port);
        } else {
            tracing::warn!("FAKE 目的地无发布记录（sockops 丢失？）——如实拒绝 {src}");
            counters.passed.fetch_add(1, Ordering::Relaxed);
            inc.refuse();
            return;
        }
    }

    let Some((active_guard, pending_guard)) = counters.try_slots(dst.is_ipv6()) else {
        counters.saturated.fetch_add(1, Ordering::Relaxed);
        counters.passed.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(%src, %dst, "capture-linux 并发建连/活跃配额已满，拒绝门控 SYN");
        inc.refuse();
        return;
    };

    // 归属：包源自带 → 用之；否则 DstEntry.tgid → /proc/<tgid>/exe（µs 级）
    let process = inc
        .process
        .clone()
        .or_else(|| owner_tgid.and_then(crate::proc::proc_info))
        .map(|p| ProcessIdentity {
            pid: p.pid,
            name: std::path::Path::new(&p.path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned()),
            executable: Some(p.path.into()),
        });

    // 81 号延迟 open + 133 号客户端取消联动（Resolved 直连、无 DNS、零人为短超时）
    let connect_res = tokio::select! {
        biased;
        _ = inc.cancelled() => {
            tracing::debug!(%src, %dst, "客户端在门控期已放弃连接，立即中止上游 preconnect");
            drop(pending_guard);
            drop(active_guard);
            return;
        }
        res = tokio::net::TcpStream::connect(dst) => res,
    };
    drop(pending_guard);

    match connect_res {
        Ok(upstream) => {
            upstream.set_nodelay(true).ok();
            let stream = GuardedReassembledStream {
                inner: inc.accept(),
                _active: active_guard,
            };
            let conn = CapturedConnection {
                id,
                source: src,
                destination: Destination::Resolved(dst),
                process,
                stream: CapturedStream::new(stream),
                preconnected: Some(upstream),
            };
            counters.claimed.fetch_add(1, Ordering::Relaxed);
            let _ = conn_tx.send(conn).await;
        }
        Err(e) => {
            tracing::info!("PRECONNECT_FAIL: {dst} err={e:?}");
            counters.passed.fetch_add(1, Ordering::Relaxed);
            inc.refuse();
        }
    }
}
