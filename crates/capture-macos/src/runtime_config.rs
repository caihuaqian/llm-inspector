//! 48 号：运行时配置——监听目标 / 未知流量策略 / 插件启停与热重载。
//!
//! 单一事实源：`<data_dir>/runtime-config.json`（serve 进程写，扩展进程的
//! watcher 线程消费）。生效回执：`runtime-config.applied.json`（watcher 应用
//! 成功后写回，serve 读给前端做「已生效」展示——不拿保存当生效）。
//!
//! 生效边界（工单 §三）：
//! - 监听规则：只影响**之后新建**的连接（Swift handleNewFlow 每流经 FFI 读
//!   当前规则）；已接管连接自然完成，不断开。
//! - 未知流量策略：写线程在事件边界应用；样本一次性落盘，不存在半份。
//! - 插件：源未变复用引擎（在途会话不换 JS）；源变更/显式重载 → 老引擎退休，
//!   其会话按原版本收尾后释放；禁用 → 不再匹配新请求。
//!
//! CLI/持久化优先序（§四）：`lis_start_ex` 传入的启动参数在**文件缺失**时
//! 落盘为初始配置；文件存在则以文件为准（AppMain 启动时会用文件补默认值，
//! 显式 CLI 参数由宿主 converge 进文件——两个来源不打架）。

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use llm_inspector_trace_store::SamplesCfg;
pub use llm_inspector_runtime_config::{
    applied_path, atomic_write, config_path, load, Applied, AppliedPlugin, PluginPref,
    RuntimeConfig,
};

/// schema 在 runtime-config crate（进程间共享），策略换算是本进程的扩展。
pub trait ConfigPolicyExt {
    fn policy(&self) -> llm_inspector_trace_store::UnknownPolicy;
    fn samples_cfg(&self) -> SamplesCfg;
}

impl ConfigPolicyExt for RuntimeConfig {
    fn policy(&self) -> llm_inspector_trace_store::UnknownPolicy {
        match self.unknown.as_str() {
            "full" => llm_inspector_trace_store::UnknownPolicy::Full,
            "off" => llm_inspector_trace_store::UnknownPolicy::Off,
            _ => llm_inspector_trace_store::UnknownPolicy::Sample,
        }
    }

