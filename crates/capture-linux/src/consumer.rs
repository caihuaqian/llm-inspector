//! 消费者：重组栈的 Incoming → CapturedConnection。
//!
//! 81 号 TCP 延迟 open 的 Linux 版（与 macOS inspector-runtime::receive_connection
//! 同语义）：SYN 被门控扣住 → 对 IP 头的**真实目的地**建唯一一条上游 TCP
//! （Resolved 直连、无 DNS、无超时——79 号）→ 成功 accept() 放行（应用这才
//! 看到"已连接"）；失败 refuse() 回 RST（如实拒绝，Happy Eyeballs 自愈照常），
//! **不派发**连接（观测面看到的是真实失败，不是伪造流）。

use std::sync::atomic::{AtomicU64, Ordering};

use llm_inspector_capture_core::{
    CapturedConnection, CapturedStream, ConnectionId, Destination, ProcessIdentity,
};
use llm_inspector_tcp_reassembly::Incoming;

static NEXT_FLOW_ID: AtomicU64 = AtomicU64::new(1);

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn(
    mut incoming_rx: tokio::sync::mpsc::Receiver<Incoming>,
    conn_tx: tokio::sync::mpsc::Sender<CapturedConnection>,
    parts: std::sync::Arc<crate::SessionParts>,
    orig_by_port: std::sync::Arc<std::sync::Mutex<crate::bpf::OrigByPort>>,
    counters: std::sync::Arc<crate::config::Counters>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        tracing::info!("capture-linux consumer 启动（TUN={}）", parts.tun_name);
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                inc = incoming_rx.recv() => {
                    let Some(inc) = inc else { break };
                    if let Some(conn) = handle(inc, &orig_by_port).await {
                        counters.0.fetch_add(1, Ordering::Relaxed); // claimed
                        if conn_tx.send(conn).await.is_err() {
                            break; // 消费方（观测管线）全部退出
                        }
                    } else {
                        counters.1.fetch_add(1, Ordering::Relaxed); // passed（如实拒绝）
                    }
                }
            }
        }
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

/// 上游建连成功 → Some(CapturedConnection)；失败 → refuse + None。
async fn handle(
    inc: Incoming,
    orig_by_port: &std::sync::Arc<std::sync::Mutex<crate::bpf::OrigByPort>>,
) -> Option<CapturedConnection> {
    let id = ConnectionId(NEXT_FLOW_ID.fetch_add(1, Ordering::Relaxed));
    let mut dst = inc.dst;
    let src = inc.src;
    // v2：目的地是 FAKE → 还原真实目的地（sockops 发布表；读完即删）
    // 91 §2.4.2：entry 自带 connect 时刻的 tgid——归属直取，免扫 /proc/net/tcp
    let mut owner_tgid: Option<u32> = None;
    if is_fake(dst) {
        let port_key = src.port() as u32;
        let entry = orig_by_port.lock().unwrap().get(&port_key, 0).map(|w| w.0);
        if let Ok(entry) = entry {
            orig_by_port.lock().unwrap().remove(&port_key).ok();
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
            inc.refuse();
            return None;
        }
    }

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

    // 81 号：先建上游，成功才放行 SYN（Resolved 直连、无 DNS、无超时）
    match tokio::net::TcpStream::connect(dst).await {
        Ok(upstream) => {
            upstream.set_nodelay(true).ok();
            let stream = inc.accept();
            Some(CapturedConnection {
                id,
                source: src,
                destination: Destination::Resolved(dst),
                process,
                stream: CapturedStream::new(stream),
                preconnected: Some(upstream),
            })
        }
        Err(e) => {
            tracing::info!("PRECONNECT_FAIL: {dst} err={e:?}");
            inc.refuse();
            None
        }
    }
}
