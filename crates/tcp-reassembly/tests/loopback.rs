//! 重组栈闭环测试：smoltcp 客户端（充当应用）⇄ 通道线 ⇄ tcp-reassembly 栈。
//!
//! 覆盖 85 号 P0 验收点：
//! - 握手/数据/FIN 全生命周期（echo 往返）
//! - **SYN 门控**：accept 前 SYN 被扣（客户端停在 SYN-SENT）；refuse → RST（如实拒绝）
//! - 100 并发连接 echo

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use llm_inspector_tcp_reassembly::spawn;
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp;
use smoltcp::time::Instant as SmolInstant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr, Ipv4Address};

/// 客户端侧虚拟网卡：rx 来自重组栈的出包，tx 泵回重组栈。
struct PairDevice {
    rx: Arc<Mutex<VecDeque<Vec<u8>>>>,
    tx: Vec<Vec<u8>>,
}

impl Device for PairDevice {
    type RxToken<'a>
        = PairRx
    where
        Self: 'a;
    type TxToken<'a>
        = PairTx<'a>
    where
        Self: 'a;

    fn receive(&mut self, _t: SmolInstant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let pkt = self.rx.lock().unwrap().pop_front()?;
        Some((PairRx { pkt }, PairTx { tx: &mut self.tx }))
    }

    fn transmit(&mut self, _t: SmolInstant) -> Option<Self::TxToken<'_>> {
        Some(PairTx { tx: &mut self.tx })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut c = DeviceCapabilities::default();
        c.medium = Medium::Ip;
        c.max_transmission_unit = 1420;
        c
    }
}

struct PairRx {
    pkt: Vec<u8>,
}

impl RxToken for PairRx {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.pkt)
    }
}

struct PairTx<'a> {
    tx: &'a mut Vec<Vec<u8>>,
}

impl TxToken for PairTx<'_> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buf = vec![0u8; len];
        let r = f(&mut buf);
        self.tx.push(buf);
        r
    }
}

/// 测试客户端：N 条 smoltcp 客户端 socket。
struct TestClient {
    iface: Interface,
    device: PairDevice,
    sockets: SocketSet<'static>,
}

impl TestClient {
    fn new() -> Self {
        let device = PairDevice {
            rx: Arc::new(Mutex::new(VecDeque::new())),
            tx: Vec::new(),
        };
        let config = Config::new(HardwareAddress::Ip);
        let mut iface = Interface::new(
            config,
            &mut {
                PairDevice {
                    rx: Arc::clone(&device.rx),
                    tx: Vec::new(),
                }
            },
            SmolInstant::now(),
        );
        iface.set_any_ip(true);
        iface.update_ip_addrs(|a| {
            a.push(IpCidr::new(IpAddress::v4(10, 0, 0, 1), 24)).unwrap();
        });
        iface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::new(10, 0, 0, 254))
            .unwrap();
        TestClient {
            iface,
            device: PairDevice {
                rx: Arc::clone(&device.rx),
                tx: Vec::new(),
            },
            sockets: SocketSet::new(Vec::new()),
        }
    }

    fn rx_handle(&self) -> Arc<Mutex<VecDeque<Vec<u8>>>> {
        Arc::clone(&self.device.rx)
    }

    fn connect(&mut self, remote: SocketAddr, local_port: u16) -> SocketHandle {
        let mut socket = tcp::Socket::new(
            tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
            tcp::SocketBuffer::new(vec![0u8; 64 * 1024]),
        );
        socket
            .connect(
                self.iface.context(),
                (
                    IpAddress::Ipv4(remote.ip().to_string().parse().unwrap()),
                    remote.port(),
                ),
                local_port,
            )
            .unwrap();
        self.sockets.add(socket)
    }

    fn socket(&mut self, handle: SocketHandle) -> &mut tcp::Socket<'static> {
        self.sockets.get_mut::<tcp::Socket<'static>>(handle)
    }

    /// 一轮泵：客户端出包 → 重组栈；重组栈出包 → 客户端收包；poll。
    async fn pump(
        &mut self,
        to_stack: &tokio::sync::mpsc::Sender<Vec<u8>>,
        from_stack: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
    ) {
        // ① 客户端 tx → 栈
        let outgoing = std::mem::take(&mut self.device.tx);
        for pkt in outgoing {
            let _ = to_stack.send(pkt).await;
        }
        // ② 栈 → 客户端 rx（非阻塞搬）
        while let Ok(pkt) = from_stack.try_recv() {
            self.device.rx.lock().unwrap().push_back(pkt);
        }
        // ③ poll 客户端栈
        self.iface
            .poll(SmolInstant::now(), &mut self.device, &mut self.sockets);
        // ④ 让 tokio 调度（重组栈任务跑一轮）
        tokio::time::sleep(Duration::from_millis(2)).await;
        // ⑤ 再搬一轮（栈在这 2ms 里出的包）
        while let Ok(pkt) = from_stack.try_recv() {
            self.device.rx.lock().unwrap().push_back(pkt);
        }
        let outgoing = std::mem::take(&mut self.device.tx);
        for pkt in outgoing {
            let _ = to_stack.send(pkt).await;
        }
        self.iface
            .poll(SmolInstant::now(), &mut self.device, &mut self.sockets);
    }
}

