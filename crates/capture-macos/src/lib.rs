//! 系统扩展的轻量捕获入口：规则判断、逐流 IPC、失败时原字节直连。
//! TLS、协议解析、插件和存储均运行于用户态 agent。
#![cfg(target_os = "macos")]

mod diagnostics;
pub mod runtime_config;
use llm_inspector_capture_core::{Destination, FdBudget};
use llm_inspector_capture_ipc as ipc;
pub use runtime_config::CliOverrides;
use std::{
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

pub struct LisRuntime {
    rt: tokio::runtime::Runtime,
    data_dir: PathBuf,
    next_id: AtomicU64,
    stopped: Arc<AtomicBool>,
}

/// 111 号 §3.3：异步建连完成回调——彻底替代旧版阻塞 GCD 线程的 `ReadyBoard` + `lis_flow_ready`。
/// `verdict`: 1 = 上游已真实建好（Swift 可调 `tcpFlow.open` + 启动字节泵），
///            0 = 上游建连失败/被拒（Swift 不 `open`，按 `peerReset` 关流保 Happy Eyeballs）。
pub type ReadyCallback =
    Option<unsafe extern "C" fn(ctx: *mut libc::c_void, flow_id: u64, verdict: libc::c_int)>;

/// RAII 一次性回调守卫：无论 Tokio 任务正常返回、提前取消还是极端 panic，
/// 均保证 Swift `CheckedContinuation` 必定且仅被唤醒一次（防悬空泄漏与二次 resume 崩溃）。
struct ReadyResponder {
    cb: ReadyCallback,
    ctx: usize,
    flow_id: u64,
    fail_value: libc::c_int,
}

impl ReadyResponder {
    fn new(cb: ReadyCallback, ctx: *mut libc::c_void) -> Self {
        Self::with_fail_value(cb, ctx, 0)
    }

    fn with_fail_value(
        cb: ReadyCallback,
        ctx: *mut libc::c_void,
        fail_value: libc::c_int,
    ) -> Self {
        Self {
            cb,
            ctx: ctx as usize,
            flow_id: 0,
            fail_value,
        }
    }

    fn set_flow_id(&mut self, id: u64) {
        self.flow_id = id;
    }

    fn take_for_task(&mut self, id: u64) -> Self {
        Self {
            cb: self.cb.take(),
            ctx: self.ctx,
            flow_id: id,
            fail_value: self.fail_value,
        }
    }

    fn complete(&mut self, verdict: libc::c_int) {
        if let Some(f) = self.cb.take() {
            // SAFETY: 调用方（Swift `Unmanaged.passRetained`）保证 `ctx` 在单次回调消费前有效。
            unsafe { f(self.ctx as *mut libc::c_void, self.flow_id, verdict) };
        }
    }
}

impl Drop for ReadyResponder {
    fn drop(&mut self) {
        if let Some(f) = self.cb.take() {
            // SAFETY: 未显式 complete 即析构（如参数错误、运行时停机 abort）时保底回 fail_value 释放 Swift 引用。
            unsafe { f(self.ctx as *mut libc::c_void, self.flow_id, self.fail_value) };
        }
    }
}

impl LisRuntime {
    pub fn start(dir: &Path) -> anyhow::Result<Self> {
        Self::start_with_overrides(dir, Default::default())
    }

    pub fn start_with_overrides(dir: &Path, cli: CliOverrides) -> anyhow::Result<Self> {
        let budget = FdBudget::bootstrap_capture();
        runtime_config::apply_budget(budget);
        runtime_config::ensure_initial(dir, &cli)?;
        let stopped = Arc::new(AtomicBool::new(false));
        runtime_config::spawn_watcher(dir.to_path_buf(), Arc::clone(&stopped));
        diagnostics::start(dir, Arc::clone(&stopped));
        diagnostics::record(
            dir,
            &format!(
                "文件句柄上限 nofile={}/{} max_active_flows={} max_pending={} max_pending_per_family={}",
                budget.nofile_soft,
                budget.nofile_hard,
                budget.max_active_flows,
                budget.max_pending_flows,
                budget.max_pending_per_family,
            ),
        );
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        // Swift 静态链接入口需要显式忽略 SIGPIPE，单流断开不能终止整个扩展。
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        Ok(Self {
            rt,
            data_dir: dir.to_path_buf(),
            next_id: AtomicU64::new(1),
            stopped,
        })
    }

    pub fn attach_flow(
        &self,
        fd: std::os::fd::OwnedFd,
        pid: u32,
        process_path: Option<String>,
        source: SocketAddr,
        destination: Destination,
    ) -> u64 {
        let Some(slot) = runtime_config::try_flow_slot() else {
            return 0;
        };
        let mut responder = ReadyResponder::new(None, std::ptr::null_mut());
        self.attach_flow_with_slot(
            fd,
            pid,
            process_path,
            source,
            destination,
            slot,
            &mut responder,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn attach_flow_with_slot(
        &self,
        fd: std::os::fd::OwnedFd,
        pid: u32,
        process_path: Option<String>,
        source: SocketAddr,
        destination: Destination,
        slot: runtime_config::FlowSlot,
        responder: &mut ReadyResponder,
    ) -> u64 {
        let _guard = self.rt.enter();
        let std_stream: std::os::unix::net::UnixStream = fd.into();
        if std_stream.set_nonblocking(true).is_err() {
            return 0;
        }
        let Ok(mut captured) = tokio::net::UnixStream::from_std(std_stream) else {
            return 0;
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        responder.set_flow_id(id);
        // 移交回调所有权进异步任务（外层 responder 置空，避免同步退出时提前触发 Drop 保底）
        let mut task_responder = responder.take_for_task(id);
        let path = ipc::socket_path(&self.data_dir);
        self.rt.spawn(async move {
            let _slot = slot;
            let meta = ipc::FlowOpen {
                flow: id,
                pid,
                process_path,
                source,
                host: destination.host(),
                port: destination.port(),
            };
            // 81 号 + 111 号：open_flow 的 ACCEPTED 背后是 agent 对 OrigAddr 的真实建连
            // （零人为短超时、零阻塞 GCD 线程——慢连接照等 OS ~75s，完成后异步回调唤醒 Swift）。
            let handshake = async {
                let mut agent = tokio::net::UnixStream::connect(path).await?;
                ipc::open_flow(&mut agent, &meta).await?;
                Ok::<_, std::io::Error>(agent)
            }
            .await;
            match handshake {
                Ok(mut agent) => {
                    // agent 已建好唯一一条上游连接 → 异步通知 Swift 可以 tcpFlow.open 了
                    task_responder.complete(1);
                    // 握手完成后才交付应用字节；已进入 MITM 的连接失败时不重放。
                    let _ = tokio::io::copy_bidirectional(&mut captured, &mut agent).await;
                }
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    // agent 明确回拒（上游建连失败）——不重试、不兜底：
                    // 原应用的这次 connect 就该失败（1:1，Happy Eyeballs 自愈）
                    task_responder.complete(0);
                }
                Err(_) => {
                    // agent 未就绪/握手故障：扩展自连真实目标盲透传（成功才 open）
                    // 1:1：Resolved 直连原地址（绝不 DNS）、无超时
                    let upstream = match &destination {
                        Destination::Resolved(addr) => tokio::net::TcpStream::connect(addr).await,
                        Destination::Hostname(host, port) => {
                            tokio::net::TcpStream::connect((host.as_str(), *port)).await
                        }
                    };
                    match upstream {
                        Ok(mut up) => {
                            task_responder.complete(1);
                            let _ = tokio::io::copy_bidirectional(&mut captured, &mut up).await;
                        }
                        Err(_) => task_responder.complete(0),
                    }
                }
            }
        });
        id
    }

    /// 133 号延迟 `socketpair` 建连管线：
    /// - 建连门控期（`open_flow` 等待上游 TCP SYN-ACK）**0 `socketpair` 分配**，仅占 1 个 UDS fd；
    /// - 握手定论瞬间立即释放 `PendingSlot`；
    /// - 仅当上游真实连通（`ACCEPTED` 或兜底直连成功）时才按需创建 `UnixStream::pair()`，
    ///   通过 `ReadyCallback(ctx, flow_id, pump_fd)` 将 Swift 端 `pump_fd (>= 0)` 移交 `FlowPump`；
    /// - 上游拒绝或失败时回调 `pump_fd = -1`，全程零废 `socketpair` 开销。
    #[allow(clippy::too_many_arguments)]
    fn connect_flow_with_slots(
        &self,
        pid: u32,
        process_path: Option<String>,
        source: SocketAddr,
        destination: Destination,
        active_slot: runtime_config::FlowSlot,
        pending_slot: runtime_config::PendingSlot,
        responder: &mut ReadyResponder,
    ) -> u64 {
        use std::os::fd::IntoRawFd;

        let _guard = self.rt.enter();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        responder.set_flow_id(id);
        let mut task_responder = responder.take_for_task(id);
        let path = ipc::socket_path(&self.data_dir);

        self.rt.spawn(async move {
            let _active = active_slot;
            let mut pending = Some(pending_slot);
            let meta = ipc::FlowOpen {
                flow: id,
                pid,
                process_path,
                source,
                host: destination.host(),
                port: destination.port(),
            };
            let handshake = async {
                let mut agent = tokio::net::UnixStream::connect(path).await?;
                ipc::open_flow(&mut agent, &meta).await?;
                Ok::<_, std::io::Error>(agent)
            }
            .await;

            let open_lazy_pipe = || -> Option<(tokio::net::UnixStream, libc::c_int)> {
                let (captured_std, pump_std) = std::os::unix::net::UnixStream::pair().ok()?;
                captured_std.set_nonblocking(true).ok()?;
                let captured = tokio::net::UnixStream::from_std(captured_std).ok()?;
                Some((captured, pump_std.into_raw_fd()))
            };

            match handshake {
                Ok(mut agent) => {
                    drop(pending.take());
                    let Some((mut captured, pump_fd)) = open_lazy_pipe() else {
                        task_responder.complete(-1);
                        return;
                    };
                    task_responder.complete(pump_fd);
                    let _ = tokio::io::copy_bidirectional(&mut captured, &mut agent).await;
                }
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    drop(pending.take());
                    task_responder.complete(-1);
                }
                Err(_) => {
                    let upstream = match &destination {
                        Destination::Resolved(addr) => tokio::net::TcpStream::connect(addr).await,
                        Destination::Hostname(host, port) => {
                            tokio::net::TcpStream::connect((host.as_str(), *port)).await
                        }
                    };
                    drop(pending.take());
                    match upstream {
                        Ok(mut up) => {
                            let Some((mut captured, pump_fd)) = open_lazy_pipe() else {
                                task_responder.complete(-1);
                                return;
                            };
                            task_responder.complete(pump_fd);
                            let _ = tokio::io::copy_bidirectional(&mut captured, &mut up).await;
                        }
                        Err(_) => task_responder.complete(-1),
                    }
                }
            }
        });
        id
    }

    pub fn stop(self) {
        diagnostics::record(&self.data_dir, "轻量捕获入口停止");
        self.stopped.store(true, Ordering::Relaxed);
        self.rt.shutdown_timeout(Duration::from_secs(2));
    }
}

// ---------- C ABI（Swift 壳调用；错误经返回码，细节看 extension.log） ----------

use std::ffi::{CStr, c_char, c_int};
use std::os::fd::{FromRawFd, OwnedFd};

/// 启动运行时。data_dir 为 UTF-8 路径。成功返回句柄，失败返回 null。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_start(data_dir: *const c_char) -> *mut LisRuntime {
    unsafe { lis_start_ex(data_dir, 0, 0, std::ptr::null()) }
}

/// 带存储策略启动（33 号）。policy：0=sample 1=full 2=off。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_start_ex(
    data_dir: *const c_char,
    policy: c_int,
    redact: c_int,
    record_host: *const c_char,
) -> *mut LisRuntime {
    if data_dir.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(_dir) = (unsafe { CStr::from_ptr(data_dir) }).to_str() else {
        return std::ptr::null_mut();
    };
    let _ = (policy, redact, record_host); // 旧签名兼容壳：参数忽略，全部走 cli_json
    unsafe { lis_start_with_config(data_dir, std::ptr::null()) }
}

