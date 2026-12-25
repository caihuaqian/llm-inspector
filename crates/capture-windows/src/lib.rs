//! Windows 瘦特权捕获前端核心（132 号）。
//!
//! 职责严格对标 `capture-macos` 系统扩展：
//! - 仅负责 WinDivert SOCKET 层首包进程归属、NETWORK 层包分流、用户态 TCP 重组（SYN 门控）与 Named Pipe 逐流字节泵；
//! - 绝不持有 CA 私钥、不跑 TLS 解密、不加载 QuickJS 方言、不写 SQLite；
//! - 主应用暂停、未就绪或异常退出时立即 Fail-Open 透明直放；进程退出即由内核自动关闭 WinDivert 句柄，零残留。
#![cfg(windows)]

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use llm_inspector_capture_core::FdBudget;
use llm_inspector_capture_ipc as ipc;
use llm_inspector_runtime_config::{
    RuntimeConfig, atomic_write, compile_rules, config_path, load, rules::CompiledRule, rules_claim,
};
use llm_inspector_tcp_reassembly::Incoming;
use windivert::address::WinDivertAddress;
use windivert::prelude::*;

#[derive(Clone, Debug)]
pub struct CaptureOptions {
    pub data_dir: PathBuf,
    pub parent_pid: Option<u32>,
    pub max_run_secs: Option<u64>,
}

#[derive(Default)]
struct RuleSnapshot {
    rules: Vec<CompiledRule>,
    config_version: u64,
    agent_pid: u32,
    agent_ready: bool,
    agent_ts_ms: u64,
}

struct SharedState {
    data_dir: PathBuf,
    self_pid: u32,
    parent_pid: Option<u32>,
    budget: FdBudget,
    snapshot: RwLock<RuleSnapshot>,
    active_flows: AtomicUsize,
    pending_flows: AtomicUsize,
    pending_v4: AtomicUsize,
    pending_v6: AtomicUsize,
    claimed: AtomicU64,
    passed: AtomicU64,
    saturated: AtomicU64,
    next_flow_id: AtomicU64,
    stopped: AtomicBool,
    flow_meta: Mutex<HashMap<(SocketAddr, SocketAddr), ClaimedMeta>>,
}

struct ClaimedMeta {
    pid: u32,
    process_path: String,
    _active: ActiveSlot,
    pending: PendingSlot,
}

struct ActiveSlot(Arc<SharedState>);
impl Drop for ActiveSlot {
    fn drop(&mut self) {
        self.0.active_flows.fetch_sub(1, Ordering::Relaxed);
    }
}

struct PendingSlot {
    state: Arc<SharedState>,
    is_ipv6: bool,
}
impl Drop for PendingSlot {
    fn drop(&mut self) {
        self.state.pending_flows.fetch_sub(1, Ordering::Relaxed);
        if self.is_ipv6 {
            self.state.pending_v6.fetch_sub(1, Ordering::Relaxed);
        } else {
            self.state.pending_v4.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn try_inc_under(counter: &AtomicUsize, limit: usize) -> bool {
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < limit).then_some(n + 1)
        })
        .is_ok()
}

