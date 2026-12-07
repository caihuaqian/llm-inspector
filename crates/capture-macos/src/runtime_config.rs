//! 48/52/53 号：运行时配置——监听目标 / 未知流量策略 / 插件启停与热重载。
//!
//! 单一事实源：`<data_dir>/runtime-config.json`（serve 进程写，扩展进程的
//! watcher 线程消费）。生效回执：`runtime-config.applied.json`（watcher 应用
//! 成功后写回，serve 读给前端做「已生效」展示——不拿保存当生效）。
//!
//! 53 号起**匹配收进 Rust 单引擎**：Swift handleNewFlow 经 FFI `lis_should_claim`
//! 判定接管；52 号观测闸（`should_observe`）复用同一函数与同一份编译缓存——
//! 一份规则、一个引擎、一处求值，"Swift 说接管、Rust 说别观测"结构上不可能。
//!
//! 生效边界（51 号定案 + 52 号观测维度）：
//! - 接管：只在连接建立时判定（每流一次，定死不变）
//! - 观测：已接管连接的每个新请求开始时判一次（规则移除后 → 仅转发）
//! - 未知流量策略：写线程事件边界应用；样本一次性落盘，不存在半份
//! - 插件：源未变复用引擎（在途会话不换 JS）；源变更/显式重载 → 老引擎退休

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::RwLock;

use llm_inspector_runtime_config::rules::{compile_rules, rules_claim, CompiledRule};
use llm_inspector_trace_store::SamplesCfg;
pub use llm_inspector_runtime_config::{
    applied_path, atomic_write, config_path, load, Applied, AppliedPlugin, FilterSpec, PluginPref,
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

/// 接管判定（handleNewFlow）与观测闸（52 号）共用的规则状态。
pub struct FilterState {
    pub version: u64,
    pub compiled: Vec<CompiledRule>,
    pub specs: Vec<FilterSpec>,
}

pub struct SharedState {
    pub filters: RwLock<FilterState>,
}

impl SharedState {
    /// 编译失败 → 空规则（= 全拒，红线安全侧）。启动路径在 ensure 前已校验，
    /// watcher 路径对坏规则走"维持上一版"，此处是最后防线。
    pub fn new(initial: &[FilterSpec]) -> Self {
        let compiled = compile_rules(initial).unwrap_or_default();
        Self {
            filters: RwLock::new(FilterState { version: 0, compiled, specs: initial.to_vec() }),
        }
    }
}

/// 36 号仪表（53 号从 Swift 迁入）：claim 计数——心跳读取。
/// dlsym 方案已废（dead-strip 拿不到 Swift 符号导致 0/0 假读数）。
static CLAIM_ACC: AtomicI64 = AtomicI64::new(0);
static CLAIM_REJ: AtomicI64 = AtomicI64::new(0);

/// 接管判定：Swift handleNewFlow 每流一次（含计数）。
pub fn should_claim(pid: u32, path: &str) -> bool {
    let hit = SHARED
        .get()
        .and_then(|s| s.filters.read().ok())
        .map(|f| rules_claim(&f.compiled, pid, path))
        .unwrap_or(false); // 无状态 = 全拒（红线）
    if hit {
        CLAIM_ACC.fetch_add(1, Ordering::Relaxed);
    } else {
        CLAIM_REJ.fetch_add(1, Ordering::Relaxed);
    }
    hit
}

/// 52 号观测闸：已接管连接的每个新请求开始时判一次（与接管同一规则表）。
/// （pipeline 的 ObsGate 回调签名要求自由函数）
pub fn should_observe_public(pid: u32, path: &str) -> bool {
    should_observe(pid, path)
}

fn should_observe(pid: u32, path: &str) -> bool {
    SHARED
        .get()
        .and_then(|s| s.filters.read().ok())
        .map(|f| rules_claim(&f.compiled, pid, path))
        .unwrap_or(false)
}

/// 心跳读数（acc, rej）。
pub fn claim_stats() -> (i64, i64) {
    (
        CLAIM_ACC.load(Ordering::Relaxed),
        CLAIM_REJ.load(Ordering::Relaxed),
    )
}

/// 53 号：显式 CLI 覆盖（Swift 只转发显式参数——缺省键不出现）。
#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub filters: Option<Vec<FilterSpec>>,
    pub unknown: Option<String>,
    pub redact: Option<bool>,
    pub record_host: Option<String>,
}