/// 53 号：显式 CLI 覆盖启动。cli_json 形如
/// `{"filters":["agy",{"mode":"name","value":"at"}],"unknown":"full"}`——
/// **缺省键 = 未显式给出**（汇聚：显式 > 文件 > 默认；空 filters 拒绝启动）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_start_with_config(
    data_dir: *const c_char,
    cli_json: *const c_char,
) -> *mut LisRuntime {
    if data_dir.is_null() {
        return std::ptr::null_mut();
    }
    let Ok(dir) = (unsafe { CStr::from_ptr(data_dir) }).to_str() else {
        return std::ptr::null_mut();
    };
    #[derive(serde::Deserialize, Default)]
    struct CliJson {
        #[serde(default)]
        filters: Option<Vec<llm_inspector_runtime_config::FilterSpec>>,
        #[serde(default)]
        unknown: Option<String>,
        #[serde(default)]
        redact: Option<bool>,
        #[serde(default)]
        record_host: Option<String>,
    }
    let cli: CliJson = unsafe { cli_json.as_ref() }
        .and_then(|p| unsafe { CStr::from_ptr(p) }.to_str().ok())
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let overrides = CliOverrides {
        filters: cli.filters,
        unknown: cli.unknown,
        redact: cli.redact,
        record_host: cli.record_host,
    };
    // 这里只合并捕获配置；存储策略由用户态 agent 的 watcher 应用。
    match LisRuntime::start_with_overrides(std::path::Path::new(dir), overrides) {
        Ok(rt) => Box::into_raw(Box::new(rt)),
        Err(e) => {
            eprintln!("lis_start_with_config 失败: {e:#}");
            std::ptr::null_mut()
        }
    }
}

