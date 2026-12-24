//! 用户态观测总装运行时宿主：把 TLS MITM、协议解析、JS 方言插件和 SQLite 存储装配起来，
//! 驱动系统扩展交进来的捕获连接进入观测管线。它自己不解析字节、不转换事件——
//! 转发与采样在 `transport::entry` / `transport::forward`，归约与落库在 `transport::observe`。
//! 这里的 "runtime" 指的是 LIS 自己的宿主，不是被观测的 AI Agent。
//!
//! 磁盘上的 `agent-flow.sock` / `agent-status.json` / `agent.lock` / `agent.log` / `agent.paused`
//! 文件名保留 `agent-` 前缀以兼容已签名安装的 macOS SystemExtension（capture-macos /
//! capture-ipc）——改名就得重编、重签、重批系统扩展。只改代码模块名，磁盘协议不动（105 号）。
mod logging;
pub mod runtime_config;
use llm_inspector_capture_core::{
    CapturedConnection, CapturedStream, ConnectionId, Destination, ProcessIdentity,
};
use llm_inspector_capture_ipc as ipc;
use llm_inspector_trace_store::{Store, StoreConfig, remote::StoreEndpoint};
use llm_inspector_transport::{
    entry::{PipelineCtx, handle_captured},
    observe,
};
use runtime_config::ConfigPolicyExt;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

/// 同进程宿主持有的观测核心；不创建后台子进程。
static NEXT_FLOW_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
pub struct AlreadyRunning(pub PathBuf);
impl std::fmt::Display for AlreadyRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "观测核心已在运行：{}", self.0.display())
    }
}
impl std::error::Error for AlreadyRunning {}

pub struct RuntimeHandle {
    control: Arc<Control>,
    stop: tokio::sync::watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct RuntimeStatus {
    pub pid: u32,
    pub ready: bool,
    pub paused: bool,
    pub running: bool,
}

struct Control {
    dir: PathBuf,
    ready: AtomicBool,
    write: std::sync::Mutex<()>,
}

impl Control {
    fn publish(&self) {
        let _guard = self.write.lock().unwrap_or_else(|e| e.into_inner());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|t| t.as_millis() as u64)
            .unwrap_or(0);
        let payload = serde_json::json!({"pid":std::process::id(),"ready":self.ready.load(Ordering::Relaxed),
            "paused":self.dir.join("agent.paused").exists(),"ts_ms":now});
        let _ = llm_inspector_runtime_config::atomic_write(
            &self.dir.join("agent-status.json"),
            &payload.to_string(),
        );
    }
}

