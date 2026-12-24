//! 重组栈核心：SYN 门控（81 号延迟 open）+ smoltcp 驱动 + 连接表。
//!
//! 与参考实现（mitmproxy_rs）的关键差异：SYN **不立即回 SYN-ACK**——扣在
//! 门控里，等消费者对原始目的地建好唯一一条上游 TCP 后才放行；失败则回
//! RST（应用拿到与直连一致的连接拒绝，Happy Eyeballs 自愈照常）。

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::socket::tcp;
use smoltcp::time::Instant;
use smoltcp::wire::{
    HardwareAddress, IpAddress, IpCidr, Ipv4Address, Ipv4Packet, Ipv6Address, Ipv6Packet,
    TcpPacket, TcpRepr,
};
use tokio::sync::mpsc;

use crate::conn::{ConnShared, Gate, Incoming, ProcessInfo, ReassembledStream};
use crate::device::{InboundQueue, OutboundTx, VirtualDevice};

/// 消费者与外部生命周期命令（无界：裁决/控制绝不能因背压丢失）。
pub(crate) enum ConnCmd {
    /// 裁决：放行（true，回 SYN-ACK）/ 拒绝（false，回 RST）
    Accept((SocketAddr, SocketAddr), bool),
    /// 外部通知（如 WinDivert SocketClose / eBPF 关流）：客户端已放弃门控中的连接
    Abort((SocketAddr, SocketAddr)),
}

/// 每连接状态。
struct Conn {
    gated: bool,
    handle: Option<SocketHandle>,
    /// from_app 队头中已交给发送缓冲区的字节数，仅由栈线程更新。
    send_offset: usize,
    shared: Arc<ConnShared>,
    /// 门控期间扣住的原始 SYN 包（含可能的 TFO 数据）
    held_syn: Option<Vec<u8>>,
    /// 门控期客户端主动放弃时向 `Incoming::cancelled()` 广播取消
    cancel_tx: Option<tokio::sync::watch::Sender<bool>>,
}

/// 轻量克隆句柄：供包源侧（如 WinDivert SOCKET 层 `SocketClose`）在拆走 `packets`/`outbound` 后通知栈中止门控连接。
#[derive(Clone)]
pub struct ReassemblerAborter {
    cmd_tx: mpsc::UnboundedSender<ConnCmd>,
}

impl ReassemblerAborter {
    /// 通知重组栈：客户端已主动关闭 `(src, dst)` 本地 socket（例如 Happy Eyeballs 250ms 放弃慢 IPv6 SYN）。
    /// 若该连接仍处于 SYN 门控期，立即清理门控表项并唤醒 `Incoming::cancelled()` 中止上游 `preconnect`。
    pub fn abort_flow(&self, tuple: (SocketAddr, SocketAddr)) {
        let _ = self.cmd_tx.send(ConnCmd::Abort(tuple));
    }
}

/// 重组器句柄（包源侧持有）。
pub struct ReassemblerHandle {
    /// 包源 → 栈：入包（裸 IP 包）
    pub packets: mpsc::Sender<Vec<u8>>,
    /// 栈 → 包源：出包（SYN-ACK/ACK/数据/FIN/RST，注入回应用网络）
    pub outbound: mpsc::Receiver<Vec<u8>>,
    aborter: ReassemblerAborter,
}

impl ReassemblerHandle {
    /// 获取可跨线程克隆的门控取消器（在移动 `packets` / `outbound` 前提取）。
    pub fn aborter(&self) -> ReassemblerAborter {
        self.aborter.clone()
    }

    /// 通知重组栈客户端已主动关闭 `(src, dst)` 本地 socket。
    pub fn abort_flow(&self, tuple: (SocketAddr, SocketAddr)) {
        self.aborter.abort_flow(tuple);
    }
}

/// 启动重组栈。返回 (句柄, 新连接事件流)。
pub fn spawn() -> (ReassemblerHandle, mpsc::Receiver<Incoming>) {
    let (packet_tx, mut packet_rx) = mpsc::channel::<Vec<u8>>(2048);
    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(2048);
    let (incoming_tx, incoming_rx) = mpsc::channel::<Incoming>(2048);
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ConnCmd>();
    let aborter = ReassemblerAborter {
        cmd_tx: cmd_tx.clone(),
    };

    let inbound: InboundQueue = Arc::new(std::sync::Mutex::new(VecDeque::new()));
    let mut stack = TcpStack::new(Arc::clone(&inbound), out_tx, cmd_tx.clone(), incoming_tx);

    tokio::spawn(async move {
        // 驱动节拍：包/命令即时处理；空闲时定时 poll（重传/keepalive）
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        loop {
            tokio::select! {
                pkt = packet_rx.recv() => {
                    let Some(p) = pkt else { break };
                    if stack.handle_packet(&p) {
                        stack.push_inbound(p);
                    }
                    stack.drive();
                }
                cmd = cmd_rx.recv() => {
                    let Some(c) = cmd else { break };
                    stack.handle_cmd(c);
                    stack.drive();
                }
                _ = tick.tick() => {
                    stack.drive();
                }
            }
        }
        tracing::debug!("tcp-reassembly 栈退出");
    });

    (
        ReassemblerHandle {
            packets: packet_tx,
            outbound: out_rx,
            aborter,
        },
        incoming_rx,
    )
}