/// 接管一条已在 `lis_should_claim` 中预留槽位的 TCP flow。返回 flow id（>0 成功；0 失败）。
///
/// * `fd`：socketpair 一端的所有权（Rust 侧负责 close）
/// * `dst_ip`：目标 IP 字符串（v4/v6）；`dst_host` 非 null 时优先（未解析名）
/// * `on_ready` / `ready_ctx`：111 号纯异步就绪回调（保证必定且仅回调一次，0 线程阻塞）
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_attach_flow(
    rt: *mut LisRuntime,
    fd: c_int,
    pid: u32,
    process_path: *const c_char,
    src_port: u16,
    dst_ip: *const c_char,
    dst_port: u16,
    dst_host: *const c_char,
    on_ready: ReadyCallback,
    ready_ctx: *mut libc::c_void,
) -> u64 {
    let slot = runtime_config::FlowSlot::from_reserved();
    let mut responder = ReadyResponder::new(on_ready, ready_ctx);
    // raw fd → OwnedFd：尽早接管所有权，任何早退分支自动 close(fd)
    let fd: Option<OwnedFd> = (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) });
    let Some(fd) = fd else {
        return 0;
    };
    let Some(rt) = (unsafe { rt.as_ref() }) else {
        return 0;
    };
    // safety：指针由 Swift 传入，生命周期覆盖调用期间
    let process_path = unsafe { process_path.as_ref() }
        .and_then(|p| unsafe { CStr::from_ptr(p) }.to_str().ok())
        .filter(|p| !p.is_empty())
        .map(String::from);
    let dst_host = unsafe { dst_host.as_ref() }
        .and_then(|h| unsafe { CStr::from_ptr(h) }.to_str().ok())
        .filter(|h| !h.is_empty());
    let destination = match dst_host {
        // 数字 IP 归 Resolved——环回腿的 resolve_via（转回原代理）依赖该形态
        // （2026-12-05 16号实测：Hostname("127.0.0.1") 会丢 via 走直连）
        Some(host) => match host.parse::<IpAddr>() {
            Ok(ip) => Destination::Resolved(SocketAddr::new(ip, dst_port)),
            Err(_) => Destination::Hostname(host.to_string(), dst_port),
        },
        None => {
            if dst_ip.is_null() {
                return 0;
            }
            let ip = unsafe { CStr::from_ptr(dst_ip) }
                .to_str()
                .ok()
                .and_then(|s| s.parse::<IpAddr>().ok());
            let Some(ip) = ip else { return 0 };
            Destination::Resolved(SocketAddr::new(ip, dst_port))
        }
    };
    // source 仅作观测记录；扩展拿不到可靠的本地端点时如实填 unspecified
    let source = SocketAddr::new(IpAddr::from([127, 0, 0, 1]), src_port);
    rt.attach_flow_with_slot(
        fd,
        pid,
        process_path,
        source,
        destination,
        slot,
        &mut responder,
    )
}