fn dst() -> SocketAddr {
    "1.2.3.4:443".parse().unwrap()
}

/// 等客户端 socket 达到目标状态（或超时失败）。
async fn wait_state(
    client: &mut TestClient,
    handle: SocketHandle,
    target: tcp::State,
    to_stack: &tokio::sync::mpsc::Sender<Vec<u8>>,
    from_stack: &mut tokio::sync::mpsc::Receiver<Vec<u8>>,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = client.socket(handle).state();
        // TimeWait 是正常终态（2MSL 等待）——视同 Closed
        if state == target || (target == tcp::State::Closed && state == tcp::State::TimeWait) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "等待 {target:?} 超时（现 {state:?}）"
        );
        client.pump(to_stack, from_stack).await;
    }
}

/// 消费者 echo：收什么回什么。
async fn echo_consumer(mut incoming: llm_inspector_tcp_reassembly::Incoming) {
    let mut stream = incoming.accept();
    loop {
        match stream.read_chunk().await.unwrap() {
            llm_inspector_tcp_reassembly::ReadOutcome::Data(d) => {
                stream.write(d).await.unwrap();
            }
            llm_inspector_tcp_reassembly::ReadOutcome::Fin
            | llm_inspector_tcp_reassembly::ReadOutcome::Reset => break,
        }
    }
    stream.shutdown_write();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn echo_roundtrip_and_graceful_close() {
    let (handle, mut incoming_rx) = spawn();
    let mut to_stack = handle.packets.clone();
    let mut from_stack = handle.outbound;
    let mut client = TestClient::new();

    // 消费者任务：accept + echo
    let consumer = tokio::spawn(async move {
        while let Some(inc) = incoming_rx.recv().await {
            tokio::spawn(echo_consumer(inc));
        }
    });

    let sock = client.connect(dst(), 40000);
    wait_state(
        &mut client,
        sock,
        tcp::State::Established,
        &to_stack,
        &mut from_stack,
    )
    .await;

    // 发 → 收 echo
    client.socket(sock).send_slice(b"hello-lis").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got = Vec::new();
    while got.len() < b"hello-lis".len() {
        assert!(Instant::now() < deadline, "echo 超时");
        client.pump(&to_stack, &mut from_stack).await;
        let socket = client.socket(sock);
        if socket.can_recv() {
            let mut buf = [0u8; 64];
            let n = socket.recv_slice(&mut buf).unwrap();
            got.extend_from_slice(&buf[..n]);
        }
    }
    assert_eq!(got, b"hello-lis");

    // 优雅关闭：客户端 FIN → 栈 FIN → 双侧 Closed
    client.socket(sock).close();
    wait_state(
        &mut client,
        sock,
        tcp::State::Closed,
        &to_stack,
        &mut from_stack,
    )
    .await;
    consumer.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refuse_resets_client() {
    let (handle, mut incoming_rx) = spawn();
    let mut to_stack = handle.packets.clone();
    let mut from_stack = handle.outbound;
    let mut client = TestClient::new();

    // 消费者：直接拒绝
    tokio::spawn(async move {
        while let Some(inc) = incoming_rx.recv().await {
            inc.refuse();
        }
    });

    let sock = client.connect(dst(), 40001);
    // SYN-SENT 之后收到 RST → Closed（与直连被拒同语义）
    wait_state(
        &mut client,
        sock,
        tcp::State::Closed,
        &to_stack,
        &mut from_stack,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn accept_is_gated_until_consumer_decides() {
    let (handle, mut incoming_rx) = spawn();
    let mut to_stack = handle.packets.clone();
    let mut from_stack = handle.outbound;
    let mut client = TestClient::new();

    // 消费者：收到 SYN 事件后故意等 200ms 再 accept
    let consumer = tokio::spawn(async move {
        let inc = incoming_rx.recv().await.expect("应有 SYN 事件");
        assert_eq!(inc.dst, dst(), "原始目的地必须来自 IP 头");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut stream = inc.accept();
        // echo 一把
        if let llm_inspector_tcp_reassembly::ReadOutcome::Data(d) =
            stream.read_chunk().await.unwrap()
        {
            stream.write(d).await.unwrap();
        }
        stream.shutdown_write();
    });

    let sock = client.connect(dst(), 40002);
    let started = Instant::now();
    // 门控期间客户端停在 SYN-SENT（SYN 被扣，无 SYN-ACK）
    let mut saw_syn_sent = false;
    let deadline = Instant::now() + Duration::from_millis(120);
    while Instant::now() < deadline {
        client.pump(&to_stack, &mut from_stack).await;
        let state = client.socket(sock).state();
        if state == tcp::State::SynSent {
            saw_syn_sent = true;
        }
        assert_ne!(state, tcp::State::Established, "accept 前不得建立");
    }
    assert!(saw_syn_sent, "门控期间应停留在 SYN-SENT");

    wait_state(
        &mut client,
        sock,
        tcp::State::Established,
        &to_stack,
        &mut from_stack,
    )
    .await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(190),
        "建立时间应含消费者等待（实得 {elapsed:?}）"
    );

    // echo 仍然工作
    client.socket(sock).send_slice(b"ping").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got = Vec::new();
    while got.len() < 4 {
        assert!(Instant::now() < deadline, "echo 超时");
        client.pump(&to_stack, &mut from_stack).await;
        let socket = client.socket(sock);
        if socket.can_recv() {
            let mut buf = [0u8; 16];
            let n = socket.recv_slice(&mut buf).unwrap();
            got.extend_from_slice(&buf[..n]);
        }
    }
    assert_eq!(got, b"ping");
    consumer.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_100_connections_echo() {
    let (handle, mut incoming_rx) = spawn();
    let mut to_stack = handle.packets.clone();
    let mut from_stack = handle.outbound;
    let mut client = TestClient::new();

    tokio::spawn(async move {
        while let Some(inc) = incoming_rx.recv().await {
            tokio::spawn(echo_consumer(inc));
        }
    });

    const N: usize = 100;
    let mut handles = Vec::with_capacity(N);
    for i in 0..N {
        handles.push(client.connect(dst(), 41000 + i as u16));
        client.pump(&to_stack, &mut from_stack).await;
    }

    // 全部建立
    let deadline = Instant::now() + Duration::from_secs(20);
    'outer: loop {
        assert!(Instant::now() < deadline, "并发建立超时");
        client.pump(&to_stack, &mut from_stack).await;
        for h in &handles {
            if client.socket(*h).state() != tcp::State::Established {
                continue 'outer;
            }
        }
        break;
    }

    // 每条发自己的标记并收 echo
    for (i, h) in handles.iter().enumerate() {
        let msg = format!("c-{i:03}").into_bytes();
        client.socket(*h).send_slice(&msg).unwrap();
    }
    let mut got: Vec<Vec<u8>> = vec![Vec::new(); N];
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if Instant::now() >= deadline {
            for (i, h) in handles.iter().enumerate() {
                let st = client.socket(*h).state();
                if got[i].len() < 6 {
                    eprintln!("CONN {i}: state={st:?} got={}", got[i].len());
                }
            }
            panic!("并发 echo 超时");
        }
        client.pump(&to_stack, &mut from_stack).await;
        let mut all = true;
        for (i, h) in handles.iter().enumerate() {
            let socket = client.socket(*h);
            if socket.can_recv() {
                let mut buf = [0u8; 32];
                let n = socket.recv_slice(&mut buf).unwrap();
                got[i].extend_from_slice(&buf[..n]);
            }
            if got[i].len() < 5 {
                all = false;
            }
        }
        if all {
            break;
        }
    }
    for (i, g) in got.iter().enumerate() {
        assert_eq!(g, format!("c-{i:03}").as_bytes(), "连接 {i} 回声错乱");
    }

    // 全关
    for h in &handles {
        client.socket(*h).close();
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    'close: loop {
        assert!(Instant::now() < deadline, "并发关闭超时");
        client.pump(&to_stack, &mut from_stack).await;
        for h in &handles {
            if client.socket(*h).state() != tcp::State::Closed {
                continue 'close;
            }
        }
        break;
    }
}

/// 85 号 P1：AsyncRead/AsyncWrite 适配面（管线直连路径）。
/// 消费者用 tokio 的 AsyncReadExt/AsyncWriteExt 收发——与 capture-linux
/// 经 CapturedStream 喂 handle_captured 的用法完全一致。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn async_io_adapter_roundtrip() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (handle, mut incoming_rx) = spawn();
    let mut to_stack = handle.packets.clone();
    let mut from_stack = handle.outbound;
    let mut client = TestClient::new();

    // 消费者：AsyncRead/Write 式 echo（大块收、原样回），收 EOF 即半关
    tokio::spawn(async move {
        while let Some(inc) = incoming_rx.recv().await {
            tokio::spawn(async move {
                let mut stream = inc.accept();
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    match stream.read(&mut buf).await {
                        Ok(0) => break, // FIN
                        Ok(n) => stream.write_all(&buf[..n]).await.unwrap(),
                        Err(_) => break, // RST
                    }
                }
                stream.shutdown().await.unwrap();
            });
        }
    });

    let sock = client.connect(dst(), 40010);
    wait_state(
        &mut client,
        sock,
        tcp::State::Established,
        &to_stack,
        &mut from_stack,
    )
    .await;

    // 大块往返（跨 MSS 分段，验证 poll_read 的 chunk 拼接与残余回队）
    let payload: Vec<u8> = (0..9000u32).map(|i| (i % 251) as u8).collect();
    client.socket(sock).send_slice(&payload).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut got = Vec::new();
    while got.len() < payload.len() {
        assert!(Instant::now() < deadline, "async-io echo 超时");
        client.pump(&to_stack, &mut from_stack).await;
        let socket = client.socket(sock);
        if socket.can_recv() {
            let mut buf = [0u8; 4096];
            let n = socket.recv_slice(&mut buf).unwrap();
            got.extend_from_slice(&buf[..n]);
        }
    }
    assert_eq!(got, payload);

    // 优雅关闭（shutdown → FIN 路径）
    client.socket(sock).close();
    wait_state(
        &mut client,
        sock,
        tcp::State::Closed,
        &to_stack,
        &mut from_stack,
    )
    .await;
}

