//! 统一用户态生命周期：直接持有核心和 API，不监督额外业务子进程。
use llm_inspector_runtime::{
    runtime_config::{CliOverrides, FilterSpec},
    ApplicationRuntime,
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tauri::async_runtime::JoinHandle;
use tauri::menu::MenuItem;
use tokio::sync::{Mutex as AsyncMutex, Notify};

pub struct Options {
    pub directory: PathBuf,
    pub overrides: CliOverrides,
}
impl Options {
    pub fn parse(arguments: impl Iterator<Item = String>) -> anyhow::Result<Self> {
        let mut options = Self {
            directory: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(PathBuf::from)
                .ok_or_else(|| anyhow::anyhow!("无法确定用户目录"))?
                .join(".llm-inspector"),
            overrides: CliOverrides::default(),
        };
        let mut args = arguments.peekable();
        while let Some(argument) = args.next() {
            match argument.as_str() {
                "--data-dir" => {
                    options.directory = PathBuf::from(
                        args.next()
                            .ok_or_else(|| anyhow::anyhow!("--data-dir 缺少参数"))?,
                    )
                }
                "--filter" => {
                    let value = args
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--filter 缺少参数"))?;
                    options
                        .overrides
                        .filters
                        .get_or_insert_with(Vec::new)
                        .extend(
                            value
                                .split(',')
                                .filter(|s| !s.is_empty())
                                .map(|s| FilterSpec::Str(s.into())),
                        );
                }
                "--unknown" => {
                    let value = args
                        .next()
                        .ok_or_else(|| anyhow::anyhow!("--unknown 缺少参数"))?;
                    anyhow::ensure!(
                        ["sample", "full", "off"].contains(&value.as_str()),
                        "--unknown 仅支持 sample/full/off"
                    );
                    options.overrides.unknown = Some(value);
                }
                "--record-host" => {
                    options.overrides.record_host = Some(
                        args.next()
                            .ok_or_else(|| anyhow::anyhow!("--record-host 缺少参数"))?,
                    )
                }
                "--redact" => options.overrides.redact = Some(true),
                // Finder 的历史进程序号参数不属于业务配置。
                value if value.starts_with("-psn_") => {}
                _ => anyhow::bail!("未知参数：{argument}"),
            }
        }
        if options.directory.is_relative() {
            options.directory = std::env::current_dir()?.join(options.directory);
        }
        Ok(options)
    }
}

type Services = ApplicationRuntime;
pub struct Host {
    options: Options,
    services: AsyncMutex<Option<Services>>,
    startup: Mutex<Option<JoinHandle<()>>>,
    phase: Mutex<String>,
    stopping: AtomicBool,
    extension_started: AtomicBool,
    cancel_start: Notify,
    pub finished: AtomicBool,
}

impl Host {
    pub fn new(options: Options) -> Self {
        Self {
            options,
            services: AsyncMutex::new(None),
            startup: Mutex::new(None),
            phase: Mutex::new("正在启动观测服务".into()),
            stopping: AtomicBool::new(false),
            extension_started: AtomicBool::new(false),
            cancel_start: Notify::new(),
            finished: AtomicBool::new(false),
        }
    }
    fn phase(&self, message: impl Into<String>) {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner()) = message.into();
    }
    pub fn error(&self, message: String) {
        eprintln!("{message}");
        self.record(&message);
        self.phase(message);
    }

    fn record(&self, message: &str) {
        use std::io::Write;
        let directory = &self.options.directory;
        let _ = std::fs::create_dir_all(directory);
        let path = directory.join("host.log");
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > 512 * 1024) {
            let _ = std::fs::rename(&path, directory.join("host.log.1"));
        }
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|t| t.as_secs())
                .unwrap_or(0);
            let _ = writeln!(file, "{now} pid={} {message}", std::process::id());
        }
    }

    async fn initialize(&self) -> anyhow::Result<()> {
        self.record(&format!(
            "主应用启动 executable={:?} data_dir={}",
            std::env::current_exe(),
            self.options.directory.display()
        ));
        let services =
            ApplicationRuntime::start(&self.options.directory, &self.options.overrides, 8642)
                .await?;
        if self.stopping.load(Ordering::Relaxed) {
            return services.shutdown().await;
        }
        *self.services.lock().await = Some(services);
        self.phase("正在激活系统扩展，等待系统处理或批准");
        self.extension_started.store(true, Ordering::Relaxed);
        let activation = tokio::select! {
            result = crate::platform::start(&self.options.directory) => {
                result
            }
            _ = self.cancel_start.notified() => return Ok(())
        };
        if let Err(error) = activation {
            if let Some(services) = self.services.lock().await.take() {
                services.shutdown().await?;
            }
            return Err(error);
        }
        self.phase("观测服务正常 · 等待捕获扩展");
        self.record("观测核心、HTTP API 和系统扩展启动请求已完成");
        Ok(())
    }

    pub fn launch(
        self: &Arc<Self>,
        app: tauri::AppHandle,
        state: MenuItem<tauri::Wry>,
        pause: MenuItem<tauri::Wry>,
    ) {
        let host = Arc::clone(self);
        let startup_app = app.clone();
        let task = tauri::async_runtime::spawn(async move {
            if let Err(error) = host.initialize().await {
                if error
                    .downcast_ref::<llm_inspector_runtime::AlreadyRunning>()
                    .is_some()
                {
                    let app = startup_app.clone();
                    let _ = startup_app.run_on_main_thread(move || {
                        if crate::platform::activate_existing() {
                            host.finished.store(true, Ordering::Relaxed);
                            app.exit(0);
                        } else {
                            host.error(format!("启动失败：{error:#}"));
                        }
                    });
                } else {
                    host.error(format!("启动失败：{error:#}"));
                }
            }
        });
        *self.startup.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
        let signal_app = app.clone();
        tauri::async_runtime::spawn(async move {
            #[cfg(unix)]
            if let Ok(mut terminate) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
            } else {
                let _ = tokio::signal::ctrl_c().await;
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
            signal_app.exit(0);
        });
        let host = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let mut seen_alive_once = false;
            let mut stale_secs: u32 = 0;
            let recovering = Arc::new(AtomicBool::new(false));
            loop {
                if host.stopping.load(Ordering::Relaxed) {
                    break;
                }
                let mut text = host.phase.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(services) = host.services.lock().await.as_ref() {
                    let status = services.core.status();
                    let _ = pause.set_text(if status.paused {
                        "恢复观测"
                    } else {
                        "暂停观测"
                    });
                    let capture_alive =
                        std::fs::metadata(host.options.directory.join("capture-status.json"))
                            .and_then(|m| m.modified())
                            .ok()
                            .and_then(|t| t.elapsed().ok())
                            .is_some_and(|age| age < Duration::from_secs(4));
                    if capture_alive {
                        seen_alive_once = true;
                        stale_secs = 0;
                    } else if seen_alive_once
                        && status.running
                        && !recovering.load(Ordering::Relaxed)
                    {
                        stale_secs = stale_secs.saturating_add(1);
                        // 121 号方案 A：曾正常工作的捕获扩展/前端若心跳连续中断满 10s，自动重拉隧道会话恢复
                        if stale_secs >= 10 {
                            stale_secs = 0;
                            recovering.store(true, Ordering::Relaxed);
                            host.record("看门狗检测到 capture-status.json 心跳超时（>=10s），自动请求重拉捕获会话");
                            let recover_host = Arc::clone(&host);
                            let recover_flag = Arc::clone(&recovering);
                            tauri::async_runtime::spawn(async move {
                                match crate::platform::start(&recover_host.options.directory).await {
                                    Ok(()) => {
                                        recover_host.phase("观测服务正常 · 等待捕获扩展");
                                        recover_host.record("看门狗重拉捕获会话请求已完成");
                                    }
                                    Err(err) => {
                                        recover_host.record(&format!("看门狗重拉捕获会话失败：{err:#}"));
                                    }
                                }
                                recover_flag.store(false, Ordering::Relaxed);
                            });
                        }
                    }
                    if !status.running {
                        text = "观测服务已停止，请重新启动应用".into();
                    } else if !services.api.is_running() {
                        text = "HTTP 服务已停止，请重新启动应用".into();
                    } else if text == "观测服务正常 · 等待捕获扩展" && capture_alive {
                        text = if status.paused {
                            "观测已暂停"
                        } else {
                            "观测运行中 · 扩展/服务正常"
                        }
                        .into();
                    }
                }
                let _ = state.set_text(&text);
                if let Some(tray) = app.tray_by_id("inspector") {
                    let _ = tray.set_tooltip(Some(format!("LLM Inspector · {text}")));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    pub async fn toggle_pause(&self) {
        if let Some(services) = self.services.lock().await.as_ref() {
            if let Err(error) = services.core.pause(!services.core.status().paused) {
                self.error(format!("暂停切换失败：{error:#}"));
            }
        }
    }

    pub async fn shutdown(&self, app: tauri::AppHandle) {
        if self.stopping.swap(true, Ordering::Relaxed) {
            return;
        }
        self.phase("正在退出");
        self.record("主应用开始退出收尾");
        self.cancel_start.notify_one();
        if let Some(services) = self.services.lock().await.as_ref() {
            services.core.set_ready(false);
        }
        let startup = self
            .startup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut task) = startup {
            if tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
        if let Some(services) = self.services.lock().await.as_ref() {
            services.core.set_ready(false);
        }
        if self.extension_started.load(Ordering::Relaxed) {
            match tokio::time::timeout(Duration::from_secs(5), crate::platform::stop()).await {
                Ok(Ok(())) => {}
                result => eprintln!("停止系统扩展会话：{result:?}"),
            }
        }
        if let Some(services) = self.services.lock().await.take() {
            match tokio::time::timeout(Duration::from_secs(8), services.shutdown()).await {
                Ok(Ok(())) => {}
                result => eprintln!("观测核心收尾：{result:?}"),
            }
        }
        self.finished.store(true, Ordering::Relaxed);
        self.record("主应用即将退出");
        app.exit(0);
    }
}