    fn samples_cfg(&self) -> SamplesCfg {
        SamplesCfg {
            policy: self.policy(),
            redact: self.redact,
            record_host: if self.record_host.is_empty() { None } else { Some(self.record_host.clone()) },
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Swift 过滤决策读取点（handleNewFlow 每流调用 version 比对，变了才重拉）。
pub struct FilterState {
    pub version: u64,
    pub filters: Vec<String>,
}

pub struct SharedState {
    pub filters: RwLock<FilterState>,
}

impl SharedState {
    pub fn new(initial: Vec<String>) -> Self {
        Self {
            filters: RwLock::new(FilterState { version: 0, filters: initial }),
        }
    }
}

/// 启动收敛（§四优先序——两个来源不打架）：
/// - 文件缺失 → 启动参数落盘为初始配置；
/// - 文件存在 → **启动参数权威**（AppMain 已把「显式 CLI 参数或文件缺省值」
///   汇聚进 providerConfiguration）：filters/unknown/redact/record_host 用
///   启动值覆写，插件偏好沿文件，version +1 原子写回。运行期 watcher 只认
///   文件（PUT 通道），下次启动再汇聚——三级来源单一方向，无互相覆盖。
pub fn ensure_initial(data_dir: &Path, boot: &RuntimeConfig) -> anyhow::Result<RuntimeConfig> {
    match load(&config_path(data_dir))? {
        None => {
            let json = serde_json::to_string_pretty(boot)?;
            atomic_write(&config_path(data_dir), &json)?;
            Ok(boot.clone())
        }
        Some(saved) => {
            let mut merged = boot.clone();
            merged.plugins = saved.plugins;
            merged.version = saved.version + 1;
            let json = serde_json::to_string_pretty(&merged)?;
            atomic_write(&config_path(data_dir), &json)?;
            Ok(merged)
        }
    }
}

/// 起热重载 watcher 线程（2 秒轮询配置文件 + dialects 目录）。
///
/// 消费端都在本进程：FILTERS（Swift 经 FFI 读）、Store 写线程（事件通道）、
/// SharedV4（观察者持读）。每次变更成功应用后写 applied.json 回执。
#[allow(clippy::too_many_arguments)]
pub fn spawn_watcher(
    data_dir: PathBuf,
    shared: std::sync::Arc<SharedState>,
    store: llm_inspector_trace_store::Store,
    v4: Option<llm_inspector_transport::observe::v4::SharedV4>,
) {
    std::thread::Builder::new()
        .name("lis-runtime-config".into())
        .spawn(move || {
            let mut last_version = u64::MAX; // 首轮必应用
            let mut last_tokens: std::collections::HashMap<String, u64> = Default::default();
            let mut last_sources: std::collections::HashMap<String, u64> = Default::default();
            let mut last_dir_mtime_key = 0u128;
            let dir = data_dir.clone();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                watch_tick(
                    &dir,
                    &shared,
                    &store,
                    &v4,
                    &mut last_version,
                    &mut last_tokens,
                    &mut last_sources,
                    &mut last_dir_mtime_key,
                );
            }
        })
        .ok();
}

#[allow(clippy::too_many_arguments)]
fn watch_tick(
    data_dir: &Path,
    shared: &std::sync::Arc<SharedState>,
    store: &llm_inspector_trace_store::Store,
    v4: &Option<llm_inspector_transport::observe::v4::SharedV4>,
    last_version: &mut u64,
    last_tokens: &mut std::collections::HashMap<String, u64>,
    last_sources: &mut std::collections::HashMap<String, u64>,
    last_dir_mtime_key: &mut u128,
) {
    let cfg = match load(&config_path(data_dir)) {
        Ok(Some(c)) => c,
        Ok(None) => return, // 无配置 = 维持现状（不伪造默认）
        Err(e) => {
            tracing::warn!(error = %e, "48 号：runtime-config.json 解析失败（维持上一版）");
            return;
        }
    };
    // 三闸判变：版本号 / 插件令牌 / dialects 目录 mtime——全静默才免扫描
    // （load_dir 每轮做会刷「方言已装载」日志并读全部 JS，2s 一次不可接受）
    let dir_key = data_dir
        .join("dialects")
        .metadata()
        .and_then(|m| m.modified())
        .map(|t| t
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0))
        .unwrap_or(0);
    let tokens_now: std::collections::HashMap<String, u64> =
        cfg.plugins.iter().map(|p| (p.id.clone(), p.reload_token)).collect();
    if cfg.version == *last_version
        && tokens_now == *last_tokens
        && dir_key == *last_dir_mtime_key
    {
        return;
    }
    *last_dir_mtime_key = dir_key;
    // 插件源码/令牌变化检测（过闸后才扫目录）
    let registry = llm_inspector_dialect_js::Registry::load_dir(&data_dir.join("dialects"));
    let sources: Vec<(llm_inspector_dialect_js::DialectMeta, String)> = registry.v4_sources();
    let mut sources_changed = false;
    let mut force_ids: Vec<String> = Vec::new();
    {
        let mut hashes: std::collections::HashMap<String, u64> = Default::default();
        for (meta, src) in &sources {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            src.hash(&mut h);
            hashes.insert(meta.id.clone(), h.finish());
        }
        for (id, h) in &hashes {
            if last_sources.get(id) != Some(h) {
                sources_changed = true;
            }
        }
        for (id, tok) in cfg.plugins.iter().map(|p| (&p.id, p.reload_token)) {
            if last_tokens.get(id) != Some(&tok) {
                force_ids.push(id.clone());
            }
        }
        *last_sources = hashes;
        *last_tokens = cfg.plugins.iter().map(|p| (p.id.clone(), p.reload_token)).collect();
    }

    if cfg.version == *last_version && !sources_changed && force_ids.is_empty() {
        return;
    }
    *last_version = cfg.version;

    // 1) 监听规则（Swift 每流经 FFI 读；只影响新连接）
    if let Ok(mut f) = shared.filters.write() {
        f.version += 1;
        f.filters = cfg.filters.clone();
        tracing::info!(version = f.version, rules = ?f.filters, "48 号：监听规则已更新（对之后的新连接生效）");
    }

    // 2) 未知流量策略（写线程事件边界应用）
    store.set_samples_cfg(cfg.samples_cfg());

    // 3) 插件启停/重载（enabled 缺省 = 启用；error 插件保留在 applied 名单）
    let mut applied_plugins: Vec<AppliedPlugin> = Vec::new();
    if let Some(v4) = v4 {
        let mut fresh = Vec::new();
        for (meta, src) in &sources {
            let pref = cfg.plugins.iter().find(|p| &p.id == &meta.id);
            let enabled = pref.map(|p| p.enabled).unwrap_or(true);
            let domains = meta
                .r#match
                .iter()
                .flat_map(|m| m.hosts.iter().cloned())
                .collect::<Vec<_>>()
                .join(",");
            if enabled {
                match llm_inspector_transport::observe::V4Dialect::start(meta.clone(), src) {
                    Ok(d) => fresh.push(d),
                    Err(e) => applied_plugins.push(AppliedPlugin {
                        id: meta.id.clone(),
                        name: meta.provider.clone(),
                        api_version: meta.api_version,
                        domains,
                        enabled,
                        loaded: false,
                        error: Some(format!("引擎启动失败：{e}")),
                    }),
                }
            }
        }
        if let Ok(mut g) = v4.write() {
            let (alive, retired) = g.reload_with_force(fresh, &force_ids);
            tracing::info!(alive, retired, "48 号：方言集已重载（在途会话按原版本收尾）");
        }
    }
    // 补全成功插件的条目（loaded=true 的从重载结果推导不了 meta——直接由 sources 补）
    for (meta, _) in &sources {
        let pref = cfg.plugins.iter().find(|p| &p.id == &meta.id);
        let enabled = pref.map(|p| p.enabled).unwrap_or(true);
        let already = applied_plugins.iter().any(|p| p.id == meta.id);
        if !already && enabled {
            applied_plugins.push(AppliedPlugin {
                id: meta.id.clone(),
                name: meta.provider.clone(),
                api_version: meta.api_version,
                domains: meta
                    .r#match
                    .iter()
                    .flat_map(|m| m.hosts.iter().cloned())
                    .collect::<Vec<_>>()
                    .join(","),
                enabled: true,
                loaded: true,
                error: None,
            });
        } else if !already {
            applied_plugins.push(AppliedPlugin {
                id: meta.id.clone(),
                name: meta.provider.clone(),
                api_version: meta.api_version,
                domains: String::new(),
                enabled: false,
                loaded: false,
                error: None,
            });
        }
    }

    // 4) 回执（applied.json——serve 读给前端「已生效」）
    let applied = Applied {
        version: cfg.version,
        applied_at: now_ms(),
        filters: cfg.filters,
        unknown: cfg.unknown,
        redact: cfg.redact,
        record_host: cfg.record_host,
        plugins: applied_plugins,
    };
    if let Err(e) = atomic_write(
        &applied_path(data_dir),
        &serde_json::to_string_pretty(&applied).unwrap_or_default(),
    ) {
        tracing::warn!(error = %e, "48 号：applied.json 写回失败");
    }
}

// ---------- Swift FFI（过滤决策热读取） ----------

/// 当前过滤配置版本号（Swift 缓存比对，变了才重拉 JSON）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_filters_version() -> u64 {
    SHARED
        .get()
        .and_then(|s| s.filters.read().ok())
        .map(|f| f.version)
        .unwrap_or(0)
}