impl RuntimeHandle {
    pub async fn start(
        data_dir: &Path,
        cli: &runtime_config::CliOverrides,
    ) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(data_dir.join("agent.lock"))?;
        // 获取独占锁后才允许改配置、清理自有端点；开发 CLI 同样遵守。
        if !try_lock_exclusive(&lock) {
            return Err(AlreadyRunning(data_dir.to_path_buf()).into());
        }
        let log = logging::RollingFile::new(data_dir.join("agent.log"), 50 * 1024 * 1024, 3);
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                    "info,h2=warn,rustls=warn,hyper=warn,hyper_util=warn".into()
                }),
            )
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(log))
            .try_init();
        let budget = llm_inspector_capture_core::FdBudget::bootstrap_runtime();
        let max_runtime_flows = budget.max_active_flows;
        tracing::info!(
            nofile_soft = budget.nofile_soft,
            nofile_hard = budget.nofile_hard,
            max_runtime_flows,
            "宿主进程 FdBudget 已就绪"
        );
        let mut resources = AgentResources {
            lock: Some(lock),
            socket: ipc::socket_path(data_dir),
            status: data_dir.join("agent-status.json"),
            store: None,
            tasks: Vec::new(),
        };
        let _ = std::fs::remove_file(data_dir.join("agent-status.json"));
        let cfg = runtime_config::ensure_initial(data_dir, cli)?;
        let shared = Arc::new(runtime_config::SharedState::new(&cfg.filters));
        let ca_store = llm_inspector_tls_mitm::CaStore::new(data_dir.join("ca"));
        let material = ca_store.load_or_init()?;
        // 126 号：若用户在设置页开启了 Node/Electron 证书环境注入，每次启动自动维持 launchctl 会话变量
        let ca_prefs = llm_inspector_tls_mitm::trust::load_prefs(data_dir);
        if ca_prefs.inject_node_ca {
            if let Err(e) = llm_inspector_tls_mitm::trust::sync_node_ca_env(&ca_store.ca_pem(), true) {
                tracing::warn!(error = %e, "启动同步 NODE_EXTRA_CA_CERTS 失败");
            }
        }
        let store = StoreEndpoint::Local(Store::open_with(data_dir, StoreConfig::default())?);
        store.set_samples_cfg(cfg.samples_cfg());
        observe::spool::set_spool_dir(data_dir.join("tmp"))?;
        // 107 号：协议分流只认 routes.json。方言引擎按表按需启动——被启用的方言路由
        // 引用到的脚本才起 QuickJS；启停开关就是路由上的 enabled，不再看 cfg.plugins
        let routes = llm_inspector_transport::routing::load(data_dir)?;
        let shared_routes = llm_inspector_transport::routing::shared_routes(routes.clone());
        let dispatcher = llm_inspector_transport::routing::empty_dispatcher();
        let sources = llm_inspector_dialect_js::scan_dialects_dir(&data_dir.join("dialects"));
        llm_inspector_transport::routing::apply(
            data_dir,
            routes,
            &shared_routes,
            &dispatcher,
            &[],
            &sources,
        );
        let (rx, obs) = observe::ObsSink::new(8192);
        let status: observe::FlowStatusSlot = Arc::new(std::sync::Mutex::new((0, Vec::new())));
        let mitm_bypass = llm_inspector_transport::mitm_bypass::load(data_dir)?;
        let mut listener = ipc::IpcListener::bind(data_dir)?;
        let gate_dir = data_dir.to_path_buf();
        let gate_rules = Arc::clone(&shared);
        let ctx = Arc::new(PipelineCtx {
            authority: Arc::new(llm_inspector_tls_mitm::DynamicCertAuthority::new(
                material,
                llm_inspector_tls_mitm::CLIENT_ALPN,
            )),
            obs,
            obs_gate: Some(Arc::new(move |pid, path| {
                !gate_dir.join("agent.paused").exists() && gate_rules.allows(pid, path)
            })),
            upstream_roots: None,
            mitm_bypass: Arc::clone(&mitm_bypass),
        });
        let mut observer = observe::spawn_observer_with_store(
            rx,
            Some(&data_dir.join("traces.jsonl")),
            store.clone(),
            Some(Arc::clone(&dispatcher)),
            Arc::clone(&shared_routes),
            Some(Arc::clone(&status)),
        )?;
        let watcher = runtime_config::spawn_watcher(data_dir.to_path_buf(), shared, store.clone());
        // 107 号：routes.json 与 dialects/ 目录的热重载（每 2 秒盯一轮）
        let routes_watcher = llm_inspector_transport::routing::spawn_watcher(
            data_dir.to_path_buf(),
            shared_routes,
            dispatcher,
        );
        // 123 号：mitm-bypass.json 热重载与自动熔断回执刷新（每 2 秒盯一轮）
        let bypass_watcher = llm_inspector_transport::mitm_bypass::spawn_watcher(
            data_dir.to_path_buf(),
            mitm_bypass,
        );
        let control = Arc::new(Control {
            dir: data_dir.to_path_buf(),
            ready: AtomicBool::new(false),
            write: std::sync::Mutex::new(()),
        });
        control.publish();
        let health = Arc::clone(&control);
        let heartbeat = tokio::spawn(async move {
            loop {
                health.publish();
                let (open, flows) = status.lock().map(|s| s.clone()).unwrap_or_default();
                let capture = std::fs::read(health.dir.join("capture-status.json"))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .unwrap_or_default();
                let claimed = capture["claimed"].as_u64().unwrap_or(0);
                let passed = capture["passed"].as_u64().unwrap_or(0);
                let active = capture["active"].as_u64().unwrap_or(0);
                let pending = capture["pending"].as_u64().unwrap_or(0);
                let max_active = capture["max_active"].as_u64().unwrap_or(0);
                let saturated = capture["saturated"].as_u64().unwrap_or(0);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|t| t.as_millis() as u64)
                    .unwrap_or(0);
                let payload = serde_json::json!({"ts_ms":now,"verdict":{"seen":claimed+passed,"claimed":claimed,"passed":passed,"active":active,"pending":pending,"max_active":max_active,"saturated":saturated},
                    "open_total":open,"open_flows":flows.iter().map(|f|serde_json::json!({"flow":f.flow,"req":f.req,"pid":f.pid,
                    "process":f.process,"dest":f.dest,"phase":f.phase,"req_bytes":f.req_bytes,"resp_bytes":f.resp_bytes,"start_ms":f.start_ms})).collect::<Vec<_>>()});
                let _ = llm_inspector_runtime_config::atomic_write(
                    &health.dir.join("flow-status.json"),
                    &payload.to_string(),
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        resources.store = Some(store);
        resources.tasks = vec![
            watcher.abort_handle(),
            routes_watcher.abort_handle(),
            bypass_watcher.abort_handle(),
            heartbeat.abort_handle(),
            observer.abort_handle(),
        ];
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let worker_control = Arc::clone(&control);
        let task = tokio::spawn(async move {
            let mut flows = tokio::task::JoinSet::new();
            let result = loop {
                tokio::select! {
                    _ = stopped.changed() => break Ok(()),
                    accepted = listener.accept() => {
                        let stream = match accepted { Ok(v) => v, Err(e) => break Err(e.into()) };
                        if !worker_control.ready.load(Ordering::Relaxed) { continue; }
                        if flows.len() >= max_runtime_flows {
                            tracing::warn!(in_flight = flows.len(), max = max_runtime_flows, "宿主在途连接已达上限，丢弃新入站 IPC 流");
                            continue;
                        }
                        let ctx = Arc::clone(&ctx);
                        let id = NEXT_FLOW_ID.fetch_add(1, Ordering::Relaxed);
                        let paused = worker_control.dir.join("agent.paused").exists();
                        flows.spawn(async move {
                            if let Err(e) = receive_connection(stream, ctx, id, paused).await {
                                tracing::debug!(error=%e, "观测连接结束");
                            }
                        });
                    }
                    _ = flows.join_next(), if !flows.is_empty() => {}
                }
            };
            worker_control.ready.store(false, Ordering::Relaxed);
            heartbeat.abort();
            let _ = heartbeat.await;
            worker_control.publish();
            drop(listener);
            flows.shutdown().await;
            drop(ctx);
            watcher.abort();
            let _ = watcher.await;
            routes_watcher.abort();
            let _ = routes_watcher.await;
            if tokio::time::timeout(Duration::from_secs(3), &mut observer)
                .await
                .is_err()
            {
                observer.abort();
                let _ = observer.await;
            }
            // 写入句柄最后释放，等观察者排空后再等待存储线程；不阻塞 UI 事件循环。
            if let Some(store) = resources.store.take() {
                let lock = resources.lock.take();
                resources.lock = tokio::task::spawn_blocking(move || {
                    drop(store);
                    lock
                })
                .await?;
            }
            drop(resources);
            result
        });
        Ok(Self {
            control,
            stop,
            task: Some(task),
        })
    }

    pub fn status(&self) -> RuntimeStatus {
        let running = self.task.as_ref().is_some_and(|t| !t.is_finished());
        RuntimeStatus {
            pid: std::process::id(),
            ready: running && self.control.ready.load(Ordering::Relaxed),
            paused: self.control.dir.join("agent.paused").exists(),
            running,
        }
    }

    pub fn set_ready(&self, ready: bool) {
        self.control.ready.store(ready, Ordering::Relaxed);
        self.control.publish();
    }

    pub fn pause(&self, paused: bool) -> anyhow::Result<()> {
        let path = self.control.dir.join("agent.paused");
        if paused {
            std::fs::write(path, b"")?;
        } else if path.exists() {
            std::fs::remove_file(path)?;
        }
        self.control.publish();
        Ok(())
    }

    pub async fn wait(&mut self) -> anyhow::Result<()> {
        let result = match self.task.as_mut() {
            Some(task) => task
                .await
                .map_err(anyhow::Error::from)
                .and_then(|result| result),
            None => Ok(()),
        };
        self.task.take();
        result
    }

    pub async fn shutdown(mut self) -> anyhow::Result<()> {
        self.set_ready(false);
        let _ = self.stop.send(true);
        // 等待期间仍持有任务；宿主收尾超时取消此 future 时，Drop 会继续取消核心。
        self.wait().await
    }
}

impl Drop for RuntimeHandle {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            if !task.is_finished() {
                self.set_ready(false);
            }
            task.abort();
        }
    }
}