struct TcpStack {
    iface: Interface,
    device: VirtualDevice,
    sockets: SocketSet<'static>,
    conns: HashMap<(SocketAddr, SocketAddr), Conn>,
    finished: Vec<(SocketAddr, SocketAddr)>,
    outbound: OutboundTx,
    cmd_tx: mpsc::UnboundedSender<ConnCmd>,
    incoming_tx: mpsc::Sender<Incoming>,
}

impl TcpStack {
    fn new(
        inbound: InboundQueue,
        outbound: OutboundTx,
        cmd_tx: mpsc::UnboundedSender<ConnCmd>,
        incoming_tx: mpsc::Sender<Incoming>,
    ) -> Self {
        let mut device = VirtualDevice::new(inbound, outbound.clone());
        let config = Config::new(HardwareAddress::Ip);
        let mut iface = Interface::new(config, &mut device, Instant::now());
        // 收下发给任意目的地/源的包（IP 头 dst 就是原始目的地）
        iface.set_any_ip(true);
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(IpAddress::v4(0, 0, 0, 1), 0))
                .unwrap();
            addrs
                .push(IpCidr::new(IpAddress::v6(0, 0, 0, 0, 0, 0, 0, 1), 0))
                .unwrap();
        });
        iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::new(0, 0, 0, 1))
            .unwrap();
        iface
            .routes_mut()
            .add_default_ipv6_route(Ipv6Address::new(0, 0, 0, 0, 0, 0, 0, 1))
            .unwrap();

        TcpStack {
            iface,
            device,
            sockets: SocketSet::new(Vec::new()),
            conns: HashMap::new(),
            finished: Vec::new(),
            outbound,
            cmd_tx,
            incoming_tx,
        }
    }

    fn push_inbound(&mut self, packet: Vec<u8>) {
        self.device.inject(packet);
    }

    /// 一轮驱动：poll → socket I/O → 再 poll。
    fn drive(&mut self) {
        self.iface
            .poll(Instant::now(), &mut self.device, &mut self.sockets);
        self.process_sockets();
        self.iface
            .poll(Instant::now(), &mut self.device, &mut self.sockets);
    }

    fn handle_cmd(&mut self, cmd: ConnCmd) {
        match cmd {
            ConnCmd::Accept(tuple, ok) => self.gate_release(tuple, ok),
            ConnCmd::Abort(tuple) => self.gate_abort(tuple),
        }
    }

    fn gate_abort(&mut self, tuple: (SocketAddr, SocketAddr)) {
        if self.conns.get(&tuple).is_some_and(|c| c.gated) {
            if let Some(mut removed) = self.conns.remove(&tuple) {
                if let Some(tx) = removed.cancel_tx.take() {
                    let _ = tx.send(true);
                }
            }
        }
    }

    /// 入包预处理。返回 true = 直通（交给栈），false = 已扣住/已拒绝（不入栈）。
    fn handle_packet(&mut self, raw: &[u8]) -> bool {
        let parsed = parse_tcp(raw);
        let Some((src, dst, tcp)) = parsed else {
            return false;
        };
        let tuple = (src, dst);
        if tcp.syn() && !tcp.ack() {
            match self.conns.get_mut(&tuple) {
                Some(conn) if conn.gated => {
                    // 重传 SYN：更新扣住的包（保最新，放行时喂它）
                    conn.held_syn = Some(raw.to_vec());
                    false
                }
                Some(_) => true, // Open 阶段的 SYN 重传：直通
                None => {
                    // 新 SYN：门控扣住，等消费者对 dst 建上游后裁决
                    let shared = ConnShared::new();
                    let stream = ReassembledStream::new(Arc::clone(&shared));
                    let gate = Gate::new(self.cmd_tx.clone(), tuple);
                    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
                    let incoming = Incoming::new(src, dst, None, gate, stream, cancel_rx);
                    let conn = Conn {
                        gated: true,
                        handle: None,
                        send_offset: 0,
                        shared,
                        held_syn: Some(raw.to_vec()),
                        cancel_tx: Some(cancel_tx),
                    };
                    self.conns.insert(tuple, conn);
                    if self.incoming_tx.try_send(incoming).is_err() {
                        // 消费者没了/满了：如实拒绝（绝不假装成功）
                        self.conns.remove(&tuple);
                        send_rst(&self.outbound, raw);
                        return false;
                    }
                    false
                }
            }
        } else if let Some(conn) = self.conns.get(&tuple) {
            if conn.gated {
                if tcp.rst() || tcp.fin() {
                    // 客户端在门控期发 RST/FIN 放弃连接：立即删表并通知消费者中止上游 preconnect
                    self.gate_abort(tuple);
                }
                // 门控期 smoltcp 尚无 SocketHandle，非 SYN 包不入栈
                false
            } else {
                true
            }
        } else if tcp.rst() {
            false // 无主 RST：吞掉
        } else {
            // 无主数据/ACK：RST（对端早亡流量的标准回应）
            send_rst(&self.outbound, raw);
            false
        }
    }

    /// 门控裁决。
    fn gate_release(&mut self, tuple: (SocketAddr, SocketAddr), ok: bool) {
        let Some(conn) = self.conns.get_mut(&tuple) else {
            return;
        };
        if !conn.gated {
            return;
        }
        conn.cancel_tx = None;
        let held = conn.held_syn.take();
        if !ok {
            self.conns.remove(&tuple);
            if let Some(raw) = held.as_deref() {
                send_rst(&self.outbound, raw);
            }
            return;
        }
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
            tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
        );
        if socket.listen(tuple.1).is_err() {
            self.conns.remove(&tuple);
            if let Some(raw) = held.as_deref() {
                send_rst(&self.outbound, raw);
            }
            return;
        }
        socket.set_keep_alive(Some(smoltcp::time::Duration::from_secs(28)));
        conn.handle = Some(self.sockets.add(socket));
        conn.gated = false;
        if let Some(raw) = held {
            self.push_inbound(raw); // SYN-ACK 随 poll 立即发出
        }
    }

    fn process_sockets(&mut self) {
        let tuples: Vec<(SocketAddr, SocketAddr)> = self.conns.keys().copied().collect();
        for tuple in tuples {
            let Some(conn) = self.conns.get_mut(&tuple) else {
                continue;
            };
            let Some(handle) = conn.handle else {
                continue; // 仍门控
            };
            let shared = &conn.shared;
            let socket = self.sockets.get_mut::<tcp::Socket>(handle);

            // ① 栈 → 应用：数据 + FIN 通知
            if socket.can_recv() {
                let mut buf = vec![0u8; socket.recv_queue()];
                let n = socket.recv_slice(&mut buf).unwrap_or(0);
                buf.truncate(n);
                if n > 0 {
                    shared.to_app.lock().unwrap().push_back(buf);
                    shared.wake_read();
                }
            }
            use tcp::State::*;
            if matches!(
                socket.state(),
                CloseWait | LastAck | Closing | TimeWait | Closed
            ) && !shared.stack_fin.load(std::sync::atomic::Ordering::SeqCst)
            {
                shared
                    .stack_fin
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                shared.wake_all();
            }

            // ② 只推进队头。缓冲区写满时保留偏移，后面的块不能越过未发完的块。
            if socket.can_send() {
                let mut queue = shared.from_app.lock().unwrap();
                let mut sent = 0;
                while let Some(chunk) = queue.front() {
                    let n = socket.send_slice(&chunk[conn.send_offset..]).unwrap_or(0);
                    sent += n;
                    conn.send_offset += n;
                    if conn.send_offset < chunk.len() {
                        break;
                    }
                    queue.pop_front();
                    conn.send_offset = 0;
                }
                if sent > 0 {
                    shared
                        .from_app_bytes
                        .fetch_sub(sent, std::sync::atomic::Ordering::SeqCst);
                    drop(queue);
                    shared.wake_write();
                }
            }
            if shared.app_eof.load(std::sync::atomic::Ordering::SeqCst)
                && matches!(socket.state(), Established | CloseWait)
                && shared.from_app.lock().unwrap().is_empty()
            {
                socket.close(); // 发 FIN（优雅半关；CloseWait = 已收对端 FIN）
            }

            // ③ 终结回收（Closed：握手失败/正常收尾）
            if socket.state() == Closed {
                shared
                    .stack_fin
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                shared.wake_all();
                self.finished.push(tuple);
            }
        }
        for tuple in self.finished.drain(..) {
            if let Some(conn) = self.conns.remove(&tuple) {
                if let Some(handle) = conn.handle {
                    self.sockets.remove(handle);
                }
            }
        }
    }
}