impl SharedState {
    fn try_slots(self: &Arc<Self>, is_ipv6: bool) -> Option<(ActiveSlot, PendingSlot)> {
        if !try_inc_under(&self.active_flows, self.budget.max_active_flows) {
            return None;
        }
        let active = ActiveSlot(Arc::clone(self));
        if !try_inc_under(&self.pending_flows, self.budget.max_pending_flows) {
            return None;
        }
        let fam_counter = if is_ipv6 {
            &self.pending_v6
        } else {
            &self.pending_v4
        };
        if !try_inc_under(fam_counter, self.budget.max_pending_per_family) {
            self.pending_flows.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        let pending = PendingSlot {
            state: Arc::clone(self),
            is_ipv6,
        };
        Some((active, pending))
    }

    fn decide_claim(
        self: &Arc<Self>,
        pid: u32,
        is_ipv6: bool,
        proc_cache: &mut ProcessPathCache,
    ) -> Option<ClaimedMeta> {
        if pid == 0 || pid == 4 || pid == self.self_pid || self.parent_pid == Some(pid) {
            return None;
        }
        let path = proc_cache.resolve(pid);
        let guard = self.snapshot.read().ok()?;
        if pid == guard.agent_pid {
            return None;
        }
        let now = now_ms();
        // Fail-Open：宿主未就绪、暂停或心跳超 5s 时绝不接管新连接
        if !guard.agent_ready
            || guard.rules.is_empty()
            || now.saturating_sub(guard.agent_ts_ms) > 5_000
            || self.data_dir.join("agent.paused").exists()
        {
            self.passed.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let Some(path_str) = path.as_deref() else {
            self.passed.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        if !rules_claim(&guard.rules, pid, path_str) {
            self.passed.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        drop(guard);
        let Some((active, pending)) = self.try_slots(is_ipv6) else {
            self.passed.fetch_add(1, Ordering::Relaxed);
            self.saturated.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        self.claimed.fetch_add(1, Ordering::Relaxed);
        Some(ClaimedMeta {
            pid,
            process_path: path_str.to_string(),
            _active: active,
            pending,
        })
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
struct FileStamp {
    modified_ns: u128,
    len: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(FileStamp {
        modified_ns,
        len: meta.len(),
    })
}

fn refresh_state(state: &SharedState, last_stamp: &mut Option<FileStamp>) {
    let cfg_file = config_path(&state.data_dir);
    let cur_stamp = file_stamp(&cfg_file);
    let compiled_update = if *last_stamp != cur_stamp {
        *last_stamp = cur_stamp;
        match load(&cfg_file) {
            Ok(Some(c)) => compile_rules(&c.filters).ok().map(|r| (c.version, r)),
            Ok(None) => Some((0, Vec::new())),
            Err(_) => None,
        }
    } else {
        None
    };

    let health = std::fs::read(state.data_dir.join("agent-status.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());

    if let Ok(mut snap) = state.snapshot.write() {
        if let Some((ver, rules)) = compiled_update {
            snap.config_version = ver;
            snap.rules = rules;
        }
        snap.agent_pid = health.as_ref().and_then(|h| h["pid"].as_u64()).unwrap_or(0) as u32;
        snap.agent_ts_ms = health
            .as_ref()
            .and_then(|h| h["ts_ms"].as_u64())
            .unwrap_or(0);
        snap.agent_ready = health
            .as_ref()
            .is_some_and(|h| h["ready"] == true && h["paused"] != true);
    }

    let payload = serde_json::json!({
        "ts_ms": now_ms(),
        "pid": state.self_pid,
        "claimed": state.claimed.load(Ordering::Relaxed),
        "passed": state.passed.load(Ordering::Relaxed),
        "active": state.active_flows.load(Ordering::Relaxed),
        "pending": state.pending_flows.load(Ordering::Relaxed),
        "max_active": state.budget.max_active_flows,
        "saturated": state.saturated.load(Ordering::Relaxed),
    });
    let _ = atomic_write(
        &state.data_dir.join("capture-status.json"),
        &payload.to_string(),
    );
}

/// 进程完整可执行路径缓存（按 `(pid, creation_time)` 键防 PID 复用串名）。
struct ProcessPathCache {
    entries: HashMap<u32, (u64, Option<String>)>,
}

impl ProcessPathCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    fn resolve(&mut self, pid: u32) -> Option<String> {
        use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
        use windows_sys::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        };
        if self.entries.len() > 4096 {
            self.entries.clear();
        }
        // SAFETY: querying read-only limited process metadata from Win32 kernel.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut create = FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            };
            let mut exit = create;
            let mut kernel = create;
            let mut user = create;
            let ctime = if GetProcessTimes(handle, &mut create, &mut exit, &mut kernel, &mut user) != 0 {
                ((create.dwHighDateTime as u64) << 32) | (create.dwLowDateTime as u64)
            } else {
                0
            };
            if ctime != 0 {
                if let Some((cached_ctime, cached_path)) = self.entries.get(&pid) {
                    if *cached_ctime == ctime {
                        let out = cached_path.clone();
                        CloseHandle(handle);
                        return out;
                    }
                }
            }
            let mut buf = [0u16; 1024];
            let mut size = buf.len() as u32;
            let path = if QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) != 0 {
                Some(String::from_utf16_lossy(&buf[..size as usize]))
            } else {
                None
            };
            CloseHandle(handle);
            if ctime != 0 {
                self.entries.insert(pid, (ctime, path.clone()));
            }
            path
        }
    }
}

fn is_process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject};
    const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
    // SAFETY: opening SYNCHRONIZE handle and non-blocking WaitForSingleObject(0) to check liveness.
    unsafe {
        let h = OpenProcess(SYNCHRONIZE_ACCESS, 0, pid);
        if h.is_null() {
            return false;
        }
        let state = WaitForSingleObject(h, 0);
        CloseHandle(h);
        state != WAIT_OBJECT_0
    }
}

#[derive(Clone, Copy)]
struct ParsedTcp {
    src: SocketAddr,
    dst: SocketAddr,
    syn_only: bool,
}

fn normalize_addr(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), addr.port()),
            None => addr,
        },
        IpAddr::V4(_) => addr,
    }
}