/// 桌面主应用的统一启动事务；API 绑定失败时回滚已启动的核心。
pub struct ApplicationRuntime {
    pub core: RuntimeHandle,
    pub api: llm_inspector_api::HttpServer,
}
impl ApplicationRuntime {
    pub async fn start(
        data_dir: &Path,
        cli: &runtime_config::CliOverrides,
        port: u16,
    ) -> anyhow::Result<Self> {
        let core = RuntimeHandle::start(data_dir, cli).await?;
        let api = match llm_inspector_api::HttpServer::start(data_dir, port).await {
            Ok(api) => api,
            Err(error) => {
                core.shutdown().await?;
                return Err(error.context("本地 HTTP 服务启动失败，请检查端口占用"));
            }
        };
        core.set_ready(true);
        Ok(Self { core, api })
    }
    pub async fn shutdown(self) -> anyhow::Result<()> {
        self.core.set_ready(false);
        let api = self.api.shutdown().await;
        let core = self.core.shutdown().await;
        api.and(core)
    }
}

/// 开发 CLI 入口，正常产品由 Tauri 直接持有 RuntimeHandle。
pub async fn run(data_dir: &Path) -> anyhow::Result<()> {
    let mut runtime = RuntimeHandle::start(data_dir, &Default::default()).await?;
    runtime.set_ready(true);
    tokio::select! {
        result = runtime.wait() => result,
        _ = tokio::signal::ctrl_c() => runtime.shutdown().await,
    }
}

