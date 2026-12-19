//! 126 号：本地根证书显式信任与 Node/Electron 桌面会话 `NODE_EXTRA_CA_CERTS` 托管。
//!
//! 红线：
//! - **绝不静默修改系统钥匙串信任**——`trust_system_ca` / `untrust_system_ca` 仅在用户显式点击/执行命令时调用；
//! - `NODE_EXTRA_CA_CERTS` 仅在用户在设置页显式开启 `inject_node_ca` 开关后通过 `launchctl setenv` 维持；
//! - 若用户自身已将 `NODE_EXTRA_CA_CERTS` 设为其他自定义证书路径，如实回报冲突，绝不覆盖或误删。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaTrustPrefs {
    /// 是否为 macOS GUI 桌面会话注入 `launchctl setenv NODE_EXTRA_CA_CERTS <ca.pem>`
    #[serde(default)]
    pub inject_node_ca: bool,
}

pub fn prefs_path(data_dir: &Path) -> PathBuf {
    data_dir.join("ca-trust.json")
}

pub fn load_prefs(data_dir: &Path) -> CaTrustPrefs {
    std::fs::read_to_string(prefs_path(data_dir))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save_prefs(data_dir: &Path, prefs: &CaTrustPrefs) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let path = prefs_path(data_dir);
    let tmp = path.with_extension("json.tmp");
    let text = serde_json::to_string_pretty(prefs)?;
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// 纯函数判定：给定当前 `launchctl` 值、目标 `ca.pem` 与期望开关，决定应执行什么动作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvAction {
    Set(String),
    Unset,
    Noop,
    ConflictCustom(String),
}

pub fn decide_node_env_action(
    current: Option<&str>,
    ca_pem: &Path,
    enabled: bool,
) -> EnvAction {
    let expected = ca_pem.to_string_lossy().into_owned();
    match current.map(str::trim).filter(|s| !s.is_empty()) {
        Some(cur) if cur != expected => EnvAction::ConflictCustom(cur.to_string()),
        Some(_) if enabled => EnvAction::Set(expected),
        Some(_) => EnvAction::Unset,
        None if enabled => EnvAction::Set(expected),
        None => EnvAction::Noop,
    }
}

pub fn is_system_ca_trusted(ca_pem: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        if !ca_pem.exists() {
            return false;
        }
        std::process::Command::new("security")
            .args(["verify-cert", "-c"])
            .arg(ca_pem)
            .output()
            .is_ok_and(|o| o.status.success())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ca_pem;
        false
    }
}

/// 显式信任本地根证书（用户域 login.keychain-db，免 sudo，系统自行弹密码/指纹确认框）。
pub fn trust_system_ca(ca_pem: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let keychain = format!(
            "{}/Library/Keychains/login.keychain-db",
            std::env::var("HOME").context("无法获取 HOME 目录")?
        );
        let status = std::process::Command::new("security")
            .args(["add-trusted-cert", "-r", "trustRoot", "-k", &keychain])
            .arg(ca_pem)
            .status()
            .context("执行 security add-trusted-cert 失败")?;
        if status.success() {
            Ok(())
        } else {
            bail!(
                "信任根证书未完成（exit {:?}，可能取消了系统授权弹窗）",
                status.code()
            )
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ca_pem;
        bail!("当前仅支持在 macOS 设置页直接写入钥匙串信任")
    }
}

/// 显式移除本地根证书信任。
pub fn untrust_system_ca(ca_pem: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        if !is_system_ca_trusted(ca_pem) {
            return Ok(());
        }
        let status = std::process::Command::new("security")
            .args(["remove-trusted-cert"])
            .arg(ca_pem)
            .status()
            .context("执行 security remove-trusted-cert 失败")?;
        if status.success() {
            Ok(())
        } else {
            bail!("移除根证书信任失败（exit {:?}）", status.code())
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = ca_pem;
        bail!("当前仅支持在 macOS 设置页直接移除钥匙串信任")
    }
}

pub fn get_launchctl_node_ca() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("launchctl")
            .args(["getenv", "NODE_EXTRA_CA_CERTS"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!val.is_empty()).then_some(val)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// 同步 macOS `launchctl` 会话中的 `NODE_EXTRA_CA_CERTS`。
/// 若存在用户自定义的其他路径，返回 `Ok(Some(custom_path))` 且不改写。
pub fn sync_node_ca_env(ca_pem: &Path, enabled: bool) -> Result<Option<String>> {
    #[cfg(target_os = "macos")]
    {
        let cur = get_launchctl_node_ca();
        match decide_node_env_action(cur.as_deref(), ca_pem, enabled) {
            EnvAction::ConflictCustom(custom) => Ok(Some(custom)),
            EnvAction::Set(val) => {
                let status = std::process::Command::new("launchctl")
                    .args(["setenv", "NODE_EXTRA_CA_CERTS", &val])
                    .status()
                    .context("执行 launchctl setenv 失败")?;
                if !status.success() {
                    bail!("launchctl setenv 返回非零状态：{:?}", status.code());
                }
                Ok(None)
            }
            EnvAction::Unset => {
                let status = std::process::Command::new("launchctl")
                    .args(["unsetenv", "NODE_EXTRA_CA_CERTS"])
                    .status()
                    .context("执行 launchctl unsetenv 失败")?;
                if !status.success() {
                    bail!("launchctl unsetenv 返回非零状态：{:?}", status.code());
                }
                Ok(None)
            }
            EnvAction::Noop => Ok(None),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (ca_pem, enabled);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_roundtrip_and_default_false() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_prefs(dir.path()), CaTrustPrefs { inject_node_ca: false });
        save_prefs(dir.path(), &CaTrustPrefs { inject_node_ca: true }).unwrap();
        assert_eq!(load_prefs(dir.path()), CaTrustPrefs { inject_node_ca: true });
    }

    #[test]
    fn never_clobbers_user_custom_node_extra_ca_certs() {
        let ca = Path::new("/Users/alice/.llm-inspector/ca/ca.pem");
        assert_eq!(
            decide_node_env_action(None, ca, true),
            EnvAction::Set(ca.display().to_string())
        );
        assert_eq!(decide_node_env_action(None, ca, false), EnvAction::Noop);
        assert_eq!(
            decide_node_env_action(Some("/Users/alice/.llm-inspector/ca/ca.pem"), ca, false),
            EnvAction::Unset
        );
        // 用户自定义的其他 CA 路径：无论开还是关都绝不覆盖或删除
        assert_eq!(
            decide_node_env_action(Some("/etc/corp/root.pem"), ca, true),
            EnvAction::ConflictCustom("/etc/corp/root.pem".into())
        );
        assert_eq!(
            decide_node_env_action(Some("/etc/corp/root.pem"), ca, false),
            EnvAction::ConflictCustom("/etc/corp/root.pem".into())
        );
    }
}
