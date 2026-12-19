//! 主应用内的观测规则与采样策略热配置。
//! 配置文件供瘦扩展读取捕获规则；本模块独立应用观测策略，并发布生效回执。
//! JS 方言的启停不在这里（107 号）：那是 `routes.json` 的事，见 `transport::routing`。
//! 接管在连接建立时判定，在途连接的后续请求按当前观测规则处理。

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use llm_inspector_runtime_config::rules::{CompiledRule, compile_rules, rules_claim};
pub use llm_inspector_runtime_config::{
    Applied, FilterSpec, RuntimeConfig, applied_path, atomic_write, config_path, load,
};
use llm_inspector_trace_store::SamplesCfg;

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
            record_host: if self.record_host.is_empty() {
                None
            } else {
                Some(self.record_host.clone())
            },
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 每个观测核心实例持有自己的规则状态，避免重启后仍引用上一实例。
pub struct FilterState {
    pub version: u64,
    pub compiled: Vec<CompiledRule>,
    pub specs: Vec<FilterSpec>,
}

pub struct SharedState {
    pub filters: RwLock<FilterState>,
}

impl SharedState {
    pub fn allows(&self, pid: u32, path: &str) -> bool {
        self.filters
            .read()
            .map(|f| rules_claim(&f.compiled, pid, path))
            .unwrap_or(false)
    }

    /// 编译失败 → 空规则（= 全拒，红线安全侧）。启动路径在 ensure 前已校验，
    /// watcher 路径对坏规则走"维持上一版"，此处是最后防线。
    pub fn new(initial: &[FilterSpec]) -> Self {
        let compiled = compile_rules(initial).unwrap_or_default();
        Self {
            filters: RwLock::new(FilterState {
                version: 0,
                compiled,
                specs: initial.to_vec(),
            }),
        }
    }
}

/// 53 号：显式 CLI 覆盖（Swift 只转发显式参数——缺省键不出现）。
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct CliOverrides {
    pub filters: Option<Vec<FilterSpec>>,
    pub unknown: Option<String>,
    pub redact: Option<bool>,
    pub record_host: Option<String>,
}

/// 启动收敛（§四优先序——单一方向不打架）：
/// 显式 CLI 参数 > 已保存配置 > 默认值。合并结果落盘（version 推进）。
/// 合并后 filters 为空时允许启动，保持零捕获。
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
    // 107 号：plugins 只是兼容字段（已安装的系统扩展还按旧 schema 读这份文件），
    // 原样沿文件，宿主不再据此启停任何东西
    merged.plugins = saved
        .as_ref()
        .map(|s| s.plugins.clone())
        .unwrap_or_default();
    // 规则合法性（坏正则在启动期就拒绝，不带病上岗）
    compile_rules(&merged.filters).map_err(|e| anyhow::anyhow!("监听规则非法：{e}"))?;
    // 红线语义修正（用户裁定 2026-12-09）：空 filters = 什么都不 capture，
    // 允许启动（零捕获是安全态；旧版"空即拒启"误伤"装完先空着"的合理路径）
    if merged.filters.is_empty() {
        tracing::warn!("监听目标为空——零捕获模式（在 #settings 添加 filter 后生效）");
    }
    merged.version = saved.map(|s| s.version + 1).unwrap_or(1);
    let json = serde_json::to_string_pretty(&merged)?;
    let cfg_path = config_path(data_dir);
    atomic_write(&cfg_path, &json)?;
    // 保持文件与数据目录属主一致，兼容已有目录。
    #[cfg(unix)]
    chown_to_dir_owner(&cfg_path, data_dir);
    Ok(merged)
}

/// 起热重载 watcher 线程（2 秒轮询 `runtime-config.json`）。
///
/// 107 号起这个 watcher 只管监听规则与采样策略。JS 方言的启停与重载归 `routes.json`，
/// 由 `transport::routing` 另起一个 watcher 盯——这里不再读 `cfg.plugins`。
pub fn spawn_watcher(
    data_dir: PathBuf,
    shared: std::sync::Arc<SharedState>,
    store: llm_inspector_trace_store::remote::StoreEndpoint,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_version = u64::MAX; // 首轮必应用
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            watch_tick(&data_dir, &shared, &store, &mut last_version);
        }
    })
}

