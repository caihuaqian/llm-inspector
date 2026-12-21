//! 126 号：本地根证书状态与 Node/Electron `NODE_EXTRA_CA_CERTS` 管理面 API。
//!
//! - `GET  /api/ca-trust`          查询本地根证书路径、指纹、系统钥匙串信任状态、launchctl 环境状态
//! - `POST /api/ca-trust/system`   显式触发系统钥匙串信任或移除信任
//! - `PUT  /api/ca-trust/node-env` 显式开启/关闭 `NODE_EXTRA_CA_CERTS` 会话环境注入并持久化

use std::path::Path;

use hyper::StatusCode;
use llm_inspector_tls_mitm::CaStore;
use llm_inspector_tls_mitm::trust::{
    CaTrustPrefs, get_launchctl_node_ca, is_system_ca_trusted, load_prefs, save_prefs,
    sync_node_ca_env, trust_system_ca, untrust_system_ca,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::admin::bump_mitm_bypass_clear;

#[derive(Deserialize)]
struct SystemTrustReq {
    trusted: bool,
}

#[derive(Deserialize)]
struct NodeEnvReq {
    enabled: bool,
}

pub(crate) fn snapshot(base: &Path) -> Result<Value, String> {
    let store = CaStore::new(base.join("ca"));
    let material = store
        .load_or_init()
        .map_err(|e| format!("加载/初始化本地 CA 失败: {e:#}"))?;
    let ca_pem = store.ca_pem();
    let expected = ca_pem.to_string_lossy().into_owned();
    let prefs = load_prefs(base);
    let launchctl_val = get_launchctl_node_ca();
    let node_env_active = launchctl_val.as_deref() == Some(expected.as_str());
    let custom_conflict = launchctl_val
        .as_deref()
        .filter(|v| !v.is_empty() && *v != expected)
        .map(str::to_string);

    let shell_export = if cfg!(target_os = "windows") {
        format!("$env:NODE_EXTRA_CA_CERTS=\"{}\"", ca_pem.display())
    } else {
        format!("export NODE_EXTRA_CA_CERTS=\"{}\"", ca_pem.display())
    };

    Ok(json!({
        "platform": std::env::consts::OS,
        "ca_pem": expected,
        "fingerprint": material.fingerprint(),
        "system_trusted": is_system_ca_trusted(&ca_pem),
        "inject_node_ca": prefs.inject_node_ca,
        "launchctl_value": launchctl_val,
        "node_env_active": node_env_active,
        "custom_conflict": custom_conflict,
        "shell_export": shell_export,
    }))
}

/// `GET /api/ca-trust`
pub(crate) fn get_ca_trust(base: &Path) -> (StatusCode, String) {
    match snapshot(base) {
        Ok(v) => (StatusCode::OK, v.to_string()),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": e }).to_string(),
        ),
    }
}

/// `POST /api/ca-trust/system`
pub(crate) fn set_system_trust(base: &Path, body: &[u8]) -> Result<Value, String> {
    let req: SystemTrustReq =
        serde_json::from_slice(body).map_err(|e| format!("JSON 非法: {e}"))?;
    let store = CaStore::new(base.join("ca"));
    let _ = store
        .load_or_init()
        .map_err(|e| format!("加载 CA 失败: {e:#}"))?;
    let ca_pem = store.ca_pem();

    if req.trusted {
        trust_system_ca(&ca_pem).map_err(|e| format!("{e:#}"))?;
        let _ = bump_mitm_bypass_clear(base);
    } else {
        untrust_system_ca(&ca_pem).map_err(|e| format!("{e:#}"))?;
        // 移除系统根证书信任时同步关闭并清理 NODE_EXTRA_CA_CERTS
        let _ = save_prefs(base, &CaTrustPrefs { inject_node_ca: false });
        let _ = sync_node_ca_env(&ca_pem, false);
    }

    snapshot(base)
}

/// `PUT /api/ca-trust/node-env`
pub(crate) fn set_node_env(base: &Path, body: &[u8]) -> Result<Value, String> {
    let req: NodeEnvReq = serde_json::from_slice(body).map_err(|e| format!("JSON 非法: {e}"))?;
    let store = CaStore::new(base.join("ca"));
    let _ = store
        .load_or_init()
        .map_err(|e| format!("加载 CA 失败: {e:#}"))?;
    let ca_pem = store.ca_pem();

    if let Some(conflict) =
        sync_node_ca_env(&ca_pem, req.enabled).map_err(|e| format!("{e:#}"))?
        && req.enabled
    {
        return Err(format!(
            "当前会话已自定义 NODE_EXTRA_CA_CERTS={conflict}，为避免覆盖您的现有配置未做修改"
        ));
    }

    save_prefs(
        base,
        &CaTrustPrefs {
            inject_node_ca: req.enabled,
        },
    )
    .map_err(|e| format!("保存 ca-trust.json 失败: {e:#}"))?;

    if req.enabled {
        // 开启 Node CA 后顺手清空此前因拒签触发的自动熔断缓存，方便重开应用后立即恢复观测
        let _ = bump_mitm_bypass_clear(base);
    }

    snapshot(base)
}
