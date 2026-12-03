//! llm-inspector CLI。09 号：ca 四动作 + 显式代理（TLS MITM + h1 转发）。

mod ca_cmd;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use llm_inspector_tls_mitm::{CaStore, DynamicCertAuthority};
use std::net::SocketAddr;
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
    /// 显式代理模式（Phase 1 验证形态：CONNECT + TLS MITM + h1 转发）
    Proxy {
        /// 监听地址
        #[arg(long, default_value = "127.0.0.1:8080")]
        listen: String,
    },
    /// 透明捕获模式（Phase 3，15 号实现）
    Capture {
        #[arg(long, conflicts_with = "pid")]
        process: Option<String>,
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

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Ca { action } => match action {
            CaAction::Init => ca_cmd::init(&store()),
            CaAction::Trust => ca_cmd::trust(&store()),
            CaAction::Untrust => ca_cmd::untrust(&store()),
            CaAction::Show => ca_cmd::show(&store()),
        },
        Command::Proxy { listen } => run_proxy(&listen).await,
        Command::Capture { process, pid } => {
            let filter = match (process, pid) {
                (Some(p), _) => format!("process={p}"),
                (None, Some(pid)) => format!("pid={pid}"),
                (None, None) => "any".to_string(),
            };
            bail!("capture（{filter}）：15 号工单实现")
        }
        Command::List => bail!("list：14 号工单实现"),
        Command::Show { call_id: _ } => bail!("show：14 号工单实现"),
        Command::Export { .. } => bail!("export：14 号工单实现"),
    }
}

async fn run_proxy(listen: &str) -> Result<()> {
    let store = store();
    let material = store
        .load_at()
        .context("加载 CA 失败——先运行：llm-inspector ca init")?;
    let fingerprint = material.fingerprint();
    let authority = Arc::new(DynamicCertAuthority::new(material, &[b"http/1.1"]));

    let addr: SocketAddr = listen
        .parse()
        .with_context(|| format!("无效监听地址：{listen}"))?;
    let proxy = llm_inspector_transport::explicit::ExplicitProxy::bind(addr, authority).await?;
    let egress = llm_inspector_tls_mitm::upstream::Egress::resolve(Some(addr));
    println!("llm-inspector proxy（显式形态，Phase 1）");
    println!("  监听      : {}", proxy.local_addr());
    println!("  CA 指纹   : {fingerprint}");
    println!("  客户端 ALPN: http/1.1（h2 随 11 号）");
    println!(
        "  出网方式  : {egress:?}（跟随环境：env 代理 → 系统代理 → 直连；LIS 自身无代理配置）"
    );
    println!(
        "用法示例    : curl -x http://{} https://<目标>",
        proxy.local_addr()
    );
    proxy.run().await
}