/// 133 号：接管一条已在 `lis_should_claim_v2` 中预留双级配额的 TCP flow（延迟创建 `socketpair`）。
///
/// * 建连期无需调用方预建 `socketpair`；
/// * `on_ready(ctx, flow_id, pump_fd)`：`pump_fd >= 0` 表示上游已连通并返回分配好的字节泵 fd（所有权移交 Swift 侧 close）；
///   `pump_fd == -1` 表示上游拒绝/不可达（Swift 不 `open`，按 `peerReset` 关流）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_connect_flow(
    rt: *mut LisRuntime,
    pid: u32,
    process_path: *const c_char,
    src_port: u16,
    dst_ip: *const c_char,
    dst_port: u16,
    dst_host: *const c_char,
    is_ipv6: c_int,
    on_ready: ReadyCallback,
    ready_ctx: *mut libc::c_void,
) -> u64 {
    let active_slot = runtime_config::FlowSlot::from_reserved();
    let pending_slot = runtime_config::PendingSlot::from_reserved(is_ipv6 != 0);
    let mut responder = ReadyResponder::with_fail_value(on_ready, ready_ctx, -1);
    let Some(rt) = (unsafe { rt.as_ref() }) else {
        return 0;
    };
    // SAFETY: 指针由 Swift 传入，生命周期覆盖同步 FFI 调用期间。
    let process_path = unsafe { process_path.as_ref() }
        .and_then(|p| unsafe { CStr::from_ptr(p) }.to_str().ok())
        .filter(|p| !p.is_empty())
        .map(String::from);
    let dst_host = unsafe { dst_host.as_ref() }
        .and_then(|h| unsafe { CStr::from_ptr(h) }.to_str().ok())
        .filter(|h| !h.is_empty());
    let destination = match dst_host {
        Some(host) => match host.parse::<IpAddr>() {
            Ok(ip) => Destination::Resolved(SocketAddr::new(ip, dst_port)),
            Err(_) => Destination::Hostname(host.to_string(), dst_port),
        },
        None => {
            if dst_ip.is_null() {
                return 0;
            }
            // SAFETY: 已判非空，Swift 保证 C 字符串有效。
            let ip = unsafe { CStr::from_ptr(dst_ip) }
                .to_str()
                .ok()
                .and_then(|s| s.parse::<IpAddr>().ok());
            let Some(ip) = ip else { return 0 };
            Destination::Resolved(SocketAddr::new(ip, dst_port))
        }
    };
    let source = SocketAddr::new(IpAddr::from([127, 0, 0, 1]), src_port);
    rt.connect_flow_with_slots(
        pid,
        process_path,
        source,
        destination,
        active_slot,
        pending_slot,
        &mut responder,
    )
}

