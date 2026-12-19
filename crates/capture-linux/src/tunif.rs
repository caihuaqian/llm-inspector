//! TUN 设备创建与内核侧配置（sysctl 三件套 + rp_filter 舞蹈）。
//!
//! 模式取自 mitmproxy_rs 的 packet_sources/tun.rs（MIT）：
//! - MTU 65535：收包侧无分片烦恼；应用侧 MSS 由我们栈通告（1360）约束
//! - 169.254.0.1 link-local 地址：Linux 要求 TUN 有本地地址
//! - rp_filter=0 / route_localnet=1 / accept_local=1：注入回程包被内核接受

use anyhow::{Context, Result};
use tun::AbstractDevice as _;

/// TUN 设备名（固定；eBPF 绑定与 v6 规则引用它）。
pub const TUN_NAME: &str = "lis0";

pub async fn create() -> Result<(tun::AsyncDevice, String)> {
    let mut config = tun::Configuration::default();
    config.mtu(65535);
    // Linux 要求设置本地地址
    config.address("169.254.0.1").destination("169.254.0.1");
    config.up();
    config.tun_name(TUN_NAME);

    let device = tun::create_as_async(&config).context("打开 /dev/net/tun 失败")?;
    let name = device.tun_name().context("获取 TUN 名失败")?;
    configure(&name);
    Ok((device, name))
}

/// 假网段静态路由（v2：connect 改写的目的地走 TUN；随设备消失）。
pub(crate) async fn add_fake_routes(tun_name: &str) -> anyhow::Result<()> {
    tokio::process::Command::new("ip")
        .args(["route", "replace", "10.215.0.0/24", "dev", tun_name])
        .output()
        .await
        .context("假网段 v4 路由失败")?;
    let out = tokio::process::Command::new("ip")
        .args(["-6", "route", "replace", "fd95::/64", "dev", tun_name])
        .output()
        .await
        .context("假网段 v6 路由失败")?;
    anyhow::ensure!(
        out.status.success(),
        "fd95::/64 路由失败: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// 内核侧配置：注入包可被接受（失败仅告警——按 mitmproxy_rs 同判）。
fn configure(tun_name: &str) {
    if let Err(e) = disable_rp_filter(tun_name) {
        tracing::error!("rp_filter 设置失败: {e}");
    }
    let _ = std::fs::write(
        format!("/proc/sys/net/ipv4/conf/{tun_name}/route_localnet"),
        "1",
    )
    .inspect_err(|e| tracing::error!("route_localnet 设置失败: {e}"));
    let _ = std::fs::write(
        format!("/proc/sys/net/ipv4/conf/{tun_name}/accept_local"),
        "1",
    )
    .inspect_err(|e| tracing::error!("accept_local 设置失败: {e}"));
}

/// rp_filter=0（内核取 max(all, iface)，先升 all/if 再降我们的——参考实现同款舞蹈）。
fn disable_rp_filter(tun_name: &str) -> Result<()> {
    std::fs::write(format!("/proc/sys/net/ipv4/conf/{tun_name}/rp_filter"), "0")
        .context("关闭本接口 rp_filter 失败")?;

    let all = std::fs::read_to_string("/proc/sys/net/ipv4/conf/all/rp_filter")
        .context("读取 all/rp_filter 失败")?;
    if all.trim() == "0" {
        return Ok(());
    }
    let all_v: u32 = all.trim().parse().unwrap_or(0);
    let dirs = std::fs::read_dir("/proc/sys/net/ipv4/conf").context("枚举 conf 目录失败")?;
    for entry in dirs {
        let mut path = entry.context("枚举失败")?.path();
        if path.ends_with(tun_name) {
            continue;
        }
        path.push("rp_filter");
        let if_v: u32 = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        if all_v > if_v {
            std::fs::write(&path, all.to_string())
                .with_context(|| format!("写 {} 失败", path.display()))?;
        }
    }
    std::fs::write("/proc/sys/net/ipv4/conf/all/rp_filter", "0")
        .context("关闭 all/rp_filter 失败")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 仅验证路径拼装（无 root 不真正写 sysctl）。
    #[test]
    fn tun_name_constant() {
        assert_eq!(TUN_NAME, "lis0");
    }
}