/// 一次排入多个响应块，分别让 64 KiB 发送缓冲在块边界和块内写满。
/// 末尾的字节必须按原顺序出现在 FIN 前面。
#[tokio::test]
async fn queued_writes_preserve_order_when_send_buffer_fills() {
    use tokio::io::AsyncWriteExt;

    for extra in [0, 3] {
        let (handle, mut incoming) = spawn();
        let mut outbound = handle.outbound;
        let mut client = TestClient::new();
        let sock = client.connect(dst(), 40010);
        let writer = tokio::spawn(async move {
            let mut stream = incoming.recv().await.unwrap().accept();
            // 单线程下连续写入，避免栈在各次写入之间提前排空队列。
            let mut first = vec![0x5a; 64 * 1024];
            first.extend_from_slice(&b"ABC"[..extra]);
            stream.write_all(&first).await.unwrap();
            stream.write_all(b"DEF").await.unwrap();
            stream.write_all(b"GHI").await.unwrap();
            stream.shutdown().await.unwrap();
        });

        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "等待数据与 FIN 超时");
            client.pump(&handle.packets, &mut outbound).await;
            let socket = client.socket(sock);
            while socket.can_recv() {
                let mut buf = [0u8; 4096];
                let n = socket.recv_slice(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
            }
            if socket.state() == tcp::State::CloseWait {
                break;
            }
        }
        writer.await.unwrap();
        assert_eq!(got.len(), 64 * 1024 + extra + 6);
        let (prefix, tail) = got.split_at(64 * 1024);
        assert!(prefix.iter().all(|&b| b == 0x5a));
        assert_eq!(tail, &b"ABCDEFGHI"[3 - extra..]);
    }
}

