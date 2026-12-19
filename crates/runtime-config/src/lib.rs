//! 48 号：运行配置 schema——serve 进程（写）与扩展进程 watcher（读）共用的
//! 单一事实源。仅数据结构与文件操作，无进程内副作用（watcher 在 capture-macos）。

use std::path::{Path, PathBuf};

use anyhow::Result;

pub mod mitm_bypass;
pub mod routes;
pub mod rules;
pub use mitm_bypass::{
    AutoTrippedSnapshot, BypassRule, BypassRuleSpec, CompiledBypassRule, MitmBypassApplied,
    MitmBypassClear, MitmBypassConfig, compile_bypass_rules, ensure_mitm_bypass, load_mitm_bypass,
    matches_bypass, mitm_bypass_applied_path, mitm_bypass_clear_path, mitm_bypass_path,
    normalize_host,
};
pub use routes::{
    AppliedDialect, ReloadTokens, RouteMatch, RouteRule, RouteTarget, RoutesApplied, RoutesConfig,
    StandardProtocol, ensure_routes, load_routes, remove_dialect_routes, routes_applied_path,
    routes_path, routes_reload_path, seed_dialect_routes, upsert_dialect_route,
};
pub use rules::{
    CompiledRule, FilterRule, FilterSpec, ProcInput, RuleMode, compile_rules, rules_claim,
    rules_claim_proc,
};

/// 运行配置（JSON 落盘形态）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RuntimeConfig {
    pub version: u64,
    /// 53 号：结构化规则（untagged——旧裸字符串配置仍可读，迁移为 path 子串）
    pub filters: Vec<FilterSpec>,
    /// sample | full | off（33 号 UnknownPolicy 的字符串形态——策略枚举在
    /// trace-store，这里保持 schema 独立、进程两端都能反序列化）
    pub unknown: String,
    pub redact: bool,
    pub record_host: String,
    /// 107 号起只是兼容字段：已安装的 macOS SystemExtension 还按旧 schema 读这份文件，
    /// 所以留着可读可写；宿主不再读它——方言与路由的启停开关是 `routes.json` 里的 `enabled`
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PluginPref>,
}

/// 107 号：兼容保留。路由表（`routes` 模块）接管了它的全部职责
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PluginPref {
    pub id: String,
    pub enabled: bool,
    /// 显式重载令牌：serve 每次「重新加载」+1 → watcher 同源也强制换引擎
    #[serde(default)]
    pub reload_token: u64,
}

/// applied.json 的插件条目。107 号起恒为空列表（字段留着兼容旧前端）；
/// 方言的装载状态在 `routes.applied.json` 里，见 `routes::AppliedDialect`。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AppliedPlugin {
    pub id: String,
    pub name: String,
    pub api_version: u32,
    pub domains: String,
    pub enabled: bool,
    pub loaded: bool,
    pub error: Option<String>,
}

/// watcher 应用成功后的回执（serve 读给前端做「已生效」展示）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Applied {
    pub version: u64,
    pub applied_at: u64,
    pub filters: Vec<FilterSpec>,
    pub unknown: String,
    pub redact: bool,
    pub record_host: String,
    pub plugins: Vec<AppliedPlugin>,
}

pub fn config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("runtime-config.json")
}

pub fn applied_path(data_dir: &Path) -> PathBuf {
    data_dir.join("runtime-config.applied.json")
}

/// 原子写（tmp + rename——serve 与 watcher 并发读写不撕裂）。
pub fn atomic_write(path: &Path, content: &str) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// 读配置（缺失 → None；坏 JSON → Err——调用方要如实报，不静默用默认）。
pub fn load(path: &Path) -> Result<Option<RuntimeConfig>> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_str(&text)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_atomic_write() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RuntimeConfig {
            version: 2,
            filters: vec![
                FilterSpec::Str("codex".into()),
                FilterSpec::Str("!slack".into()),
            ],
            unknown: "full".into(),
            redact: false,
            record_host: String::new(),
            plugins: vec![PluginPref {
                id: "web-gemini".into(),
                enabled: true,
                reload_token: 3,
            }],
        };
        let p = config_path(dir.path());
        atomic_write(&p, &serde_json::to_string(&cfg).unwrap()).unwrap();
        let back: RuntimeConfig =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(back.filters, cfg.filters);
        assert_eq!(back.plugins[0].reload_token, 3);
        assert_eq!(load(&p).unwrap().unwrap().unknown, "full");
    }
}
