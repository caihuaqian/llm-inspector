//! llm-inspector CLI。
//!
//! 产品边界（2026-12-04 裁定）：LIS 是**操作系统级观测组件**，不是代理工具。
//! 数据入口只有 OS 交给 LIS 一条路（`capture` 子命令，15 号实现）。
//! 本 CLI 不提供任何代理/监听类子命令；显式代理形态曾是 Phase 1 研发车辆，已退役。

mod ca_cmd;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
mod serve_cmd;

use llm_inspector_capture_core::{CaptureBackend, CaptureFilter};
use llm_inspector_tls_mitm::CaStore;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "llm-inspector",
    version,
    about = "面向 AI Agent 的操作系统级透明 LLM 观测器（纯 Rust 数据面）"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// localhost 只读 HTTP + SSE（25 号阶段 0 读面）
    Serve {
        /// 端口（默认 8642）
        #[arg(long, default_value_t = 8642)]
        port: u16,
        /// 数据目录（默认 ~/.llm-inspector）
        #[arg(long)]
        data_dir: Option<std::path::PathBuf>,
    },
    /// 用户态观测总装运行时宿主：接收系统扩展 IPC 捕获连接，装配 TLS MITM、解析、插件与存储。
    #[command(visible_alias = "agent")]
    Runtime {
        /// 数据目录（默认 ~/.llm-inspector）
        #[arg(long)]
        data_dir: Option<std::path::PathBuf>,
    },
    /// CA 生命周期管理。trust/untrust 必须显式执行，绝不静默修改系统信任。
    Ca {
        #[command(subcommand)]
        action: CaAction,
    },
    /// 透明捕获（Phase 3，15 号实现）：OS 把目标进程的新建 flow 交给 LIS
    Capture {
        /// 按进程名捕获（子串匹配）
        #[arg(long, conflicts_with = "pid")]
        process: Option<String>,
        /// 按 PID 捕获
        #[arg(long, conflicts_with = "process")]
        pid: Option<u32>,
        /// B2 产品后端：自有系统扩展（Swift 壳 + Rust staticlib，15 号）。
        /// 默认 spike 后端（借 mitmproxy 扩展）。
        #[arg(long)]
        b2: bool,
        /// Unknown 流量策略（33 号）：sample（默认 A11）/ full（完整成对样本）/ off
        #[arg(long, default_value = "sample")]
        unknown: String,
        /// full 模式：可选 host 收窄
        #[arg(long)]
        record_host: Option<String>,
        /// 样本脱敏（Cookie/Authorization → [REDACTED]；自用默认关，20 号裁定）
        #[arg(long)]
        redact: bool,
        /// Linux（85 号）：eBPF 目标文件路径（缺省按 LIS_BPF_OBJ / 二进制同目录查找）
        #[arg(long)]
        bpf_obj: Option<std::path::PathBuf>,
    },
    /// 列出已记录的调用（14 号实现）
    List,
    /// 查看单条调用详情（14 号实现）
    Show { call_id: u64 },
    /// 导出 JSON / JSONL（14 号实现）
    Export {
        #[arg(long, default_value = "json")]
        format: String,
        #[arg(long, default_value = "traces-export")]
        output: String,
    },
}

#[derive(Debug, Subcommand)]
enum CaAction {
    /// 生成并落盘本地 CA（不含信任）
    Init,
    /// 信任本地 CA（显式操作，macOS 用户域）
    Trust,
    /// 取消信任
    Untrust,
    /// 显示 CA 状态与指纹
    Show,
}

fn store() -> CaStore {
    CaStore::new(CaStore::default_dir())
}

