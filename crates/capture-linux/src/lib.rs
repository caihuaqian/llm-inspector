//! # capture-linux（85 号 P1）
//!
//! Linux 透明捕获：eBPF(cgroup/sock_create 绑定 TUN) + 用户态 TCP 重组
//! （`tcp-reassembly`，SYN 门控 = 81 号延迟 open）→ 与 macOS 完全相同的
//! 观测管线（`capture-core` 契约 → `transport::entry::handle_captured`）。
//!
//! 拦截原语取自 mitmproxy_rs（MIT）：把匹配进程的 socket 绑到 TUN 网卡，
//! 不改写目的地、不做 NAT——IP 头天然是真实目的地（79 号）。
//!
//! 特权要求：CAP_NET_ADMIN + CAP_NET_RAW（root 直接跑；产品化走 systemd
//! AmbientCapabilities）。BPF 目标文件由 `--bpf-obj` 显式给定路径加载
//! （交叉编译不依赖本机 nightly/bpf-linker）。

// aya 依赖 Linux libc 符号，macOS 宿主不编译——整 crate 仅 Linux 目标存在
#![cfg(target_os = "linux")]

mod bpf;
mod config;
mod consumer;
mod ipv6;
mod proc;
mod proc_events;
mod pump;
mod tunif;

use anyhow::{Context, Result};
use llm_inspector_capture_core::{CaptureBackend, CaptureFilter, CaptureSession};

/// BPF 目标文件的查找顺序：显式路径 → 环境变量 → 二进制同目录。
pub fn resolve_bpf_obj(explicit: Option<&std::path::Path>) -> Result<std::path::PathBuf> {
    if let Some(p) = explicit {
        anyhow::ensure!(p.is_file(), "BPF 目标文件不存在: {}", p.display());
        return Ok(p.to_path_buf());
    }
    if let Ok(p) = std::env::var("LIS_BPF_OBJ") {
        let p = std::path::PathBuf::from(p);
        anyhow::ensure!(p.is_file(), "LIS_BPF_OBJ 指向的文件不存在: {}", p.display());
        return Ok(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        let beside = exe
            .parent()
            .map(|d| d.join("capture-linux-ebpf.bpf.o"))
            .filter(|p| p.is_file());
        if let Some(p) = beside {
            return Ok(p);
        }
    }
    anyhow::bail!(
        "未找到 BPF 目标文件。编译：cd crates/capture-linux/ebpf && cargo build --release\n\
         然后用 --bpf-obj <路径> 或环境变量 LIS_BPF_OBJ 指定\n\
         （产物在 ebpf/target/bpfel-unknown-none/release/capture-linux-ebpf）"
    )
}

/// Linux 捕获后端（`llm-inspector capture` 的 Linux 路径）。
pub struct LinuxBackend {
    bpf_obj: Option<std::path::PathBuf>,
    data_dir: Option<std::path::PathBuf>,
    store: Option<llm_inspector_trace_store::remote::StoreEndpoint>,
}

impl LinuxBackend {
    pub fn new() -> Self {
        LinuxBackend {
            bpf_obj: None,
            data_dir: None,
            store: None,
        }
    }

    /// 存储端点（unknown/redact 策略热应用；缺省不应用）。
    pub fn with_store(mut self, store: llm_inspector_trace_store::remote::StoreEndpoint) -> Self {
        self.store = Some(store);
        self
    }

    /// 显式指定 BPF 目标文件（否则按 [`resolve_bpf_obj`] 顺序查找）。
    pub fn with_bpf_obj(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.bpf_obj = Some(path.into());
        self
    }

    /// 数据目录（runtime-config.json 所在；缺省 ~/.llm-inspector）。
    pub fn with_data_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.data_dir = Some(dir.into());
        self
    }

    fn data_dir(&self) -> std::path::PathBuf {
        self.data_dir.clone().unwrap_or_else(|| {
            std::env::var("HOME")
                .map(|h| std::path::PathBuf::from(h).join(".llm-inspector"))
                .unwrap_or_else(|_| ".llm-inspector".into())
        })
    }
}

impl Default for LinuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

/// 会话资源（consumer 持有；退出时 Drop：eBPF 自动 detach、v6 规则显式删。
/// TUN fd 在 pump 任务里，随其退出关闭）。
pub(crate) struct SessionParts {
    pub tun_name: String,
    /// 持有即存活（Drop 自动 detach）；不读其字段
    #[allow(dead_code)]
    pub ebpf: aya::Ebpf,
    pub ipv6_cleanup: Option<ipv6::Ipv6RuleGuard>,
}

impl Drop for SessionParts {
    fn drop(&mut self) {
        if let Some(guard) = self.ipv6_cleanup.take() {
            guard.cleanup();
        }
    }
}