#[cfg(unix)]
fn try_lock_exclusive(lock: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: valid file descriptor owned by `lock` for the lifetime of this call.
    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

#[cfg(windows)]
fn try_lock_exclusive(lock: &std::fs::File) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    // SAFETY: valid file handle owned by `lock` and zeroed OVERLAPPED for byte-0 exclusive lock.
    let ok = unsafe {
        LockFileEx(
            lock.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    ok != 0
}

async fn receive_connection<S>(
    mut stream: S,
    ctx: Arc<PipelineCtx>,
    id: u64,
    paused: bool,
) -> anyhow::Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    if paused {
        anyhow::bail!("observation paused");
    }
    let meta =
        tokio::time::timeout(Duration::from_secs(3), ipc::receive_flow(&mut stream)).await??;
    let destination = match meta.host.parse::<std::net::IpAddr>() {
        Ok(ip) => Destination::Resolved(std::net::SocketAddr::new(ip, meta.port)),
        Err(_) => Destination::Hostname(meta.host, meta.port),
    };
    // 81 号 TCP 延迟 open + 133 号对端取消联动：
    // 先对原应用选定的目标建**唯一一条**上游 TCP，成功才回 ACCEPTED；
    // 直连腿不设人为短超时（79 号），但同时监听 IPC 通道对端是否提前关闭——
    // 一旦捕获端因客户端放弃（如 Happy Eyeballs 250ms 取消死 IPv6）关闭了握手流，
    // 宿主立即丢弃 preconnect future 释放上游半开 socket 与句柄。
    let mut abort_probe = [0u8; 1];
    let preconnected = tokio::select! {
        biased;
        res = preconnect(&destination) => match res {
            Ok(tcp) => tcp,
            Err(e) => {
                tracing::info!(
                    "PRECONNECT_FAIL: {}:{} err={e:?}",
                    destination.host(),
                    destination.port()
                );
                let _ = ipc::write_frame(&mut stream, ipc::REJECTED, e.to_string().as_bytes()).await;
                return Ok(());
            }
        },
        probe = tokio::io::AsyncReadExt::read(&mut stream, &mut abort_probe) => {
            tracing::debug!(
                id,
                dest = %format!("{}:{}", destination.host(), destination.port()),
                ?probe,
                "捕获端在 preconnect 完成前已关闭 IPC 流，立即中止上游建连"
            );
            return Ok(());
        }
    };
    ipc::write_frame(&mut stream, ipc::ACCEPTED, &[]).await?;
    handle_captured(
        CapturedConnection {
            id: ConnectionId(id),
            source: meta.source,
            destination,
            process: Some(ProcessIdentity {
                pid: meta.pid,
                name: meta.process_path.clone(),
                executable: meta.process_path.map(Into::into),
            }),
            stream: CapturedStream::new(stream),
            preconnected: Some(preconnected),
        },
        ctx,
    )
    .await;
    Ok(())
}

/// 81 号：对原始目标建上游 TCP（Resolved 直连该地址，绝不 DNS、无超时）。
async fn preconnect(destination: &Destination) -> std::io::Result<tokio::net::TcpStream> {
    let stream = match destination {
        Destination::Resolved(addr) => tokio::net::TcpStream::connect(addr).await?,
        Destination::Hostname(host, port) => {
            tokio::net::TcpStream::connect((host.as_str(), *port)).await?
        }
    };
    stream.set_nodelay(true).ok();
    Ok(stream)
}

struct AgentResources {
    lock: Option<std::fs::File>,
    socket: PathBuf,
    status: PathBuf,
    store: Option<StoreEndpoint>,
    tasks: Vec<tokio::task::AbortHandle>,
}
impl Drop for AgentResources {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_file(&self.status);
        if let Some(store) = self.store.take() {
            // 取消路径也要让任务先释放克隆，避免在单线程运行时等待写线程造成死锁。
            let lock = self.lock.take();
            tokio::task::spawn_blocking(move || {
                drop(store);
                drop(lock);
            });
        }
    }
}