fn base() -> std::path::PathBuf {
    std::env::var("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".llm-inspector"))
        .unwrap_or_else(|_| ".".into())
}

/// 透明捕获主循环（10 号：SpikeBackend 研发后端 + 观测管道 + JSONL 落盘）。
/// Linux（85 号 P1）：LinuxBackend——eBPF+TUN+用户态 TCP 重组，同一观测管线。
async fn run_capture(
    filter: CaptureFilter,
    bpf_obj: Option<std::path::PathBuf>,
    cfg: llm_inspector_trace_store::StoreConfig,
) -> Result<()> {
    // 初始化 tracing（RUST_LOG 控制 level）
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .init();
    let store = store();
    let material = store
        .load_at()
        .context("加载 CA 失败——先运行：llm-inspector ca init && llm-inspector ca trust")?;
    let authority = Arc::new(llm_inspector_tls_mitm::DynamicCertAuthority::new(
        material,
        llm_inspector_tls_mitm::CLIENT_ALPN,
    ));

    let base = std::env::var("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".llm-inspector"))
        .unwrap_or_else(|_| ".".into());
    let jsonl = base.join("traces.jsonl");
    let sqlite = llm_inspector_trace_store::remote::StoreEndpoint::Local(
        llm_inspector_trace_store::Store::open_with(&base, cfg).context("打开 trace-store 失败")?,
    );
    let cfg_store = sqlite.clone(); // watcher 热应用 unknown/redact 策略用
    let (rx, obs) = llm_inspector_transport::observe::ObsSink::new(8 * 1024);
    // 107 号：协议分流只认 routes.json，与 macOS 宿主同一套装装（transport::routing）。
    // 方言引擎按表按需启动；routes.json 与 dialects/ 目录每 2 秒盯一轮
    let routes = llm_inspector_transport::routing::load(&base).context("读 routes.json 失败")?;
    let shared_routes = llm_inspector_transport::routing::shared_routes(routes.clone());
    let dispatcher = llm_inspector_transport::routing::empty_dispatcher();
    let sources = llm_inspector_dialect_js::scan_dialects_dir(&base.join("dialects"));
    llm_inspector_transport::routing::apply(
        &base,
        routes,
        &shared_routes,
        &dispatcher,
        &[],
        &sources,
    );
    llm_inspector_transport::routing::spawn_watcher(
        base.clone(),
        Arc::clone(&shared_routes),
        Arc::clone(&dispatcher),
    );
    llm_inspector_transport::observe::spawn_observer_with_store(
        rx,
        Some(&jsonl),
        sqlite,
        Some(dispatcher),
        shared_routes,
        None, // 71 号流观测快照槽：仅扩展进程启用（CLI 路径无 UI 消费方）
    )
    .context("启动观测消费线程失败")?;

    // 123 号：TLS 免解密绕过（静态规则 + 握手拒签自动熔断）与热重载
    let mitm_bypass = llm_inspector_transport::mitm_bypass::load(&base)
        .context("加载 mitm-bypass.json 失败")?;
    llm_inspector_transport::mitm_bypass::spawn_watcher(base.clone(), Arc::clone(&mitm_bypass));

    // 52 号：CLI 代理路径无观测闸（None = 全观测）
    #[allow(clippy::redundant_field_names)]
    let ctx = Arc::new(llm_inspector_transport::entry::PipelineCtx {
        authority,
        obs,
        obs_gate: None,
        upstream_roots: None,
        mitm_bypass,
    });

    println!("llm-inspector capture（OS 级透明捕获）");
    println!("  观测输出  : {} + traces.sqlite", jsonl.display());
    println!("  提示      : Ctrl-C 停止；已运行进程的存量连接不被接管（如实）");

    #[cfg(target_os = "linux")]
    let backend = {
        let mut b = llm_inspector_capture_linux::LinuxBackend::new()
            .with_data_dir(base.clone())
            .with_store(cfg_store);
        if let Some(p) = bpf_obj {
            b = b.with_bpf_obj(p);
        }
        b
    };
    #[cfg(not(target_os = "linux"))]
    let backend = {
        let _ = bpf_obj; // 非 Linux 平台无此参数
        llm_inspector_capture_spike::SpikeBackend::new(
            llm_inspector_capture_spike::SpikeBackend::default_socket(),
        )
    };
    let mut session = backend.start(filter).await?;
    loop {
        let Some(conn) = session.next_connection().await else {
            break;
        };
        let ctx = Arc::clone(&ctx);
        tokio::spawn(async move {
            llm_inspector_transport::entry::handle_captured(conn, ctx).await;
        });
    }
    Ok(())
}

/// 开发用 B2 入口：拉起唯一 Tauri 主应用，观测和 API 均在主应用中运行。
#[allow(clippy::too_many_arguments)]
fn run_capture_b2(
    filter: CaptureFilter,
    unknown: &str,
    record_host: Option<&str>,
    redact: bool,
) -> Result<()> {
    let args = match &filter {
        CaptureFilter::ProcessName(p) => vec!["--filter".to_string(), p.clone()],
        CaptureFilter::Pid(pid) => vec!["--filter".to_string(), pid.to_string()],
        // 安全红线同 spike（run_capture 的 bail 分支已挡住 Any，这里防御性兜底）
        CaptureFilter::Any => anyhow::bail!("B2 后端同样要求显式 --process/--pid"),
    };
    let bundle = std::env::var_os("LIS_APP_BUNDLE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../macos-app/build/LLM-Inspector.app")
        });
    let plist = std::process::Command::new("/usr/libexec/PlistBuddy")
        .args(["-c", "Print :CFBundleExecutable"])
        .arg(bundle.join("Contents/Info.plist"))
        .output()
        .context("读取主应用入口失败")?;
    anyhow::ensure!(
        plist.status.success(),
        "无法读取 {} 的入口，请先构建主应用",
        bundle.display()
    );
    let name = std::str::from_utf8(&plist.stdout)?.trim();
    let app = bundle.join("Contents/MacOS").join(name);
    if !app.exists() {
        anyhow::bail!(
            "未找到 {}——先运行：bash macos-app/build.sh（正式签名见 humanhandfoo/03）",
            app.display()
        );
    }
    println!("llm-inspector capture --b2（瘦系统扩展 + Tauri 观测主应用）");
    println!("  激活过程可能需要在 系统设置→隐私与安全性 点允许；Ctrl-C 停止");
    let mut cmd = std::process::Command::new(&app);
    cmd.args(&args).arg("--unknown").arg(unknown);
    if let Some(rh) = record_host {
        cmd.arg("--record-host").arg(rh);
    }
    if redact {
        cmd.arg("--redact");
    }
    let status = cmd
        .arg("--data-dir")
        .arg(
            std::env::var("HOME")
                .map(|h| format!("{h}/.llm-inspector"))
                .unwrap_or_else(|_| ".llm-inspector".into()),
        )
        .status()
        .context("启动 LLM-Inspector.app 失败")?;
    if !status.success() {
        anyhow::bail!("app 退出码异常: {status:?}");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Serve { port, data_dir } => {
            serve_cmd::run(&data_dir.unwrap_or_else(base), port).await
        }
        Command::Ca { action } => match action {
            CaAction::Init => ca_cmd::init(&store()),
            CaAction::Trust => ca_cmd::trust(&store()),
            CaAction::Untrust => ca_cmd::untrust(&store()),
            CaAction::Show => ca_cmd::show(&store()),
        },
        Command::Capture {
            process,
            pid,
            b2,
            bpf_obj,
            unknown,
            record_host,
            redact,
        } => {
            // 安全红线（2026-12-05 事故）：无过滤 = 拦截全机流量，出问题波及整机。
            // 必须显式指定进程；恢复脚本见 scripts/lis-off.sh。
            let filter = match (process, pid) {
                (Some(p), _) => CaptureFilter::ProcessName(p),
                (None, Some(pid)) => CaptureFilter::Pid(pid),
                (None, None) => {
                    anyhow::bail!(
                        "拒绝启动：无过滤的 capture 会拦截全机流量（2026-12-05 断网事故）。\n\
                         请显式指定：--process <进程名> 或 --pid <PID>"
                    )
                }
            };
            let policy = match unknown.as_str() {
                "full" => llm_inspector_trace_store::UnknownPolicy::Full,
                "off" => llm_inspector_trace_store::UnknownPolicy::Off,
                _ => llm_inspector_trace_store::UnknownPolicy::Sample,
            };
            let cfg = llm_inspector_trace_store::StoreConfig {
                unknown_policy: Some(policy),
                redact,
                record_host: record_host.clone(),
            };
            if b2 {
                return run_capture_b2(filter, &unknown, record_host.as_deref(), redact);
            }
            run_capture(filter, bpf_obj, cfg).await
        }
        Command::Runtime { data_dir } => {
            let dir = data_dir.unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(std::path::PathBuf::from)
                    .map(|h| h.join(".llm-inspector"))
                    .unwrap_or_default()
            });
            std::fs::create_dir_all(&dir)?;
            return llm_inspector_runtime::run(&dir).await;
        }
        Command::List => {
            let q = llm_inspector_trace_store::Query::open(&base().join("traces.sqlite"))?;
            let calls = q.list_calls(30)?;
            if calls.is_empty() {
                println!("（无记录——先运行 capture）");
                return Ok(());
            }
            println!(
                "{:<4} {:<18} {:<12} {:<14} {:>7} {:>7} {:>8} {:<10}",
                "id", "provider", "model", "process", "input", "output", "ms", "stop"
            );
            for c in calls {
                println!(
                    "{:<4} {:<18} {:<12} {:<14} {:>7} {:>7} {:>8} {:<10}",
                    c.id,
                    c.provider,
                    c.model,
                    c.process_name.as_deref().unwrap_or("-"),
                    c.input_tokens,
                    c.output_tokens,
                    c.duration_ms,
                    c.stop_reason.as_deref().unwrap_or("-"),
                );
            }
            Ok(())
        }
        Command::Show { call_id } => {
            let q = llm_inspector_trace_store::Query::open(&base().join("traces.sqlite"))?;
            let d = q
                .get_call(call_id as i64)?
                .with_context(|| format!("调用 #{call_id} 不存在"))?;
            println!("{}", serde_json::to_string_pretty(&d)?);
            // blob 详情
            if let Some(r) = &d.response_blob_ref {
                if let Some(r) = r.strip_prefix("sha256:") {
                    let blob = base().join("blobs").join(r);
                    if blob.exists() {
                        println!("\n--- request blob ---");
                        println!("{}", std::fs::read_to_string(blob).unwrap_or_default());
                    }
                }
            }
            Ok(())
        }
        Command::Export { format, output } => {
            let format = if format == "jsonl" {
                llm_inspector_export::Format::Jsonl
            } else {
                llm_inspector_export::Format::Json
            };
            let n = llm_inspector_export::export(
                &base().join("traces.sqlite"),
                format,
                std::path::Path::new(&output),
                1000,
            )?;
            println!("已导出 {n} 条调用 → {output}");
            Ok(())
        }
    }
}