/// 启动收敛（§四优先序——单一方向不打架）：
/// 显式 CLI 参数 > 已保存配置 > 默认值。合并结果落盘（version 推进）。
/// **红线**：合并后 filters 为空 → Err（无过滤 capture 拒绝启动）。
pub fn ensure_initial(data_dir: &Path, cli: &CliOverrides) -> anyhow::Result<RuntimeConfig> {
    let saved = load(&config_path(data_dir))?;
    let mut merged = saved.clone().unwrap_or_else(|| RuntimeConfig {
        version: 0,
        filters: vec![],
        unknown: "sample".into(),
        redact: false,
        record_host: String::new(),
        plugins: vec![],
    });
    if let Some(f) = &cli.filters {
        merged.filters = f.clone();
    }
    if let Some(u) = &cli.unknown {
        merged.unknown = u.clone();
    }
    if let Some(r) = cli.redact {
        merged.redact = r;
    }
    if let Some(h) = &cli.record_host {
        merged.record_host = h.clone();
    }
    if let Some(s) = &saved {
        merged.plugins = s.plugins.clone(); // 插件偏好沿文件
    }
    // 红线 + 规则合法性（坏正则在启动期就拒绝，不带病上岗）
    compile_rules(&merged.filters)
        .map_err(|e| anyhow::anyhow!("监听规则非法：{e}"))?;
    if merged.filters.is_empty() {
        anyhow::bail!("监听目标为空（无过滤 capture 拒绝启动——红线）");
    }
    merged.version = saved.map(|s| s.version + 1).unwrap_or(1);
    let json = serde_json::to_string_pretty(&merged)?;
    atomic_write(&config_path(data_dir), &json)?;
    Ok(merged)
}

/// 起热重载 watcher 线程（2 秒轮询配置文件 + dialects 目录）。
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
            tracing::warn!(error = %e, "runtime-config.json 解析失败（维持上一版）");
            return;
        }
    };
    // 三闸判变：版本号 / 插件令牌 / dialects 目录 mtime——全静默才免扫描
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
    // 坏规则（如手改文件的非法正则）：整单维持上一版（不半应用）
    let compiled = match compile_rules(&cfg.filters) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "监听规则编译失败（维持上一版）");
            return;
        }
    };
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

    // 1) 监听规则（接管判定 + 52 号观测闸共用；只影响新连接的接管）
    if let Ok(mut f) = shared.filters.write() {
        f.version += 1;
        f.compiled = compiled;
        f.specs = cfg.filters.clone();
        tracing::info!(version = f.version, rules = ?f.specs, "监听规则已更新（接管对新连接生效；已接管连接的新请求按观测闸）");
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
            tracing::info!(alive, retired, "方言集已重载（在途会话按原版本收尾）");
        }
    }
    for (meta, _) in &sources {
        let pref = cfg.plugins.iter().find(|p| &p.id == &meta.id);
        let enabled = pref.map(|p| p.enabled).unwrap_or(true);
        let already = applied_plugins.iter().any(|p| p.id == meta.id);
        if !already {
            applied_plugins.push(AppliedPlugin {
                id: meta.id.clone(),
                name: meta.provider.clone(),
                api_version: meta.api_version,
                domains: if enabled {
                    meta.r#match
                        .iter()
                        .flat_map(|m| m.hosts.iter().cloned())
                        .collect::<Vec<_>>()
                        .join(",")
                } else {
                    String::new()
                },
                enabled,
                loaded: enabled,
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
        tracing::warn!(error = %e, "applied.json 写回失败");
    }
}

// ---------- Swift FFI（53 号：接管判定热读取——单引擎） ----------

/// 接管判定（Swift handleNewFlow 每流调用）。返回 1=接管 0=直连。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_should_claim(pid: u32, path: *const libc::c_char) -> libc::c_int {
    let path = unsafe { path.as_ref() }
        .and_then(|p| unsafe { std::ffi::CStr::from_ptr(p) }.to_str().ok())
        .unwrap_or("");
    should_claim(pid, path) as libc::c_int
}

/// 释放 lis_* 返回的字符串。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_free_cstring(s: *mut libc::c_char) {
    if !s.is_null() {
        drop(unsafe { std::ffi::CString::from_raw(s) });
    }
}

static SHARED: std::sync::OnceLock<std::sync::Arc<SharedState>> = std::sync::OnceLock::new();