fn watch_tick(
    data_dir: &Path,
    shared: &std::sync::Arc<SharedState>,
    store: &llm_inspector_trace_store::remote::StoreEndpoint,
    last_version: &mut u64,
) {
    let cfg = match load(&config_path(data_dir)) {
        Ok(Some(c)) => c,
        Ok(None) => return, // 无配置 = 维持现状（不伪造默认）
        Err(e) => {
            tracing::warn!(error = %e, "runtime-config.json 解析失败（维持上一版）");
            return;
        }
    };
    if cfg.version == *last_version {
        return;
    }
    // 坏规则（如手改文件的非法正则）：整单维持上一版（不半应用）
    let compiled = match compile_rules(&cfg.filters) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(error = %e, "监听规则编译失败（维持上一版）");
            return;
        }
    };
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

    // 3) 回执（applied.json——serve 读给前端「已生效」）。
    //    plugins 恒为空：方言状态在 routes.applied.json 里（107 号）
    let applied = Applied {
        version: cfg.version,
        applied_at: now_ms(),
        filters: cfg.filters,
        unknown: cfg.unknown,
        redact: cfg.redact,
        record_host: cfg.record_host,
        plugins: Vec::new(),
    };
    if let Err(e) = atomic_write(
        &applied_path(data_dir),
        &serde_json::to_string_pretty(&applied).unwrap_or_default(),
    ) {
        tracing::warn!(error = %e, "applied.json 写回失败");
    }
    #[cfg(unix)]
    chown_to_dir_owner(&applied_path(data_dir), data_dir);
}

/// 新文件属主与数据目录保持一致，兼容历史数据目录。
#[cfg(unix)]
pub(crate) fn chown_to_dir_owner(file: &std::path::Path, owner_dir: &std::path::Path) {
    use std::os::unix::fs::{MetadataExt, chown};
    let Ok(md) = std::fs::metadata(owner_dir) else {
        return;
    };
    let _ = chown(file, Some(md.uid()), Some(md.gid()));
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
                plugins: vec![llm_inspector_runtime_config::PluginPref {
                    id: "p".into(),
                    enabled: false,
                    reload_token: 0,
                }],
                ..cfg(vec![FilterSpec::Str("keep-from-file".into())])
            })
            .unwrap(),
        )
        .unwrap();
        let m3 = ensure_initial(
            dir.path(),
            &CliOverrides {
                unknown: Some("off".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(m3.unknown, "off");
        assert_eq!(
            m3.plugins.len(),
            1,
            "兼容字段 plugins 原样沿文件（宿主不再读它）"
        );
        // ④ 红线语义修正（2026-12-09 用户裁定）：空 filters = 零捕获模式，
        // 允许启动（不再是 Err——"装完先空着"是合理路径）
        let m4 = ensure_initial(
            dir.path(),
            &CliOverrides {
                filters: Some(vec![]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(m4.filters.is_empty(), "空 filters = 零捕获启动");
        // ⑤ 坏正则启动期拒绝
        let r = ensure_initial(
            dir.path(),
            &CliOverrides {
                filters: Some(vec![FilterSpec::Rule(
                    llm_inspector_runtime_config::FilterRule {
                        mode: llm_inspector_runtime_config::RuleMode::Path,
                        value: "([bad".into(),
                        exclude: false,
                    },
                )]),
                ..Default::default()
            },
        );
        assert!(r.is_err());
    }

    #[test]
    fn embedded_rule_states_are_independent() {
        let codex = SharedState::new(&[FilterSpec::Str("codex".into())]);
        let claude = SharedState::new(&[FilterSpec::Str("claude".into())]);
        assert!(codex.allows(1, "/bin/codex"));
        assert!(!codex.allows(1, "/bin/claude"));
        assert!(claude.allows(1, "/bin/claude"));
        assert!(!claude.allows(1, "/bin/codex"));
    }
    /// watcher 单轮：配置变更 → 规则编译进 shared + applied 回执；坏规则维持上一版。
    #[test]
    fn watch_tick_applies_and_receipts() {
        let dir = tmpdir();
        let shared = std::sync::Arc::new(SharedState::new(&[FilterSpec::Str("boot".into())]));
        let store_dir = tempfile::tempdir().unwrap();
        let store = llm_inspector_trace_store::remote::StoreEndpoint::Local(
            llm_inspector_trace_store::Store::open_with(store_dir.path(), Default::default())
                .unwrap(),
        );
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
        watch_tick(dir.path(), &shared, &store, &mut lv);
        let f = shared.filters.read().unwrap();
        assert_eq!(f.version, 1);
        assert!(rules_claim(&f.compiled, 1, "/Users/x/.local/bin/agy"));
        assert!(
            !rules_claim(&f.compiled, 999, "/Users/x/.local/bin/agy"),
            "pid 排除"
        );
        drop(f);
        let applied: Applied =
            serde_json::from_str(&std::fs::read_to_string(applied_path(dir.path())).unwrap())
                .unwrap();
        assert_eq!(applied.version, 3);
        assert!(
            applied.plugins.is_empty(),
            "方言状态不在这里，在 routes.applied.json"
        );
        // 坏 JSON：维持现状
        atomic_write(&config_path(dir.path()), "{broken").unwrap();
        let before = shared.filters.read().unwrap().version;
        watch_tick(dir.path(), &shared, &store, &mut lv);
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
        watch_tick(dir.path(), &shared, &store, &mut lv);
        assert_eq!(
            shared.filters.read().unwrap().version,
            before,
            "坏正则不应用"
        );
    }
}
