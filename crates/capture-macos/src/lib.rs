//! B2 产品后端：内嵌进系统扩展进程的 Rust staticlib（15 号）。
//!
//! 架构（A01 单进程模型）：System Extension 进程 = Swift 壳（生命周期 +
//! NEAppProxyFlow 字节泵）+ 本 staticlib（完整管道：三分支路由 → MITM →
//! 转发 → 观测 → trace-store）。**无 IPC 数据面**（B2 定案，docs/05 §〇）。
//!
//! Swift 壳经 C ABI 调用（见 `macos-app/`）：
//! - `lis_start` / `lis_stop`：进程内管道启停（tokio runtime + CA + store）
//! - `lis_attach_flow`：每条被拦截的 TCP flow——Swift 侧 socketpair 的一端
//!   fd 交给 Rust，包装成 `CapturedConnection` 后跑 `handle_captured`
//! - 过滤决策（进程匹配）留在 Swift 侧 `InterceptConf`（经
//!   providerConfiguration 下发，与扩展生命周期一致）

pub mod runtime_config;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use llm_inspector_capture_core::{CapturedConnection, CapturedStream, ConnectionId, Destination, ProcessIdentity};
use llm_inspector_transport::entry::{handle_captured, PipelineCtx};

/// 进程内运行时（Swift 持有不透明指针）。
/// 36 号：把 panic 信息落到 extension.log（系统扩展无 stderr 可见）
static LOG_PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

static STARTED_AT_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// exit(0) 遗言（36 号补盲）：0.20/0.21 的死亡是 launchd EXITED code=0——
/// panic hook / 循环验尸 / stopProxy 全都不覆盖这条路径。atexit 回调记录
/// 退出时刻 + 存活时长，给"谁在调 exit"的定案留时间锚点。
/// 注：atexit 环境下避免复杂分配——这里用最简文件写（最坏丢遗言，无副作用）。
fn install_exit_epitaph() {
    let started = *STARTED_AT_MS.get_or_init(now_secs) as u64;
    unsafe {
        libc::atexit(exit_epitaph);
    }
    extern "C" fn exit_epitaph() {
        let path = match LOG_PATH.get() {
            Some(p) => p.clone(),
            None => return,
        };
        let alive = now_secs().saturating_sub(*STARTED_AT_MS.get_or_init(now_secs));
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            use std::io::Write;
            let _ = writeln!(
                f,
                "[DEATH-DIAG] atexit：进程退出（exit() 被调用）存活={}s 若非正常停用即为死因线索",
                alive
            );
        }
    }
    let _ = started;
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 36 号：心跳——写时间戳到 extension.log（观察者循环每 30 秒调一次；
/// 如果 extension.log 里心跳断了，就能精确定位死亡时刻）。
/// 补盲（2026-12-05）：心跳带 flow claim 计数——NE 给不给流一眼可见。
/// 53 号：计数随接管判定进 Rust（dlsym 回读 Swift 符号的方案已废——dead-strip）。
pub fn heartbeat(data_dir: &std::path::Path) {
    use std::io::Write;
    let log = data_dir.join("extension.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
        let rss = get_rss_kb();
        let (acc, rej) = runtime_config::claim_stats();
        let _ = writeln!(
            f,
            "[HEARTBEAT] ts={} rss={}KB flows(acc/rej)={}/{}",
            now_secs(), rss, acc, rej
        );
    }
}

#[cfg(target_os = "macos")]
fn get_rss_kb() -> u64 {
    // mach_task_basic_info 拿 RSS
    unsafe {
        let mut info: libc::mach_task_basic_info_data_t = std::mem::zeroed();
        let mut count = (std::mem::size_of::<libc::mach_task_basic_info_data_t>()
            / std::mem::size_of::<libc::natural_t>()) as libc::mach_msg_type_number_t;
        let kr = libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO,
            &mut info as *mut _ as libc::task_info_t,
            &mut count,
        );
        if kr == libc::KERN_SUCCESS {
            info.resident_size / 1024
        } else {
            0
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn get_rss_kb() -> u64 {
    0
}

fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = format!(
            "[DEATH-DIAG] Rust panic: {} at {}",
            info,
            info.location().map(|l| l.to_string()).unwrap_or_default()
        );
        eprintln!("{msg}");
        if let Some(path) = LOG_PATH.get() {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{msg}");
            }
        }
        default(info);
    }));
}