/// 当前过滤规则（JSON 数组字符串；调用方用 lis_free_cstring 释放）。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_current_filters_json() -> *mut libc::c_char {
    let json = SHARED
        .get()
        .and_then(|s| s.filters.read().ok())
        .map(|f| serde_json::to_string(&f.filters).unwrap_or_else(|_| "[]".into()))
        .unwrap_or_else(|| "[]".into());
    let c = std::ffi::CString::new(json).unwrap_or_else(|_| std::ffi::CString::new("[]").unwrap());
    c.into_raw()
}

/// 释放 lis_current_filters_json 返回的字符串。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_free_cstring(s: *mut libc::c_char) {
    if !s.is_null() {
        drop(unsafe { std::ffi::CString::from_raw(s) });
    }
}

static SHARED: std::sync::OnceLock<std::sync::Arc<SharedState>> = std::sync::OnceLock::new();

/// 注册全局过滤状态（LisRuntime 启动时调用一次；FFI 读这里）。
pub fn install_shared_filters(shared: std::sync::Arc<SharedState>) {
    let _ = SHARED.set(shared);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// 优先序：文件缺失 → 启动参数落盘；再次 ensure 读回同一份。
    #[test]
    fn ensure_initial_persists_and_reuses() {
        let dir = tmpdir();
        let boot = RuntimeConfig {
            version: 1,
            filters: vec!["codex".into()],
            unknown: "sample".into(),
            redact: false,
            record_host: String::new(),
            plugins: vec![PluginPref { id: "keep".into(), enabled: false, reload_token: 0 }],
        };
        let saved = ensure_initial(dir.path(), &boot).unwrap();
        assert_eq!(saved.filters, vec!["codex"]);
        // 文件已存在 → 再 ensure 不覆盖
        let again = ensure_initial(dir.path(), &RuntimeConfig {
            version: 9,
            filters: vec!["other".into()],
            unknown: "full".into(),
            redact: true,
            record_host: "x".into(),
            plugins: vec![],
        }).unwrap();
        assert_eq!(again.filters, vec!["other"], "启动参数（已含文件缺省汇聚）权威覆写");
        assert_eq!(again.plugins.len(), 1, "插件偏好沿文件保留");
        assert_eq!(again.version, 2, "版本推进");
    }

    /// 策略映射 + SamplesCfg 换算。
    #[test]
    fn policy_and_cfg_mapping() {
        let cfg = RuntimeConfig {
            version: 1,
            filters: vec![],
            unknown: "off".into(),
            redact: true,
            record_host: "api.x.com".into(),
            plugins: vec![],
        };
        assert_eq!(
            cfg.policy(),
            llm_inspector_trace_store::UnknownPolicy::Off
        );
        let sc = cfg.samples_cfg();
        assert!(sc.redact);
        assert_eq!(sc.record_host.as_deref(), Some("api.x.com"));
    }

    /// watcher 单轮：配置变更 → filters 版本递增 + applied.json 回执。
    #[test]
    fn watch_tick_applies_and_receipts() {
        let dir = tmpdir();
        let shared = std::sync::Arc::new(SharedState::new(vec!["boot".into()]));
        let store_dir = tempfile::tempdir().unwrap();
        let store = llm_inspector_trace_store::Store::open(store_dir.path()).unwrap();
        let cfg = RuntimeConfig {
            version: 3,
            filters: vec!["agy".into(), "!slack".into()],
            unknown: "full".into(),
            redact: false,
            record_host: String::new(),
            plugins: vec![],
        };
        atomic_write(&config_path(dir.path()), &serde_json::to_string(&cfg).unwrap()).unwrap();
        let mut lv = u64::MAX;
        let mut lt = Default::default();
        let mut ls = Default::default();
        let mut lm = 0u128;
        watch_tick(dir.path(), &shared, &store, &None, &mut lv, &mut lt, &mut ls, &mut lm);
        assert_eq!(shared.filters.read().unwrap().version, 1);
        assert_eq!(shared.filters.read().unwrap().filters, vec!["agy", "!slack"]);
        let applied: Applied =
            serde_json::from_str(&std::fs::read_to_string(applied_path(dir.path())).unwrap())
                .unwrap();
        assert_eq!(applied.version, 3);
        assert_eq!(applied.unknown, "full");
        // 坏 JSON：维持现状（版本不动）
        atomic_write(&config_path(dir.path()), "{broken").unwrap();
        let before = shared.filters.read().unwrap().version;
        watch_tick(dir.path(), &shared, &store, &None, &mut lv, &mut lt, &mut ls, &mut lm);
        assert_eq!(shared.filters.read().unwrap().version, before, "坏配置不应用");
    }
}