/// 解析裸 IP 包 → (src, dst, TcpPacket 视图)。非 TCP/畸形 → None。
fn parse_tcp(raw: &[u8]) -> Option<(SocketAddr, SocketAddr, TcpPacket<&[u8]>)> {
    let (src_ip, dst_ip, payload) = match raw.first()? >> 4 {
        4 => {
            let pkt = Ipv4Packet::new_checked(raw).ok()?;
            if pkt.next_header() != smoltcp::wire::IpProtocol::Tcp {
                return None;
            }
            (
                IpAddr::V4(pkt.src_addr()),
                IpAddr::V4(pkt.dst_addr()),
                pkt.payload(),
            )
        }
        6 => {
            // IPv6 固定头 40B（扩展头暂不遍历——TUN 场景 TCP 直载）
            if raw.len() < 48 || raw[6] != 6 {
                return None;
            }
            let mut src = [0u8; 16];
            src.copy_from_slice(&raw[8..24]);
            let mut dst = [0u8; 16];
            dst.copy_from_slice(&raw[24..40]);
            (IpAddr::V6(src.into()), IpAddr::V6(dst.into()), &raw[40..])
        }
        _ => return None,
    };
    let tcp = TcpPacket::new_checked(payload).ok()?;
    Some((
        SocketAddr::new(src_ip, tcp.src_port()),
        SocketAddr::new(dst_ip, tcp.dst_port()),
        tcp,
    ))
}