impl CaptureBackend for LinuxBackend {
    fn start(
        &self,
        filter: CaptureFilter,
    ) -> impl std::future::Future<Output = Result<CaptureSession>> + Send {
        let bpf_obj = self.bpf_obj.clone();
        let data_dir = self.data_dir();
        let store = self.store.clone();
        async move {
            use llm_inspector_capture_core::FdBudget;
            use tokio::sync::mpsc;
            use tun::AbstractDevice as _;

            ensure_privilege()?;
            let budget = FdBudget::bootstrap_capture();
            tracing::info!(
                nofile_soft = budget.nofile_soft,
                nofile_hard = budget.nofile_hard,
                max_active = budget.max_active_flows,
                max_pending = budget.max_pending_flows,
                max_pending_per_family = budget.max_pending_per_family,
                "capture-linux FdBudget 已就绪"
            );

            let (device, tun_name) = tunif::create().await.context("创建 TUN 设备失败")?;
            let device_index = device.tun_index().context("获取 TUN ifindex 失败")? as u32;

            let bpf_obj = resolve_bpf_obj(bpf_obj.as_deref())?;
            let mut ebpf = bpf::load(&bpf_obj, device_index)?;
            tunif::add_fake_routes(&tun_name).await?;

            // ―― 91 §2.4.1 四步启动时序（消除 start() 返回瞬间的漏抓盲窗）――
            // ① 自身豁免先于一切钩子 attach（89 §五：规则扫中自己也不自环）
            bpf::seed_self_tgid(&mut ebpf)?;
            // ② 生命周期 tracepoint 先上——RingBuf 从此刻兜住一切新进程事件
            bpf::attach_proc_events(&mut ebpf)?;
            let tgid_map =
                std::sync::Arc::new(std::sync::Mutex::new(bpf::take_tgid_map(&mut ebpf)?));
            let orig_by_port =
                std::sync::Arc::new(std::sync::Mutex::new(bpf::take_orig_by_port(&mut ebpf)?));
            let proc_events_buf = bpf::take_proc_events(&mut ebpf)?;
            // ③ 同步初始规则 + 首次全量扫描填表（事件消费启动时规则绝不为空，
            //    存量进程也立即入表）
            let bootstrap = cli_bootstrap(&filter)?;
            let init = config::init_rules(&data_dir, bootstrap);
            for pid in proc::matching_tgids(&init) {
                tgid_map.lock().unwrap().insert(pid, 1, 0).ok();
            }
            let current = std::sync::Arc::new(crate::config::CurrentRules::new(init));
            // ④ 拦截钩子最后上（此前 SELECTED_TGIDS 已就绪）+ 各任务启动
            bpf::attach_intercept(&mut ebpf)?;

            let ipv6_cleanup = ipv6::setup(&tun_name, device_index)
                .await
                .inspect_err(|e| tracing::warn!("IPv6 策略路由未建立（v6 捕获不可用）: {e:?}"))
                .ok();

            let (stack_handle, incoming_rx) = llm_inspector_tcp_reassembly::spawn();
            let (conn_tx, conn_rx) =
                mpsc::channel::<llm_inspector_capture_core::CapturedConnection>(512);
            let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);

            // 资源持有：TUN fd 归 pump（拆读写半柄）；eBPF/v6 规则归 consumer——
            // stop 后两者退出即清理（eBPF detach、v6 规则删、TUN 消失）
            let parts = std::sync::Arc::new(SessionParts {
                tun_name,
                ebpf,
                ipv6_cleanup,
            });

            // 85/91/133 号：配置 watcher（热检 + 心跳 + 5s 对账）与流量水位计数
            let counters = config::CaptureCounters::new(budget);
            config::spawn(
                data_dir,
                std::sync::Arc::clone(&tgid_map),
                std::sync::Arc::clone(&counters),
                std::sync::Arc::clone(&current),
                store,
                stop_rx.clone(),
            );

            // 91 号：生命周期事件消费（exec/exit → TGID 集合，µs 级实时源）
            proc_events::spawn(proc_events_buf, tgid_map, current, stop_rx.clone());

            pump::spawn(device, stack_handle, stop_rx.clone());
            consumer::spawn(incoming_rx, conn_tx, parts, orig_by_port, counters, stop_rx);

            Ok(CaptureSession::new(conn_rx, stop_tx))
        }
    }
}

/// CLI --process/--pid → 引导规则（89 号：Linux 无 name 模式——
/// `--process foo` 转 path 精确式 `/(foo|foo\.exe)$`；`--pid` 仅内存态
/// 一次性生效，不落盘）。无 runtime-config.json 时生效，有则 watcher 覆盖。
fn cli_bootstrap(
    filter: &CaptureFilter,
) -> Result<Vec<llm_inspector_runtime_config::CompiledRule>> {
    use llm_inspector_runtime_config::{FilterRule, FilterSpec, RuleMode};
    let spec = match filter {
        CaptureFilter::Pid(pid) => FilterSpec::Rule(FilterRule {
            mode: RuleMode::Pid,
            value: pid.to_string(),
            exclude: false,
        }),
        CaptureFilter::ProcessName(name) => FilterSpec::Rule(FilterRule {
            mode: RuleMode::Path,
            value: crate::config::name_to_path_exact(name),
            exclude: false,
        }),
        // 安全红线（2026-12-05）：无过滤 = 全机拦截。CLI 层已挡，这里防御性兜底。
        CaptureFilter::Any => anyhow::bail!("Linux 后端同样要求显式 --process/--pid（安全红线）"),
    };
    llm_inspector_runtime_config::compile_rules(&[spec])
        .map_err(|e| anyhow::anyhow!("CLI 引导规则编译失败：{e}"))
}

fn ensure_privilege() -> Result<()> {
    let euid = unsafe { libc::geteuid() };
    if euid != 0 {
        // 非 root：检查能力集里有没有 CAP_NET_ADMIN（ABI 固定值 12）
        const CAP_NET_ADMIN: u64 = 12;
        let caps = unsafe { libc::prctl(libc::PR_CAPBSET_READ, CAP_NET_ADMIN) };
        if caps <= 0 {
            anyhow::bail!(
                "Linux 捕获需要 CAP_NET_ADMIN + CAP_NET_RAW + CAP_BPF + CAP_PERFMON：\n\
                 root 直接运行，或 systemd AmbientCapabilities 同款四项\n\
                 （91 号：tracepoint 走 perf_event_open 需后两项；产品化路径）"
            );
        }
    }
    Ok(())
}