/// 停止并释放句柄。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_stop(rt: *mut LisRuntime) {
    if rt.is_null() {
        return;
    }
    // safety：调用方保证句柄唯一且不再使用（所有权移交回 Rust）
    let boxed = unsafe { Box::from_raw(rt) };
    boxed.stop();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn thin_runtime_needs_no_ca_or_database() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = LisRuntime::start(dir.path()).unwrap();
        assert!(!dir.path().join("ca").exists());
        assert!(!dir.path().join("traces.sqlite").exists());
        runtime.stop();
    }
    #[test]
    fn unavailable_agent_forwards_original_bytes_and_half_close() {
        use std::io::{Read, Write};
        let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dest = upstream.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = upstream.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut body = Vec::new();
            stream.read_to_end(&mut body).unwrap();
            assert_eq!(body, b"original bytes");
            stream.write_all(b"reply").unwrap();
        });
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let runtime = LisRuntime::start(dir.path()).unwrap();
        let (mut app, pipe) = std::os::unix::net::UnixStream::pair().unwrap();
        app.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        assert!(
            runtime.attach_flow(
                pipe.into(),
                42,
                None,
                "127.0.0.1:1".parse().unwrap(),
                Destination::Resolved(dest)
            ) > 0
        );
        app.write_all(b"original bytes").unwrap();
        app.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        app.read_to_end(&mut reply).unwrap();
        assert_eq!(reply, b"reply");
        server.join().unwrap();
        runtime.stop();
    }

    #[test]
    fn async_ready_callback_honors_delayed_open_and_drop_guard() {
        use std::ffi::CString;
        use std::os::fd::IntoRawFd;
        use std::sync::mpsc;

        unsafe extern "C" fn on_ready_cb(
            ctx: *mut libc::c_void,
            flow_id: u64,
            verdict: libc::c_int,
        ) {
            // SAFETY: 测试传入的 Box<mpsc::Sender> 在单次回调时由本函数取回并释放。
            let tx = unsafe { Box::from_raw(ctx as *mut mpsc::Sender<(u64, i32)>) };
            let _ = tx.send((flow_id, verdict));
        }

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock_path = ipc::socket_path(dir.path());
        let uds_listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();

        // 模拟宿主 agent：第 1 条连接回 ACCEPTED 并双向回显，第 2 条连接回 REJECTED（模拟死端口拒绝）
        let fake_agent = std::thread::spawn(move || {
            // 连接 1：读 OPEN_FLOW → 回 ACCEPTED → 验证半关闭收发
            let (s1, _) = uds_listener.accept().unwrap();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let mut ts1 =
                    tokio::net::UnixStream::from_std({
                        s1.set_nonblocking(true).unwrap();
                        s1
                    })
                    .unwrap();
                let meta = ipc::receive_flow(&mut ts1).await.unwrap();
                assert_eq!(meta.port, 8443);
                ipc::write_frame(&mut ts1, ipc::ACCEPTED, &[]).await.unwrap();
                let mut buf = Vec::new();
                tokio::io::AsyncReadExt::read_to_end(&mut ts1, &mut buf)
                    .await
                    .unwrap();
                assert_eq!(buf, b"ping");
                tokio::io::AsyncWriteExt::write_all(&mut ts1, b"pong")
                    .await
                    .unwrap();
            });

            // 连接 2：读 OPEN_FLOW → 回 REJECTED（81 号上游建连失败）
            let (s2, _) = uds_listener.accept().unwrap();
            rt.block_on(async {
                let mut ts2 =
                    tokio::net::UnixStream::from_std({
                        s2.set_nonblocking(true).unwrap();
                        s2
                    })
                    .unwrap();
                let _meta = ipc::receive_flow(&mut ts2).await.unwrap();
                ipc::write_frame(&mut ts2, ipc::REJECTED, b"refused")
                    .await
                    .unwrap();
            });
        });

        let mut runtime = Box::new(LisRuntime::start(dir.path()).unwrap());
        let rt_ptr: *mut LisRuntime = &mut *runtime;
        let ip_c = CString::new("127.0.0.1").unwrap();

        // 1) 宿主回 ACCEPTED：异步回调返回 verdict == 1，且双向字节 + 半关闭完好
        let (mut app1, pipe1) = std::os::unix::net::UnixStream::pair().unwrap();
        app1.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        std::mem::forget(runtime_config::try_flow_slot().unwrap());
        let (tx1, rx1) = mpsc::channel::<(u64, i32)>();
        let ctx1 = Box::into_raw(Box::new(tx1)) as *mut libc::c_void;
        let id1 = unsafe {
            lis_attach_flow(
                rt_ptr,
                pipe1.into_raw_fd(),
                42,
                std::ptr::null(),
                0,
                ip_c.as_ptr(),
                8443,
                std::ptr::null(),
                Some(on_ready_cb),
                ctx1,
            )
        };
        assert!(id1 > 0);
        let (cb_id1, verdict1) = rx1.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(cb_id1, id1);
        assert_eq!(verdict1, 1, "ACCEPTED 应异步回调 verdict=1 允许 open");
        {
            use std::io::{Read, Write};
            app1.write_all(b"ping").unwrap();
            app1.shutdown(std::net::Shutdown::Write).unwrap();
            let mut resp = Vec::new();
            app1.read_to_end(&mut resp).unwrap();
            assert_eq!(resp, b"pong");
        }

        // 2) 宿主回 REJECTED（Happy Eyeballs / 延迟 open 场景）：异步回调返回 verdict == 0
        let (_app2, pipe2) = std::os::unix::net::UnixStream::pair().unwrap();
        std::mem::forget(runtime_config::try_flow_slot().unwrap());
        let (tx2, rx2) = mpsc::channel::<(u64, i32)>();
        let ctx2 = Box::into_raw(Box::new(tx2)) as *mut libc::c_void;
        let id2 = unsafe {
            lis_attach_flow(
                rt_ptr,
                pipe2.into_raw_fd(),
                42,
                std::ptr::null(),
                0,
                ip_c.as_ptr(),
                9999,
                std::ptr::null(),
                Some(on_ready_cb),
                ctx2,
            )
        };
        assert!(id2 > 0);
        let (cb_id2, verdict2) = rx2.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(cb_id2, id2);
        assert_eq!(verdict2, 0, "REJECTED 应异步回调 verdict=0 不 open 直返 peerReset");

        // 3) 异常早退（null runtime）：Drop 守卫仍必须触发一次 verdict == 0 防 Swift 悬空泄漏
        let (_app3, pipe3) = std::os::unix::net::UnixStream::pair().unwrap();
        std::mem::forget(runtime_config::try_flow_slot().unwrap());
        let (tx3, rx3) = mpsc::channel::<(u64, i32)>();
        let ctx3 = Box::into_raw(Box::new(tx3)) as *mut libc::c_void;
        let id3 = unsafe {
            lis_attach_flow(
                std::ptr::null_mut(),
                pipe3.into_raw_fd(),
                42,
                std::ptr::null(),
                0,
                ip_c.as_ptr(),
                9999,
                std::ptr::null(),
                Some(on_ready_cb),
                ctx3,
            )
        };
        assert_eq!(id3, 0);
        let (_cb_id3, verdict3) = rx3.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(verdict3, 0, "早退分支 Drop 守卫必须保底回调 verdict=0");

        fake_agent.join().unwrap();
        (*runtime).stop();
    }

    #[test]
    fn lazy_connect_flow_allocates_pipe_only_after_accepted_and_returns_neg1_on_reject() {
        use std::ffi::CString;
        use std::os::fd::FromRawFd;
        use std::sync::mpsc;

        unsafe extern "C" fn on_connect_cb(
            ctx: *mut libc::c_void,
            flow_id: u64,
            pump_fd: libc::c_int,
        ) {
            // SAFETY: 测试传入的 Box<mpsc::Sender> 在单次回调时由本函数取回并释放。
            let tx = unsafe { Box::from_raw(ctx as *mut mpsc::Sender<(u64, i32)>) };
            let _ = tx.send((flow_id, pump_fd));
        }

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let sock_path = ipc::socket_path(dir.path());
        let uds_listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();

        let fake_agent = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();

            // 1) ACCEPTED
            let (s1, _) = uds_listener.accept().unwrap();
            rt.block_on(async {
                s1.set_nonblocking(true).unwrap();
                let mut ts1 = tokio::net::UnixStream::from_std(s1).unwrap();
                let meta = ipc::receive_flow(&mut ts1).await.unwrap();
                assert_eq!(meta.port, 8443);
                ipc::write_frame(&mut ts1, ipc::ACCEPTED, &[]).await.unwrap();
                let mut buf = Vec::new();
                tokio::io::AsyncReadExt::read_to_end(&mut ts1, &mut buf)
                    .await
                    .unwrap();
                assert_eq!(buf, b"lazy-hello");
                tokio::io::AsyncWriteExt::write_all(&mut ts1, b"lazy-world")
                    .await
                    .unwrap();
            });

            // 2) REJECTED（死 IPv6 / 拒绝端口：不建任何 socketpair，回调 pump_fd = -1）
            let (s2, _) = uds_listener.accept().unwrap();
            rt.block_on(async {
                s2.set_nonblocking(true).unwrap();
                let mut ts2 = tokio::net::UnixStream::from_std(s2).unwrap();
                let _meta = ipc::receive_flow(&mut ts2).await.unwrap();
                ipc::write_frame(&mut ts2, ipc::REJECTED, b"timed out")
                    .await
                    .unwrap();
            });
        });

        let mut runtime = Box::new(LisRuntime::start(dir.path()).unwrap());
        let rt_ptr: *mut LisRuntime = &mut *runtime;
        let ip_c = CString::new("127.0.0.1").unwrap();

        // 1) ACCEPTED：回调拿到有效 pump_fd (>= 0)，pending 立即归零，双向半关闭收发完好
        let (a1, p1) = runtime_config::try_flow_and_pending_slots(false).unwrap();
        std::mem::forget(a1);
        std::mem::forget(p1);
        let (tx1, rx1) = mpsc::channel::<(u64, i32)>();
        let ctx1 = Box::into_raw(Box::new(tx1)) as *mut libc::c_void;
        let id1 = unsafe {
            lis_connect_flow(
                rt_ptr,
                42,
                std::ptr::null(),
                0,
                ip_c.as_ptr(),
                8443,
                std::ptr::null(),
                0,
                Some(on_connect_cb),
                ctx1,
            )
        };
        assert!(id1 > 0);
        let (cb_id1, pump_fd1) = rx1.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(cb_id1, id1);
        assert!(pump_fd1 >= 0, "ACCEPTED 应返回按需创建的有效 pump_fd");
        assert_eq!(
            runtime_config::pending_flows(),
            0,
            "握手完成后建连期 pending 槽位必须立即释放"
        );
        {
            use std::io::{Read, Write};
            // SAFETY: `pump_fd1` 由 `lis_connect_flow` 移交所有权给回调消费方（模拟 Swift FlowPump）。
            let mut pump = unsafe { std::os::unix::net::UnixStream::from_raw_fd(pump_fd1) };
            pump.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            pump.write_all(b"lazy-hello").unwrap();
            pump.shutdown(std::net::Shutdown::Write).unwrap();
            let mut resp = Vec::new();
            pump.read_to_end(&mut resp).unwrap();
            assert_eq!(resp, b"lazy-world");
        }

        // 2) REJECTED：零 socketpair 分配，回调返回 -1，pending 与 active 均归零
        let (a2, p2) = runtime_config::try_flow_and_pending_slots(true).unwrap();
        std::mem::forget(a2);
        std::mem::forget(p2);
        let (tx2, rx2) = mpsc::channel::<(u64, i32)>();
        let ctx2 = Box::into_raw(Box::new(tx2)) as *mut libc::c_void;
        let id2 = unsafe {
            lis_connect_flow(
                rt_ptr,
                42,
                std::ptr::null(),
                0,
                ip_c.as_ptr(),
                9999,
                std::ptr::null(),
                1,
                Some(on_connect_cb),
                ctx2,
            )
        };
        assert!(id2 > 0);
        let (cb_id2, pump_fd2) = rx2.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(cb_id2, id2);
        assert_eq!(pump_fd2, -1, "REJECTED 应返回 -1 且不分配 socketpair");
        assert_eq!(runtime_config::pending_v6_flows(), 0);

        // 3) 异常早退（null runtime）：Drop 保底回调 -1
        let (a3, p3) = runtime_config::try_flow_and_pending_slots(false).unwrap();
        std::mem::forget(a3);
        std::mem::forget(p3);
        let (tx3, rx3) = mpsc::channel::<(u64, i32)>();
        let ctx3 = Box::into_raw(Box::new(tx3)) as *mut libc::c_void;
        let id3 = unsafe {
            lis_connect_flow(
                std::ptr::null_mut(),
                42,
                std::ptr::null(),
                0,
                ip_c.as_ptr(),
                9999,
                std::ptr::null(),
                0,
                Some(on_connect_cb),
                ctx3,
            )
        };
        assert_eq!(id3, 0);
        let (_cb_id3, pump_fd3) = rx3.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(pump_fd3, -1);

        fake_agent.join().unwrap();
        (*runtime).stop();
    }
}