fn parse_ip_tcp(raw: &[u8]) -> Option<ParsedTcp> {
    if raw.is_empty() {
        return None;
    }
    match raw[0] >> 4 {
        4 => {
            if raw.len() < 40 {
                return None;
            }
            let ihl = ((raw[0] & 0x0f) as usize) * 4;
            if raw[9] != 6 || raw.len() < ihl + 20 {
                return None;
            }
            let src_ip = IpAddr::V4(Ipv4Addr::new(raw[12], raw[13], raw[14], raw[15]));
            let dst_ip = IpAddr::V4(Ipv4Addr::new(raw[16], raw[17], raw[18], raw[19]));
            let tcp = &raw[ihl..];
            let src_port = u16::from_be_bytes([tcp[0], tcp[1]]);
            let dst_port = u16::from_be_bytes([tcp[2], tcp[3]]);
            let flags = tcp[13];
            let syn = (flags & 0x02) != 0;
            let ack = (flags & 0x10) != 0;
            Some(ParsedTcp {
                src: SocketAddr::new(src_ip, src_port),
                dst: SocketAddr::new(dst_ip, dst_port),
                syn_only: syn && !ack,
            })
        }
        6 => {
            if raw.len() < 60 || raw[6] != 6 {
                return None;
            }
            let mut s = [0u8; 16];
            let mut d = [0u8; 16];
            s.copy_from_slice(&raw[8..24]);
            d.copy_from_slice(&raw[24..40]);
            let src_ip = IpAddr::V6(Ipv6Addr::from(s));
            let dst_ip = IpAddr::V6(Ipv6Addr::from(d));
            let tcp = &raw[40..];
            let src_port = u16::from_be_bytes([tcp[0], tcp[1]]);
            let dst_port = u16::from_be_bytes([tcp[2], tcp[3]]);
            let flags = tcp[13];
            let syn = (flags & 0x02) != 0;
            let ack = (flags & 0x10) != 0;
            Some(ParsedTcp {
                src: SocketAddr::new(src_ip, src_port),
                dst: SocketAddr::new(dst_ip, dst_port),
                syn_only: syn && !ack,
            })
        }
        _ => None,
    }
}

enum DriverEvent {
    SocketConnect {
        pid: u32,
        src: SocketAddr,
        dst: SocketAddr,
    },
    SocketClose {
        src: SocketAddr,
        dst: SocketAddr,
    },
    NetPacket {
        addr: WinDivertAddress<NetworkLayer>,
        data: Vec<u8>,
        parsed: ParsedTcp,
    },
}

#[derive(Clone, Copy)]
enum FlowVerdict {
    PassThrough { last_seen: Instant },
    Intercept { last_seen: Instant },
}

struct PendingSyn {
    created: Instant,
    packets: Vec<(WinDivertAddress<NetworkLayer>, Vec<u8>)>,
}

