//! CA 生命周期四动作（09 号）。
//!
//! 红线（Plan.md §11）：**绝不静默修改系统信任**——trust/untrust 只在本文件
//! 被用户显式执行对应子命令时调用；代码中不存在任何自动信任路径。

use anyhow::{Context, Result};
use llm_inspector_tls_mitm::CaStore;
use llm_inspector_tls_mitm::trust::{is_system_ca_trusted, trust_system_ca, untrust_system_ca};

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
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let status = if is_system_ca_trusted(&store.ca_pem()) {
            "已信任"
        } else {
            "未信任"
        };
        println!("系统信任探测：{status}");
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    println!("系统信任探测：当前仅支持 macOS / Windows");
    Ok(())
}

/// 信任本地 CA（macOS 用户域 keychain / Windows CurrentUser\Root）。
pub fn trust(store: &CaStore) -> Result<()> {
    let _ = store.load_at().context("加载 CA 失败（先 ca init？）")?;
    let pem = store.ca_pem();
    trust_system_ca(&pem)?;
    println!("已信任（当前用户域）：{}", pem.display());
    Ok(())
}

/// 取消信任。
pub fn untrust(store: &CaStore) -> Result<()> {
    let _ = store.load_at().context("加载 CA 失败（先 ca init？）")?;
    let pem = store.ca_pem();
    untrust_system_ca(&pem)?;
    println!("已取消信任：{}", pem.display());
    Ok(())
}
