//! llm-inspector CLI 骨架（08 号）。子命令实现随 09-15 号逐步填充。

use clap::{Parser, Subcommand};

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
    /// CA 生命周期管理（09 号实现）。trust/untrust 必须用户显式执行，绝不静默改系统信任。
    Ca {
        #[command(subcommand)]
        action: CaAction,
    },
    /// 显式代理模式（Phase 1 验证形态，09-14 号实现）
    Proxy {
        /// 监听地址
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: String,
    },
    /// 透明捕获模式（Phase 3，15 号实现）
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
    /// 生成并安装本地 CA（不含信任）
    Init,
    /// 信任本地 CA（显式操作）
    Trust,
    /// 取消信任
    Untrust,
    /// 显示 CA 状态
    Show,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Ca { action } => {
            println!("ca {action:?}：09 号工单实现（当前为骨架桩）");
            Ok(())
        }
        Command::Proxy { listen } => {
            println!("proxy（listen={listen}）：09-14 号工单实现（当前为骨架桩）");
            Ok(())
        }
        Command::Capture { process, pid } => {
            let filter = match (process, pid) {
                (Some(p), _) => format!("process={p}"),
                (None, Some(pid)) => format!("pid={pid}"),
                (None, None) => "any".to_string(),
            };
            println!("capture（{filter}）：15 号工单实现（当前为骨架桩）");
            Ok(())
        }
        Command::List => {
            println!("list：14 号工单实现（当前为骨架桩）");
            Ok(())
        }
        Command::Show { call_id } => {
            println!("show {call_id}：14 号工单实现（当前为骨架桩）");
            Ok(())
        }
        Command::Export { format, output } => {
            println!("export（{format} → {output}）：14 号工单实现（当前为骨架桩）");
            Ok(())
        }
    }
}
