//! IPv6 策略路由（v4 零配置；v6 需 oif 规则 + 专用表默认路由）。
//!
//! 参考实现用 rtnetlink；这里用 `ip` 命令（部署面要求 iproute2，Ubuntu 自带）
//! ——语义相同：`ip -6 rule add oif lis0 table T priority P` +
//! `ip -6 route add default dev lis0 table T`。表号/优先级随机选避开常见工具。

use anyhow::{Context, Result};

/// 与 mitmproxy_rs 同款随机值（xkcd 221），避开其他工具的表/优先级。
const TABLE: u32 = 1783940182;
const PRIORITY: u32 = 14285;

pub(crate) struct Ipv6RuleGuard {
    tun_name: String,
}

pub(crate) async fn setup(tun_name: &str, tun_index: u32) -> Result<Ipv6RuleGuard> {
    let table = TABLE.to_string();
    let prio = PRIORITY.to_string();

    // add 失败（已存在）时 replace 幂等
    if run(&[
        "-6",
        "rule",
        "add",
        "oif",
        tun_name,
        "lookup",
        table.as_str(),
        "priority",
        prio.as_str(),
    ])
    .await
    .is_err()
    {
        run(&[
            "-6",
            "rule",
            "replace",
            "oif",
            tun_name,
            "lookup",
            table.as_str(),
            "priority",
            prio.as_str(),
        ])
        .await
        .context("添加 v6 策略规则失败")?;
    }

    run(&[
        "-6",
        "route",
        "replace",
        "default",
        "dev",
        tun_name,
        "table",
        table.as_str(),
    ])
    .await
    .with_context(|| format!("v6 表 {TABLE} 默认路由失败（ifindex={tun_index}）"))?;

    Ok(Ipv6RuleGuard {
        tun_name: tun_name.to_string(),
    })
}

impl Ipv6RuleGuard {
    /// 删规则（路由挂在设备上，设备删除时内核自动回收）。
    pub fn cleanup(&self) {
        let table = TABLE.to_string();
        let prio = PRIORITY.to_string();
        let out = std::process::Command::new("ip")
            .args([
                "-6",
                "rule",
                "del",
                "oif",
                &self.tun_name,
                "lookup",
                table.as_str(),
                "priority",
                prio.as_str(),
            ])
            .output();
        match out {
            Ok(o) if o.status.success() => {}
            other => tracing::debug!("清理 v6 规则未成功（可能已不存在）: {other:?}"),
        }
    }
}

async fn run(args: &[&str]) -> Result<()> {
    let out = tokio::process::Command::new("ip")
        .args(args)
        .output()
        .await
        .context("执行 ip 命令失败（iproute2 未安装？）")?;
    anyhow::ensure!(
        out.status.success(),
        "ip {} 失败: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}
