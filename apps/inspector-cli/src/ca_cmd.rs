//! CA 生命周期四动作（09 号）。
//!
//! 红线（Plan.md §11）：**绝不静默修改系统信任**——trust/untrust 只在本文件
//! 被用户显式执行对应子命令时调用；代码中不存在任何自动信任路径。

use anyhow::{Context, Result, bail};
use llm_inspector_tls_mitm::CaStore;

pub fn init(store: &CaStore) -> Result<()> {
    let material = store.init_at()?;
    println!("CA 已生成：{}", store.ca_pem().display());
    println!("指纹（SHA-256）：{}", material.fingerprint());
    println!("私钥：{}（权限 0600）", store.dir.join("ca.key").display());
    println!("下一步（显式操作）：llm-inspector ca trust");
    Ok(())
}

pub fn show(store: &CaStore) -> Result<()> {
    let material = store.load_at()?;
    println!("CA 证书：{}", store.ca_pem().display());
    println!("指纹（SHA-256）：{}", material.fingerprint());
    #[cfg(target_os = "macos")]
    {
        let status = trust_probe(store);
        println!("系统信任探测：{status}");
    }
    #[cfg(not(target_os = "macos"))]
    println!("系统信任探测：当前仅支持 macOS");
    Ok(())
}

/// 信任本地 CA（仅 macOS；用户域 keychain，免 sudo）。
pub fn trust(store: &CaStore) -> Result<()> {
    let _ = store.load_at().context("加载 CA 失败（先 ca init？）")?;
    #[cfg(target_os = "macos")]
    {
        let keychain = format!(
            "{}/Library/Keychains/login.keychain-db",
            std::env::var("HOME")?
        );
        let pem = store.ca_pem();
        let status = std::process::Command::new("security")
            .args(["add-trusted-cert", "-r", "trustRoot", "-k", &keychain])
            .arg(&pem)
            .status()
            .context("执行 security 失败")?;
        if status.success() {
            println!("已信任（用户域）：{}", pem.display());
            Ok(())
        } else {
            bail!("security add-trusted-cert 失败（exit {:?}）", status.code())
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        bail!("ca trust 当前仅支持 macOS")
    }
}

/// 取消信任。
pub fn untrust(store: &CaStore) -> Result<()> {
    let _ = store.load_at().context("加载 CA 失败（先 ca init？）")?;
    #[cfg(target_os = "macos")]
    {
        let pem = store.ca_pem();
        let status = std::process::Command::new("security")
            .args(["remove-trusted-cert"])
            .arg(&pem)
            .status()
            .context("执行 security 失败")?;
        if status.success() {
            println!("已取消信任：{}", pem.display());
            Ok(())
        } else {
            // 常见于本就未信任
            bail!(
                "security remove-trusted-cert 失败（exit {:?}）——若本就未信任可忽略",
                status.code()
            )
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        bail!("ca untrust 当前仅支持 macOS")
    }
}

#[cfg(target_os = "macos")]
fn trust_probe(store: &CaStore) -> String {
    let out = std::process::Command::new("security")
        .args(["verify-cert", "-c"])
        .arg(store.ca_pem())
        .output();
    match out {
        Ok(o) if o.status.success() => "已信任（verify-cert 通过）".into(),
        Ok(_) => "未信任".into(),
        Err(e) => format!("探测失败：{e}"),
    }
}
