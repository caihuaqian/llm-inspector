//! llm-inspector CLI。
//!
//! 产品边界（2026-12-04 裁定）：LIS 是**操作系统级观测组件**，不是代理工具。
//! 数据入口只有 OS 交给 LIS 一条路（`capture` 子命令，15 号实现）。
//! 本 CLI 不提供任何代理/监听类子命令；显式代理形态曾是 Phase 1 研发车辆，已退役。

mod ca_cmd;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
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
async fn run_capture(filter: CaptureFilter) -> Result<()> {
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
    let sqlite = llm_inspector_trace_store::Store::open(&base).context("打开 trace-store 失败")?;
    let (rx, budget_sem, obs) = llm_inspector_transport::observe::ObsSink::new(
        1024,
        llm_inspector_transport::observe::DEFAULT_BUDGET_BYTES,
    );
    llm_inspector_transport::observe::spawn_observer_with_store(
        rx,
        budget_sem,
        Some(&jsonl),
        sqlite,
    )
    .context("启动观测消费线程失败")?;

    let ctx = Arc::new(llm_inspector_transport::entry::PipelineCtx {
        authority,
        factory: llm_inspector_transport::forward::UpstreamFactory::new()?,
        obs,
        flow_budget_max: llm_inspector_transport::entry::DEFAULT_FLOW_BUDGET,
        ws_connector: None,
    });

    println!("llm-inspector capture（OS 级透明捕获 · SpikeBackend 研发后端）");
    println!("  观测输出  : {} + traces.sqlite", jsonl.display());
    println!("  提示      : Ctrl-C 停止；已运行进程的存量连接不被接管（如实）");

    let backend = llm_inspector_capture_spike::SpikeBackend::new(
        llm_inspector_capture_spike::SpikeBackend::default_socket(),
    );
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

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Ca { action } => match action {
            CaAction::Init => ca_cmd::init(&store()),
            CaAction::Trust => ca_cmd::trust(&store()),
            CaAction::Untrust => ca_cmd::untrust(&store()),
            CaAction::Show => ca_cmd::show(&store()),
        },
        Command::Capture { process, pid } => {
            let filter = match (process, pid) {
                (Some(p), _) => CaptureFilter::ProcessName(p),
                (None, Some(pid)) => CaptureFilter::Pid(pid),
                (None, None) => CaptureFilter::Any,
            };
            run_capture(filter).await
        }
        Command::List => {
            let q = llm_inspector_trace_store::Query::open(&base().join("traces.sqlite"))?;
            let calls = q.list_calls(30)?;
            if calls.is_empty() {
                println!("（无记录——先运行 capture）");
                return Ok(());
            }
            println!(
                "{:<4} {:<18} {:<12} {:<20} {:>7} {:>7} {:<10}",
                "id", "provider", "model", "process", "input", "output", "stop"
            );
            for c in calls {
                println!(
                    "{:<4} {:<18} {:<12} {:<20} {:>7} {:>7} {:<10}",
                    c.id,
                    c.provider,
                    c.model,
                    c.process_name.as_deref().unwrap_or("-"),
                    c.input_tokens,
                    c.output_tokens,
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
            if let Some(r) = &d.request_blob_ref {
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