/// 注册全局规则状态（LisRuntime 启动时调用一次；FFI/观测闸读这里）。
pub fn install_shared_filters(shared: std::sync::Arc<SharedState>) {
    let _ = SHARED.set(shared);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn cfg(filters: Vec<FilterSpec>) -> RuntimeConfig {
        RuntimeConfig {
            version: 1,
            filters,
            unknown: "sample".into(),
            redact: false,
            record_host: String::new(),
            plugins: vec![],
        }
    }

    /// 优先序：显式 CLI > 文件 > 默认；红线（空 filters 拒绝）；插件沿文件。
    #[test]
    fn ensure_initial_precedence_and_redline() {
        let dir = tmpdir();
        // ① 文件缺失 + 显式 filters → 落盘
        let cli = CliOverrides {
            filters: Some(vec![FilterSpec::Str("codex".into())]),
            unknown: Some("full".into()),
            ..Default::default()
        };
        let m = ensure_initial(dir.path(), &cli).unwrap();
        assert_eq!(m.filters, vec![FilterSpec::Str("codex".into())]);
        assert_eq!(m.unknown, "full");
        // ② 再启动：无显式参数 → 沿文件值（unknown 保持 full）
        let m2 = ensure_initial(dir.path(), &CliOverrides::default()).unwrap();
        assert_eq!(m2.unknown, "full");
        assert_eq!(m2.filters.len(), 1);
        // ③ 显式覆盖 filters；插件偏好沿文件
        atomic_write(
            &config_path(dir.path()),
            &serde_json::to_string(&RuntimeConfig {
                plugins: vec![PluginPref { id: "p".into(), enabled: false, reload_token: 0 }],
                ..cfg(vec![FilterSpec::Str("keep-from-file".into())])
            })
            .unwrap(),
        )
        .unwrap();
        let m3 = ensure_initial(
            dir.path(),
            &CliOverrides { unknown: Some("off".into()), ..Default::default() },
        )
        .unwrap();
        assert_eq!(m3.unknown, "off");
        assert_eq!(m3.plugins.len(), 1, "插件偏好沿文件");
        // ④ 红线：清空 filters 且无显式 → 拒绝
        let r = ensure_initial(
            dir.path(),
            &CliOverrides { filters: Some(vec![]), ..Default::default() },
        );
        assert!(r.is_err(), "空 filters 必须拒绝启动");
        // ⑤ 坏正则启动期拒绝
        let r = ensure_initial(
            dir.path(),
            &CliOverrides {
                filters: Some(vec![FilterSpec::Rule(llm_inspector_runtime_config::FilterRule {
                    mode: llm_inspector_runtime_config::RuleMode::Path,
                    value: "([bad".into(),
                    exclude: false,
                })]),
                ..Default::default()
            },
        );
        assert!(r.is_err());
    }

    /// should_claim：装好全局状态后判定 + 计数（OnceLock 全进程一次——
    /// 本测试独占该资源，其他测试不得再装）。
    #[test]
    fn should_claim_counts() {
        let shared = std::sync::Arc::new(SharedState::new(&[
            FilterSpec::Rule(llm_inspector_runtime_config::FilterRule {
                mode: llm_inspector_runtime_config::RuleMode::Name,
                value: "at".into(),
                exclude: false,
            }),
        ]));
        install_shared_filters(shared);
        assert!(should_claim(1, "/Users/caihq/GitRepo/artifacttrace/target/release/at"));
        assert!(!should_claim(2, "/Applications/WeChat.app/Contents/MacOS/WeChat"));
        let (acc, rej) = claim_stats();
        assert!(acc >= 1 && rej >= 1, "计数器在推进 acc={acc} rej={rej}");
    }

    /// watcher 单轮：配置变更 → 规则编译进 shared + applied 回执；坏规则维持上一版。
    #[test]
    fn watch_tick_applies_and_receipts() {
        let dir = tmpdir();
        let shared = std::sync::Arc::new(SharedState::new(&[FilterSpec::Str("boot".into())]));
        let store_dir = tempfile::tempdir().unwrap();
        let store = llm_inspector_trace_store::Store::open(store_dir.path()).unwrap();
        atomic_write(
            &config_path(dir.path()),
            &serde_json::to_string(&RuntimeConfig {
                version: 3,
                filters: vec![
                    FilterSpec::Str("agy".into()),
                    FilterSpec::Rule(llm_inspector_runtime_config::FilterRule {
                        mode: llm_inspector_runtime_config::RuleMode::Pid,
                        value: "999".into(),
                        exclude: true,
                    }),
                ],
                unknown: "full".into(),
                redact: false,
                record_host: String::new(),
                plugins: vec![],
            })
            .unwrap(),
        )
        .unwrap();
        let mut lv = u64::MAX;
        let mut lt = Default::default();
        let mut ls = Default::default();
        let mut lm = 0u128;
        watch_tick(dir.path(), &shared, &store, &None, &mut lv, &mut lt, &mut ls, &mut lm);
        let f = shared.filters.read().unwrap();
        assert_eq!(f.version, 1);
        assert!(rules_claim(&f.compiled, 1, "/Users/x/.local/bin/agy"));
        assert!(!rules_claim(&f.compiled, 999, "/Users/x/.local/bin/agy"), "pid 排除");
        drop(f);
        let applied: Applied =
            serde_json::from_str(&std::fs::read_to_string(applied_path(dir.path())).unwrap())
                .unwrap();
        assert_eq!(applied.version, 3);
        // 坏 JSON：维持现状
        atomic_write(&config_path(dir.path()), "{broken").unwrap();
        let before = shared.filters.read().unwrap().version;
        watch_tick(dir.path(), &shared, &store, &None, &mut lv, &mut lt, &mut ls, &mut lm);
        assert_eq!(shared.filters.read().unwrap().version, before);
        // 坏正则：同样维持上一版
        atomic_write(
            &config_path(dir.path()),
            &serde_json::to_string(&RuntimeConfig {
                version: 4,
                filters: vec![FilterSpec::Rule(llm_inspector_runtime_config::FilterRule {
                    mode: llm_inspector_runtime_config::RuleMode::Path,
                    value: "([bad".into(),
                    exclude: false,
                })],
                unknown: "full".into(),
                redact: false,
                record_host: String::new(),
                plugins: vec![],
            })
            .unwrap(),
        )
        .unwrap();
        watch_tick(dir.path(), &shared, &store, &None, &mut lv, &mut lt, &mut ls, &mut lm);
        assert_eq!(shared.filters.read().unwrap().version, before, "坏正则不应用");
    }
}
