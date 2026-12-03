//! llm-inspector CLI。
//!
//! 产品边界（2026-12-04 裁定）：LIS 是**操作系统级观测组件**，不是代理工具。
//! 数据入口只有 OS 交给 LIS 一条路（`capture` 子命令，15 号实现）。
//! 本 CLI 不提供任何代理/监听类子命令；显式代理形态曾是 Phase 1 研发车辆，已退役。

mod ca_cmd;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use llm_inspector_tls_mitm::CaStore;
use std::net::SocketAddr;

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

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Ca { action } => match action {
            CaAction::Init => ca_cmd::init(&store()),
            CaAction::Trust => ca_cmd::trust(&store()),
            CaAction::Untrust => ca_cmd::untrust(&store()),
            CaAction::Show => ca_cmd::show(&store()),
        },
        Command::Capture { process, pid } => {
            let filter = match (process, pid) {
                (Some(p), _) => format!("process={p}"),
                (None, Some(pid)) => format!("pid={pid}"),
                (None, None) => "any".to_string(),
            };
            let _addr: Option<SocketAddr> = None;
            bail!("capture（{filter}）：15 号工单实现（OS 级透明捕获，唯一产品入口）")
        }
        Command::List => bail!("list：14 号工单实现"),
        Command::Show { call_id: _ } => bail!("show：14 号工单实现"),
        Command::Export { .. } => bail!("export：14 号工单实现"),
    }
}