pub async fn run(opts: CaptureOptions) -> Result<()> {
    std::fs::create_dir_all(&opts.data_dir)?;
    if let Some(secs) = opts.max_run_secs {
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            eprintln!("[lis-capture-windows] max-run-secs={secs} reached, exiting");
            std::process::exit(0);
        });
    }

    // 校验初始配置可读（空配置合法，保持零接管）
    let _ = load(&config_path(&opts.data_dir)).unwrap_or(Some(RuntimeConfig {
        version: 0,
        filters: vec![],
        unknown: "sample".into(),
        redact: false,
        record_host: String::new(),
        plugins: vec![],
    }));

    let budget = FdBudget::bootstrap_capture();
    let state = Arc::new(SharedState {
        data_dir: opts.data_dir.clone(),
        self_pid: std::process::id(),
        parent_pid: opts.parent_pid,
        budget,
        snapshot: RwLock::new(RuleSnapshot::default()),
        active_flows: AtomicUsize::new(0),
        pending_flows: AtomicUsize::new(0),
        pending_v4: AtomicUsize::new(0),
        pending_v6: AtomicUsize::new(0),
        claimed: AtomicU64::new(0),
        passed: AtomicU64::new(0),
        saturated: AtomicU64::new(0),
        next_flow_id: AtomicU64::new(1),
        stopped: AtomicBool::new(false),
        flow_meta: Mutex::new(HashMap::new()),
    });

    let mut initial_stamp = None;
    refresh_state(&state, &mut initial_stamp);

    // 打开三个 WinDivert 句柄：
    // 1. SOCKET 层 (1041 > 1040)：嗅探新建连接五元组与真实 PID（零竞态）
    // 2. NETWORK 层 (1040)：仅拦出站单播 TCP，且硬件级豁免 22 (SSH) 与 8642 (LIS UI/API)
    // 3. INJECT 层 (1039 < 1040)：低优先级重注入，绝不二次落入 1040
    let sock_filter =
        "tcp and remotePort != 22 and localPort != 22 and remotePort != 8642 and localPort != 8642";
    let net_filter = "outbound and tcp \
        and tcp.DstPort != 22 and tcp.SrcPort != 22 \
        and tcp.DstPort != 8642 and tcp.SrcPort != 8642 \
        and ((ip and ip.DstAddr < 224.0.0.0) or (ipv6 and ipv6.DstAddr < ff00::))";

    let socket_wd = WinDivert::socket(
        sock_filter,
        1041,
        WinDivertFlags::new().set_recv_only().set_sniff(),
    )
    .context("打开 WinDivert SOCKET 句柄失败（需管理员权限且 WinDivert64.sys 同目录）")?;

    let net_wd = WinDivert::network(net_filter, 1040, WinDivertFlags::new())
        .context("打开 WinDivert NETWORK 捕获句柄失败")?;

    let inject_wd = Arc::new(
        WinDivert::network("false", 1039, WinDivertFlags::new().set_send_only())
            .context("打开 WinDivert INJECT 句柄失败")?,
    );

    tracing::info!(
        pid = state.self_pid,
        parent_pid = ?opts.parent_pid,
        data_dir = %opts.data_dir.display(),
        "lis-capture-windows WinDivert 驱动已就绪"
    );

    // 心跳与配置热载 + 父进程存活看门狗
    let watcher_state = Arc::clone(&state);
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let watcher_stop = stop_tx.clone();
    std::thread::Builder::new()
        .name("lis-win-watcher".into())
        .spawn(move || {
            let mut last_stamp = initial_stamp;
            while !watcher_state.stopped.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                if let Some(ppid) = watcher_state.parent_pid {
                    if !is_process_alive(ppid) {
                        tracing::info!(parent_pid = ppid, "主应用进程已退出，捕获前端同步退出");
                        watcher_state.stopped.store(true, Ordering::Relaxed);
                        let _ = watcher_stop.send(true);
                        // 给主循环 300ms 收尾，随后硬退出确保 WinDivert 句柄立即释放
                        std::thread::sleep(Duration::from_millis(300));
                        std::process::exit(0);
                    }
                }
                refresh_state(&watcher_state, &mut last_stamp);
            }
        })?;

    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<DriverEvent>();

    // SOCKET 事件接收线程
    let sock_tx = ev_tx.clone();
    std::thread::Builder::new()
        .name("lis-wd-socket".into())
        .spawn(move || {
            while let Ok(pkt) = socket_wd.recv(None) {
                let src = normalize_addr(SocketAddr::new(
                    pkt.address.local_address(),
                    pkt.address.local_port(),
                ));
                let dst = normalize_addr(SocketAddr::new(
                    pkt.address.remote_address(),
                    pkt.address.remote_port(),
                ));
                if dst.ip().is_multicast() || dst.port() == 0 {
                    continue;
                }
                let ev = match pkt.address.event() {
                    WinDivertEvent::SocketConnect => DriverEvent::SocketConnect {
                        pid: pkt.address.process_id(),
                        src,
                        dst,
                    },
                    WinDivertEvent::SocketClose => DriverEvent::SocketClose { src, dst },
                    _ => continue,
                };
                if sock_tx.send(ev).is_err() {
                    break;
                }
            }
        })?;

    // NETWORK 数据包接收线程
    let net_tx = ev_tx;
    let passthrough_inject = Arc::clone(&inject_wd);
    std::thread::Builder::new()
        .name("lis-wd-network".into())
        .spawn(move || {
            let mut buf = vec![0u8; 65535];
            while let Ok(pkt) = net_wd.recv(Some(&mut buf)) {
                let Some(parsed) = parse_ip_tcp(&pkt.data) else {
                    let _ = passthrough_inject.send(&pkt);
                    continue;
                };
                let raw = pkt.data.into_owned();
                if net_tx
                    .send(DriverEvent::NetPacket {
                        addr: pkt.address,
                        data: raw,
                        parsed,
                    })
                    .is_err()
                {
                    break;
                }
            }
        })?;

    // 启动共享用户态 TCP 重组栈（带 SYN 门控与 SocketClose 取消通道）
    let (stack_handle, mut incoming_rx) = llm_inspector_tcp_reassembly::spawn();
    let stack_aborter = stack_handle.aborter();
    let to_stack = stack_handle.packets;
    let mut from_stack = stack_handle.outbound;

    // 记录每个被接管客户端端点的网卡索引，用于非回环响应包精确反向注入
    let client_if: Arc<Mutex<HashMap<SocketAddr, (u32, u32)>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // 重组栈出包 → WinDivert 低优先级重注入回应用
    let inject_out = Arc::clone(&inject_wd);
    let client_if_out = Arc::clone(&client_if);
    tokio::spawn(async move {
        while let Some(raw) = from_stack.recv().await {
            let Some(parsed) = parse_ip_tcp(&raw) else {
                continue;
            };
            // SAFETY: zero-initialized WinDivertAddress is the standard FFI initialization pattern.
            let mut addr = unsafe { WinDivertAddress::<NetworkLayer>::new() };
            let is_lo = parsed.dst.ip().is_loopback() || parsed.src.ip().is_loopback();
            if is_lo {
                // Windows WFP 回环包恒为 outbound=true
                addr.set_outbound(true);
            } else if let Some(&(if_idx, sub_idx)) =
                client_if_out.lock().unwrap().get(&parsed.dst)
            {
                addr.set_outbound(false);
                addr.set_interface_index(if_idx);
                addr.set_subinterface_index(sub_idx);
            } else {
                addr.set_outbound(true);
            }
            let mut wd_pkt = WinDivertPacket::<NetworkLayer> {
                address: addr,
                data: raw.into(),
            };
            let _ = wd_pkt.recalculate_checksums(Default::default());
            let _ = inject_out.send(&wd_pkt);
        }
    });

    // 消费者：SYN 门控到达 → Named Pipe 连 inspector-runtime → ACCEPTED 才回 SYN-ACK，REJECTED 回 RST
    let consumer_state = Arc::clone(&state);
    let consumer_if = Arc::clone(&client_if);
    tokio::spawn(async move {
        while let Some(inc) = incoming_rx.recv().await {
            let state = Arc::clone(&consumer_state);
            let client_if = Arc::clone(&consumer_if);
            tokio::spawn(async move {
                handle_gated_incoming(inc, state, client_if).await;
            });
        }
    });

    // 主裁决事件循环
    let mut proc_cache = ProcessPathCache::new();
    let mut flows: HashMap<(SocketAddr, SocketAddr), FlowVerdict> = HashMap::new();
    let mut pending_syns: HashMap<(SocketAddr, SocketAddr), PendingSyn> = HashMap::new();
    let mut sweep = tokio::time::interval(Duration::from_millis(20));

    let reinject = |inject: &WinDivert<NetworkLayer>,
                    addr: WinDivertAddress<NetworkLayer>,
                    data: Vec<u8>| {
        let _ = inject.send(&WinDivertPacket::<NetworkLayer> {
            address: addr,
            data: data.into(),
        });
    };

    loop {
        tokio::select! {
            _ = stop_rx.changed() => break,
            _ = tokio::signal::ctrl_c() => break,
            _ = sweep.tick() => {
                let now = Instant::now();
                // 超 30ms 仍未等到 SocketConnect 的罕见孤儿 SYN：Fail-Open 原样放行，绝不卡连接
                let expired: Vec<(SocketAddr, SocketAddr)> = pending_syns
                    .iter()
                    .filter_map(|(&k, v)| (now.duration_since(v.created) >= Duration::from_millis(30)).then_some(k))
                    .collect();
                for tuple in expired {
                    if let Some(p) = pending_syns.remove(&tuple) {
                        flows.insert(tuple, FlowVerdict::PassThrough { last_seen: now });
                        for (a, d) in p.packets {
                            reinject(&inject_wd, a, d);
                        }
                    }
                }
                // 定期清理闲置超 5 分钟的连接状态表项
                if flows.len() > 4096 {
                    flows.retain(|_, v| {
                        let t = match v {
                            FlowVerdict::PassThrough { last_seen } => *last_seen,
                            FlowVerdict::Intercept { last_seen } => *last_seen,
                        };
                        now.duration_since(t) < Duration::from_secs(300)
                    });
                }
            }
            ev = ev_rx.recv() => {
                let Some(ev) = ev else { break };
                let now = Instant::now();
                match ev {
                    DriverEvent::SocketConnect { pid, src, dst } => {
                        let tuple = (src, dst);
                        let reverse = (dst, src);
                        // Windows 11 WFP 在回环连接完成握手（SYN-ACK 注入 / ACK 发出）时会额外派发两笔
                        // `pid == 4`（System 内核）的 ALE 重授权 SocketConnect 事件，五元组分别为
                        // `(dst, src)` 与 `(src, dst)`。若该连接已由首包真实用户进程建表（尤其是
                        // `Intercept`），绝不能被内核重授权事件覆盖为 `PassThrough`，否则后续
                        // ACK / PSH+ACK 会脱出重组栈直击本机监听端口并触发内核 RST。
                        if pid == 0 || pid == 4 {
                            if flows.contains_key(&tuple) || flows.contains_key(&reverse) {
                                continue;
                            }
                            flows.insert(reverse, FlowVerdict::PassThrough { last_seen: now });
                            flows.insert(tuple, FlowVerdict::PassThrough { last_seen: now });
                            if let Some(p) = pending_syns.remove(&tuple) {
                                for (a, d) in p.packets {
                                    reinject(&inject_wd, a, d);
                                }
                            }
                            continue;
                        }

                        // 反向五元组（尤其是 127.0.0.1 回环服务端回包）恒不进重组栈，但绝不覆盖活跃 Intercept
                        if !matches!(flows.get(&reverse), Some(FlowVerdict::Intercept { .. })) {
                            flows.insert(reverse, FlowVerdict::PassThrough { last_seen: now });
                        }

                        if let Some(meta) = state.decide_claim(pid, dst.is_ipv6(), &mut proc_cache) {
                            state.flow_meta.lock().unwrap().insert(tuple, meta);
                            flows.insert(tuple, FlowVerdict::Intercept { last_seen: now });
                            if let Some(p) = pending_syns.remove(&tuple) {
                                for (a, d) in p.packets {
                                    client_if.lock().unwrap().insert(
                                        src,
                                        (a.interface_index(), a.subinterface_index()),
                                    );
                                    let _ = to_stack.try_send(d);
                                }
                            }
                        } else {
                            flows.insert(tuple, FlowVerdict::PassThrough { last_seen: now });
                            if let Some(p) = pending_syns.remove(&tuple) {
                                for (a, d) in p.packets {
                                    reinject(&inject_wd, a, d);
                                }
                            }
                        }
                    }
                    DriverEvent::SocketClose { src, dst } => {
                        let tuple = (src, dst);
                        if let Some(p) = pending_syns.remove(&tuple) {
                            for (a, d) in p.packets {
                                reinject(&inject_wd, a, d);
                            }
                        }
                        // 133 号：若该流仍处于 SYN 门控（例如 Happy Eyeballs 250ms 取消死 IPv6），
                        // 立即通知重组栈唤醒 `Incoming::cancelled()`，同步中止 IPC 与上游 `preconnect`。
                        state.flow_meta.lock().unwrap().remove(&tuple);
                        stack_aborter.abort_flow(tuple);
                    }
                    DriverEvent::NetPacket { addr, data, parsed } => {
                        let tuple = (parsed.src, parsed.dst);
                        if let Some(verdict) = flows.get_mut(&tuple) {
                            match verdict {
                                FlowVerdict::PassThrough { last_seen } => {
                                    *last_seen = now;
                                    reinject(&inject_wd, addr, data);
                                }
                                FlowVerdict::Intercept { last_seen } => {
                                    if parsed.syn_only && now.duration_since(*last_seen) > Duration::from_secs(5) {
                                        // 端口快速复用产生的新一轮连接：清旧表项按新 SYN 走
                                        flows.remove(&tuple);
                                        pending_syns
                                            .entry(tuple)
                                            .or_insert_with(|| PendingSyn {
                                                created: now,
                                                packets: Vec::with_capacity(2),
                                            })
                                            .packets
                                            .push((addr, data));
                                    } else {
                                        *last_seen = now;
                                        client_if.lock().unwrap().insert(
                                            parsed.src,
                                            (addr.interface_index(), addr.subinterface_index()),
                                        );
                                        let _ = to_stack.try_send(data);
                                    }
                                }
                            }
                        } else if parsed.syn_only {
                            // 新出站 SYN 先于 SocketConnect 几百微秒到达：暂存等归属事件
                            let entry = pending_syns.entry(tuple).or_insert_with(|| PendingSyn {
                                created: now,
                                packets: Vec::with_capacity(2),
                            });
                            if entry.packets.len() < 8 {
                                entry.packets.push((addr, data));
                            }
                        } else {
                            // 存量老连接或回环反向回包（非纯 SYN）：无条件直放，零干扰
                            flows.insert(tuple, FlowVerdict::PassThrough { last_seen: now });
                            reinject(&inject_wd, addr, data);
                        }
                    }
                }
            }
        }
    }

    state.stopped.store(true, Ordering::Relaxed);
    let _ = std::fs::remove_file(state.data_dir.join("capture-status.json"));
    Ok(())
}