/// 133 号：当客户端在 SYN 门控期间主动放弃连接（无论是外部 SocketClose 调 `abort_flow`
/// 还是线缆上发来客户端 `RST` 包），`Incoming::cancelled()` 必须立即唤醒消费者中止上游 `preconnect`。
#[tokio::test]
async fn gated_syn_abort_via_external_socket_close_and_client_rst_wakes_cancelled() {
    use smoltcp::phy::ChecksumCapabilities;
    use smoltcp::wire::{Ipv4Packet, TcpControl, TcpPacket, TcpRepr, TcpSeqNumber};

    let (handle, mut incoming) = spawn();
    let aborter = handle.aborter();
    let mut outbound = handle.outbound;
    let mut client = TestClient::new();

    // 1) 场景 A：模拟 Windows SocketClose（RFC 9293 §3.10.4：SYN-SENT 下 close 不发 RST 包，靠 SocketClose 通知）
    let _sock_a = client.connect(dst(), 41001);
    client.pump(&handle.packets, &mut outbound).await;
    let mut inc_a = tokio::time::timeout(Duration::from_secs(1), incoming.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!inc_a.is_cancelled());
    let tuple_a = (inc_a.src, inc_a.dst);
    aborter.abort_flow(tuple_a);
    tokio::time::timeout(Duration::from_millis(500), inc_a.cancelled())
        .await
        .expect("abort_flow 应立即唤醒 Incoming::cancelled");
    assert!(inc_a.is_cancelled());

    // 2) 场景 B：模拟客户端在门控期直接发来裸 RST 包
    let _sock_b = client.connect(dst(), 41002);
    client.pump(&handle.packets, &mut outbound).await;
    let mut inc_b = tokio::time::timeout(Duration::from_secs(1), incoming.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(!inc_b.is_cancelled());

    // 构造客户端 (inc_b.src -> inc_b.dst) 的裸 IPv4 TCP RST 包喂入重组栈
    let (std::net::IpAddr::V4(src_ip), std::net::IpAddr::V4(dst_ip)) =
        (inc_b.src.ip(), inc_b.dst.ip())
    else {
        panic!("expected ipv4");
    };
    let repr = TcpRepr {
        src_port: inc_b.src.port(),
        dst_port: inc_b.dst.port(),
        seq_number: TcpSeqNumber(1),
        ack_number: None,
        window_len: 0,
        window_scale: None,
        max_seg_size: None,
        sack_permitted: false,
        sack_ranges: [None; 3],
        payload: &[],
        control: TcpControl::Rst,
        timestamp: None,
    };
    let mut tcp_buf = vec![0u8; 20];
    repr.emit(
        &mut TcpPacket::new_unchecked(&mut tcp_buf[..]),
        &IpAddress::Ipv4(src_ip),
        &IpAddress::Ipv4(dst_ip),
        &ChecksumCapabilities::default(),
    );
    let mut ip_buf = vec![0u8; 40];
    let mut ip = Ipv4Packet::new_unchecked(&mut ip_buf);
    ip.set_version(4);
    ip.set_header_len(20);
    ip.set_total_len(40);
    ip.set_next_header(smoltcp::wire::IpProtocol::Tcp);
    ip.set_src_addr(src_ip);
    ip.set_dst_addr(dst_ip);
    ip.fill_checksum();
    ip_buf[20..].copy_from_slice(&tcp_buf);

    handle.packets.send(ip_buf).await.unwrap();
    tokio::time::timeout(Duration::from_millis(500), inc_b.cancelled())
        .await
        .expect("门控期收到客户端 RST 应立即唤醒 Incoming::cancelled");
    assert!(inc_b.is_cancelled());
}