/// 对来包回 RST（诚实拒绝；SYN 与无主数据通用）。
fn send_rst(outbound: &OutboundTx, raw: &[u8]) {
    let Some((src, dst, tcp)) = parse_tcp(raw) else {
        return;
    };
    // RST+ACK：seq/ack = 对端 seq + 1（SYN 场景的标准回应）
    let seq = tcp.seq_number().0.wrapping_add(1);
    let repr = TcpRepr {
        src_port: dst.port(),
        dst_port: src.port(),
        seq_number: smoltcp::wire::TcpSeqNumber(seq),
        ack_number: Some(smoltcp::wire::TcpSeqNumber(seq)),
        window_len: 0,
        window_scale: None,
        max_seg_size: None,
        sack_permitted: false,
        sack_ranges: [None; 3],
        payload: &[],
        control: smoltcp::wire::TcpControl::Rst,
        timestamp: None,
    };
    let mut buf = vec![0u8; 20];
    let mut pkt = TcpPacket::new_unchecked(&mut buf[..]);
    let cx = smoltcp::phy::ChecksumCapabilities::default();
    let (ip_src, ip_dst) = match (dst.ip(), src.ip()) {
        (IpAddr::V4(s), IpAddr::V4(d)) => (IpAddress::Ipv4(s), IpAddress::Ipv4(d)),
        (IpAddr::V6(s), IpAddr::V6(d)) => (IpAddress::Ipv6(s), IpAddress::Ipv6(d)),
        // 混族地址不构成合法回包（TUN 场景 src/dst 同族）
        _ => return,
    };
    repr.emit(&mut pkt, &ip_src, &ip_dst, &cx);
    let packet = match (dst.ip(), src.ip()) {
        (IpAddr::V4(_), IpAddr::V4(_)) => wrap_ipv4(dst.ip(), src.ip(), &buf),
        (IpAddr::V6(_), IpAddr::V6(_)) => wrap_ipv6(dst.ip(), src.ip(), &buf),
        _ => return,
    };
    let _ = outbound.try_send(packet);
}

fn wrap_ipv4(src: IpAddr, dst: IpAddr, payload: &[u8]) -> Vec<u8> {
    let (IpAddr::V4(src), IpAddr::V4(dst)) = (src, dst) else {
        return Vec::new();
    };
    let mut buf = vec![0u8; 20 + payload.len()];
    let mut ip = Ipv4Packet::new_unchecked(&mut buf);
    ip.set_version(4);
    ip.set_header_len(20);
    ip.set_total_len((20 + payload.len()) as u16);
    ip.set_next_header(smoltcp::wire::IpProtocol::Tcp);
    ip.set_src_addr(src);
    ip.set_dst_addr(dst);
    ip.fill_checksum();
    buf[20..].copy_from_slice(payload);
    buf
}

/// IPv6 裸包封装（固定头 40B；TCP 校验和由 emit 按伪头算好，v6 无头校验和）。
fn wrap_ipv6(src: IpAddr, dst: IpAddr, payload: &[u8]) -> Vec<u8> {
    let (IpAddr::V6(src), IpAddr::V6(dst)) = (src, dst) else {
        return Vec::new();
    };
    let mut buf = vec![0u8; 40 + payload.len()];
    let mut ip = Ipv6Packet::new_unchecked(&mut buf);
    ip.set_version(6);
    ip.set_payload_len(payload.len() as u16);
    ip.set_next_header(smoltcp::wire::IpProtocol::Tcp);
    ip.set_hop_limit(64);
    ip.set_src_addr(src);
    ip.set_dst_addr(dst);
    buf[40..].copy_from_slice(payload);
    buf
}

/// 占位：ProcessInfo 供平台包源将来随包附带（当前经 Incoming.process 传 None）。
#[allow(dead_code)]
fn _process_info_marker() -> Option<ProcessInfo> {
    None
}