/// 53 号：显式 CLI 覆盖（Swift 只转发显式参数——缺省键不出现，
/// 汇聚优先序在 runtime_config::ensure_initial：显式 > 文件 > 默认）。
pub use crate::runtime_config::CliOverrides;

pub struct LisRuntime {
    rt: tokio::runtime::Runtime,
    ctx: Arc<PipelineCtx>,
    next_id: std::sync::atomic::AtomicU64,
}

impl LisRuntime {
    /// 组装完整管道。data_dir：traces.jsonl / traces.sqlite / blobs 的根目录。
    pub fn start(data_dir: &std::path::Path) -> anyhow::Result<Self> {
        Self::start_with(data_dir, llm_inspector_trace_store::StoreConfig::default())
    }

    /// 带存储策略（33 号：unknown full/off + redact + record_host）。
    /// `boot`：48 号启动参数（文件缺失时的初始运行配置）。
    pub fn start_with(
        data_dir: &std::path::Path,
        cfg: llm_inspector_trace_store::StoreConfig,
    ) -> anyhow::Result<Self> {
        // 测试路径：无 CLI 覆盖（红线由 ensure_initial 执行——临时目录需预置配置）
        Self::start_with_overrides(data_dir, cfg, CliOverrides::default())
    }

    pub fn start_with_overrides(
        data_dir: &std::path::Path,
        cfg: llm_inspector_trace_store::StoreConfig,
        cli: CliOverrides,
    ) -> anyhow::Result<Self> {
        // 先建 runtime（observer 的 tokio::spawn 需要 reactor 上下文）
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let _guard = rt.enter();
        // 系统扩展无 TTY；日志到文件（Swift 侧 os_log 另行兜底）
        let log_path = data_dir.join("extension.log");
        if let Some(parent) = log_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("debug")),
            )
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(file))
            .try_init(); // 进程内可能重复 start（测试）——忽略二次安装

        let store = llm_inspector_tls_mitm::CaStore::new(data_dir.join("ca"));
        let material = store.load_at()?;
        let authority = Arc::new(llm_inspector_tls_mitm::DynamicCertAuthority::new(
            material,
            llm_inspector_tls_mitm::CLIENT_ALPN,
        ));

        let sqlite = llm_inspector_trace_store::Store::open_with(data_dir, cfg)?;
        let jsonl = data_dir.join("traces.jsonl");
        // 46 号：容量 8k（突发并发缓冲垫）；字节配额已删（流式+落盘接管内存）
        let (rx, obs) = llm_inspector_transport::observe::ObsSink::new(8 * 1024);
        let registry = llm_inspector_dialect_js::Registry::load_dir(&data_dir.join("dialects"));
        // 39 号 v4：apiVersion>=4 的方言各起一个引擎实例（单引擎线程多会话）
        // 48 号：dispatcher 装进共享 RwLock——watcher 热重载、观察者持用
        let v4_dialects: Vec<llm_inspector_transport::observe::V4Dialect> = registry
            .v4_sources()
            .into_iter()
            .map(|(meta, source)| {
                llm_inspector_transport::observe::V4Dialect::start(meta, &source)
                    .expect("v4 引擎启动失败")
            })
            .collect();
        tracing::info!(count = v4_dialects.len(), "v4 方言引擎就绪");
        let dispatcher = if v4_dialects.is_empty() {
            None
        } else {
            Some(std::sync::Arc::new(std::sync::RwLock::new(
                llm_inspector_transport::observe::V4Dispatcher::new(v4_dialects),
            )))
        };
        llm_inspector_transport::observe::spawn_observer_with_store(
            rx,
            Some(&jsonl),
            sqlite.clone(),
            dispatcher.clone(),
        )?;

        // 48/53 号：运行时配置——启动收敛（显式>文件>默认；红线：空 filters 拒绝启动）
        // + 2s watcher 热应用（接管判定/观测闸/策略/插件）
        match runtime_config::ensure_initial(data_dir, &cli) {
            Ok(merged) => {
                let shared_filters =
                    std::sync::Arc::new(runtime_config::SharedState::new(&merged.filters));
                runtime_config::install_shared_filters(std::sync::Arc::clone(&shared_filters));
                // 策略启动即生效（不等 watcher 首轮）
                sqlite.set_samples_cfg(crate::runtime_config::ConfigPolicyExt::samples_cfg(&merged));
                runtime_config::spawn_watcher(
                    data_dir.to_path_buf(),
                    shared_filters,
                    sqlite,
                    dispatcher,
                );
            }
            Err(e) => {
                tracing::error!(error = %e, "运行时配置初始化失败（红线/坏规则）——拒绝启动");
                anyhow::bail!("运行时配置初始化失败: {e:#}");
            }
        }

        let ctx = Arc::new(PipelineCtx {
            authority,
            factory: llm_inspector_transport::forward::UpstreamFactory::new()?,
            obs,
            ws_connector: None,
            // 52 号：观测闸——与接管判定同一函数（规则移除后已接管连接仅转发）
            obs_gate: Some(std::sync::Arc::new(
                runtime_config::should_observe_public,
            )),
        });

        // 46 号：观测体溢写目录（显式指定 + 写探针——评审#2，避开 sysext $TMPDIR）
        if let Err(e) = llm_inspector_transport::observe::spool::set_spool_dir(data_dir.join("tmp")) {
            tracing::warn!(error = %e, "溢写目录探针失败（回退 $TMPDIR）");
        }
        LOG_PATH.get_or_init(|| data_dir.join("extension.log"));
        STARTED_AT_MS.get_or_init(now_secs);
        // SIGPIPE 必须忽略（2026-12-05 lldb 定案）：Rust staticlib 链进 Swift 壳
        // 不会装 Rust runtime 的信号默认——写已关闭 socket（agent 的 1081 CONNECT
        // 腿快速开关连接）直接 SIGPIPE 终止进程，0.20~0.25 的全部"静默死亡"即此。
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        install_exit_epitaph();
        install_panic_hook();
        // 36 号：心跳线程（30 秒一次，RSS + 时间戳——死亡时刻精确定位）
        {
            let dir = data_dir.to_path_buf();
            std::thread::Builder::new()
                .name("lis-heartbeat".into())
                .spawn(move || loop {
                    std::thread::sleep(std::time::Duration::from_secs(30));
                    heartbeat(&dir);
                })
                .ok();
        }
        tracing::info!(dir = %data_dir.display(), "LIS 管道已启动（扩展进程内）");
        drop(_guard);
        Ok(LisRuntime {
            rt,
            ctx,
            next_id: std::sync::atomic::AtomicU64::new(1),
        })
    }

    /// 接管一条 flow：fd 是 Swift 侧 socketpair 的一端（AF_UNIX/SOCK_STREAM）。
    /// 返回 flow id（供日志对账）。
    pub fn attach_flow(
        &self,
        fd: std::os::fd::OwnedFd,
        pid: u32,
        process_path: Option<String>,
        source: SocketAddr,
        destination: Destination,
    ) -> u64 {
        // from_std/spawn 均需 reactor 上下文（调用方可能是任意线程）
        let _rt_guard = self.rt.enter();
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // OwnedFd → 非阻塞 → tokio（所有权移交）。socketpair 端默认阻塞，
        // tokio 拒绝注册阻塞 fd（tokio#7172）——Swift 侧无需预设，这里统一设置
        let std_stream: std::os::unix::net::UnixStream = fd.into();
        if std_stream.set_nonblocking(true).is_err() {
            return 0;
        }
        let Ok(stream) = tokio::net::UnixStream::from_std(std_stream) else {
            return 0;
        };
        let conn = CapturedConnection {
            id: ConnectionId(id),
            process: Some(ProcessIdentity {
                pid,
                // name 用完整路径（spike 同款语义：contains 匹配 + 展示），
                // store 的 process_name 列读的就是它
                name: process_path.clone(),
                executable: process_path.map(std::path::PathBuf::from),
            }),
            source,
            destination,
            stream: CapturedStream::new(stream),
        };
        let ctx = Arc::clone(&self.ctx);
        self.rt.spawn(async move {
            handle_captured(conn, ctx).await;
        });
        id
    }

    /// 停止：runtime drop 等待任务排空。
    pub fn stop(self) {
        // 给在途 flow 一点排空时间（诚实收尾，不强杀）
        self.rt.shutdown_timeout(std::time::Duration::from_secs(2));
    }
}