async fn handle_gated_incoming(
    mut inc: Incoming,
    state: Arc<SharedState>,
    client_if: Arc<Mutex<HashMap<SocketAddr, (u32, u32)>>>,
) {
    let tuple = (inc.src, inc.dst);
    let Some(claimed) = state.flow_meta.lock().unwrap().remove(&tuple) else {
        if !inc.is_cancelled() {
            // 极端竞态无元数据且客户端尚未关闭：Fail-Open 盲透传真实目标
            fallback_direct(inc).await;
        }
        client_if.lock().unwrap().remove(&tuple.0);
        return;
    };

    let ClaimedMeta {
        pid,
        process_path,
        _active,
        pending,
    } = claimed;
    let flow_id = state.next_flow_id.fetch_add(1, Ordering::Relaxed);
    let meta = ipc::FlowOpen {
        flow: flow_id,
        pid,
        process_path: Some(process_path),
        source: inc.src,
        host: inc.dst.ip().to_string(),
        port: inc.dst.port(),
    };

    let handshake = tokio::select! {
        biased;
        _ = inc.cancelled() => {
            // 客户端已在门控期主动关闭本地 socket（如 250ms Happy Eyeballs 放弃慢连接）：
            // 直接退出即可丢弃 Named Pipe 握手流，宿主 receive_connection 同步中止上游 preconnect。
            drop(pending);
            drop(_active);
            client_if.lock().unwrap().remove(&tuple.0);
            return;
        }
        res = async {
            let mut agent = ipc::connect_endpoint(&state.data_dir).await?;
            ipc::open_flow(&mut agent, &meta).await?;
            Ok::<_, std::io::Error>(agent)
        } => res,
    };
    // 门控期结束：立即释放建连配额（已建连流仅继续持有 _active 直至流关闭）
    drop(pending);

    match handshake {
        Ok(mut agent) => {
            // 81 号：inspector-runtime 已对原始目标建好唯一一条上游连接 → 放行 SYN-ACK
            let mut captured = inc.accept();
            let _ = tokio::io::copy_bidirectional(&mut captured, &mut agent).await;
        }
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            // 上游真实拒绝：回 RST 给原应用，保 Happy Eyeballs 自愈
            inc.refuse();
        }
        Err(_) => {
            // IPC 瞬断或宿主正退出：Fail-Open 自连原目标盲透传
            fallback_direct(inc).await;
        }
    }
    drop(_active);
    client_if.lock().unwrap().remove(&tuple.0);
}

async fn fallback_direct(mut inc: Incoming) {
    let dst = inc.dst;
    let connected = tokio::select! {
        biased;
        _ = inc.cancelled() => return,
        res = tokio::net::TcpStream::connect(dst) => res,
    };
    match connected {
        Ok(mut up) => {
            let _ = up.set_nodelay(true);
            let mut captured = inc.accept();
            let _ = tokio::io::copy_bidirectional(&mut captured, &mut up).await;
        }
        Err(_) => inc.refuse(),
    }
}