// ---------- C ABI（Swift 壳调用；错误经返回码，细节看 extension.log） ----------

use std::ffi::{c_char, c_int, CStr};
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
    let Ok(dir) = CStr::from_ptr(data_dir).to_str() else {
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
    let Ok(dir) = CStr::from_ptr(data_dir).to_str() else {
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
    let cli: CliJson = cli_json
        .as_ref()
        .and_then(|p| unsafe { CStr::from_ptr(p) }.to_str().ok())
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let overrides = CliOverrides {
        filters: cli.filters,
        unknown: cli.unknown,
        redact: cli.redact,
        record_host: cli.record_host,
    };
    // StoreConfig 的策略由合并后的 RuntimeConfig 即刻下发（set_samples_cfg）
    match LisRuntime::start_with_overrides(
        std::path::Path::new(dir),
        llm_inspector_trace_store::StoreConfig::default(),
        overrides,
    ) {
        Ok(rt) => Box::into_raw(Box::new(rt)),
        Err(e) => {
            eprintln!("lis_start_with_config 失败: {e:#}");
            std::ptr::null_mut()
        }
    }
}

/// 接管一条 TCP flow。返回 flow id（>0 成功；0 失败）。
///
/// * `fd`：socketpair 一端的所有权（Rust 侧负责 close）
/// * `dst_ip`：目标 IP 字符串（v4/v6）；`dst_host` 非 null 时优先（未解析名）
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
) -> u64 {
    let Some(rt) = rt.as_ref() else { return 0 };
    // raw fd → OwnedFd：所有权移交 Rust（Swift 侧此后不得使用该 fd）
    let fd: OwnedFd = unsafe { OwnedFd::from_raw_fd(fd) };
    // safety：指针由 Swift 传入，生命周期覆盖调用期间
    let process_path = process_path
        .as_ref()
        .and_then(|p| unsafe { CStr::from_ptr(p) }.to_str().ok())
        .map(String::from);
    let dst_host = dst_host
        .as_ref()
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
    rt.attach_flow(fd, pid, process_path, source, destination)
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
    fn runtime_boots_with_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        // CA 未初始化时应失败（诚实报告）——先 init
        let ca = llm_inspector_tls_mitm::CaStore::new(dir.path().join("ca")).init_at();
        assert!(ca.is_ok(), "CA init 失败");
        // 53 号红线：预置运行配置（空 filters 拒绝启动）
        write_test_config(dir.path());
        let rt = LisRuntime::start(dir.path());
        assert!(rt.is_ok(), "管道启动: {:?}", rt.err());
    }

    /// 测试辅助：给临时目录预置一份合法运行配置。
    fn write_test_config(dir: &std::path::Path) {
        let cfg = llm_inspector_runtime_config::RuntimeConfig {
            version: 1,
            filters: vec![llm_inspector_runtime_config::FilterSpec::Str("test".into())],
            unknown: "sample".into(),
            redact: false,
            record_host: String::new(),
            plugins: vec![],
        };
        std::fs::write(
            dir.join("runtime-config.json"),
            serde_json::to_string(&cfg).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn attach_flow_over_socketpair_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let _ = llm_inspector_tls_mitm::CaStore::new(dir.path().join("ca")).init_at();
        write_test_config(dir.path());
        let rt = LisRuntime::start(dir.path()).unwrap();
        let rt = &rt;

        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let fd = b.into();
        let id = rt.attach_flow(
            fd,
            42,
            Some("/usr/bin/curl".into()),
            "127.0.0.1:1081".parse().unwrap(),
            Destination::Hostname("api.anthropic.com".into(), 443),
        );
        assert!(id > 0);
        // 管道应开始读 a 端（CONNECT/ClientHello peek）——写入明文 HTTP 应有响应或至少不崩
        use std::io::Write;
        let mut a = a;
        let _ = a.write_all(b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
