//! 107 号：宿主侧的路由装配——读 `routes.json`、按表起方言引擎、写回执、盯变化。
//!
//! macOS 桌面宿主（`inspector-runtime`）和 Linux 的 `llm-inspector capture`
//! （`inspector-cli`）都调这一套，两个平台的装配逻辑只有一份。
//!
//! 按需起引擎：只有被**启用的方言路由**引用到的 `.js` 才会起 QuickJS；路由停用、
//! 或者压根没有路由指向它的脚本，零内存占用。
//!
//! 铁律：`auto` 仲裁出的结果绝不回写 `routes.json`；这张表只有用户（或 UI）改。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, RwLock};

use llm_inspector_dialect_js::{DialectSource, scan_dialects_dir};
use llm_inspector_runtime_config::{
    AppliedDialect, RouteRule, RouteTarget, RoutesApplied, RoutesConfig, atomic_write,
    ensure_routes, load_routes, routes_applied_path, routes_path, routes_reload_path,
};

use crate::observe::v4::{SharedV4, V4Dialect, V4Dispatcher};

/// 观察者查表用的路由表句柄。整表替换；读的时候拿一份 `Arc`，热路径上没有锁竞争
pub type SharedRoutes = Arc<RwLock<Arc<RoutesConfig>>>;

pub fn shared_routes(routes: RoutesConfig) -> SharedRoutes {
    Arc::new(RwLock::new(Arc::new(routes)))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 宿主启动：读路由表（文件不在就按默认规则生成），给脚本头带 `@default-route` 的
/// 方言播种一条路由。用户改过的表原样读回，不塞回任何东西。
pub fn load(data_dir: &Path) -> anyhow::Result<RoutesConfig> {
    let mut routes = ensure_routes(data_dir)?;
    let sources = scan_dialects_dir(&data_dir.join("dialects"));
    let seeds: Vec<_> = sources
        .iter()
        .map(|s| (s.id.clone(), s.default_route.clone()))
        .collect();
    if llm_inspector_runtime_config::seed_dialect_routes(&mut routes, &seeds) {
        routes.version += 1;
        atomic_write(
            &routes_path(data_dir),
            &serde_json::to_string_pretty(&routes)?,
        )?;
        tracing::info!(
            version = routes.version,
            "routes.json：为新的方言脚本播种了默认路由"
        );
    }
    Ok(routes)
}

/// 按路由表起方言引擎：每条启用的方言路由一个实例（同一条 `.js` 可被多条路由复用）。
/// 返回 (引擎列表, 装载失败清单 (路由 id, 原因))。
fn start_dialects(
    routes: &RoutesConfig,
    sources: &[DialectSource],
) -> (Vec<V4Dialect>, Vec<(String, String)>) {
    let mut started = Vec::new();
    let mut failed = Vec::new();
    for (id, rules) in routes.dialect_routes() {
        let Some(source) = sources.iter().find(|s| s.id == id) else {
            let reason = format!("dialects/{id}.js 不存在");
            failed.extend(rules.iter().map(|(_, r)| (r.id.clone(), reason.clone())));
            continue;
        };
        for (_, rule) in rules {
            match V4Dialect::start(rule, &source.source) {
                Ok(d) => started.push(d),
                Err(e) => {
                    tracing::warn!(route = %rule.id, dialect = %id, error = %e, "方言引擎启动失败");
                    failed.push((rule.id.clone(), e.to_string()));
                }
            }
        }
    }
    (started, failed)
}

/// 回执：`dialects/` 下每个脚本此刻的状态。被路由引用却不在目录里的文件名也列出来，
/// 让"文件不存在"看得见。
fn receipt(
    routes: &RoutesConfig,
    sources: &[DialectSource],
    failed: &[(String, String)],
) -> RoutesApplied {
    let mut ids: Vec<String> = sources.iter().map(|s| s.id.clone()).collect();
    for r in &routes.routes {
        if let RouteTarget::Dialect(id) = &r.target {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
    }
    let dialects = ids
        .iter()
        .map(|id| {
            let bound: Vec<&RouteRule> = routes
                .routes
                .iter()
                .filter(|r| r.target == RouteTarget::Dialect(id.clone()))
                .collect();
            // 有启用的路由，而且这些路由的引擎都起来了
            let error = bound
                .iter()
                .filter(|r| r.enabled)
                .find_map(|r| failed.iter().find(|(route, _)| route == &r.id))
                .map(|(_, e)| e.clone());
            AppliedDialect {
                id: id.clone(),
                bound_routes: bound.iter().map(|r| r.id.clone()).collect(),
                loaded: error.is_none() && bound.iter().any(|r| r.enabled),
                error,
            }
        })
        .collect();
    RoutesApplied {
        version: routes.version,
        applied_at: now_ms(),
        dialects,
    }
}

/// 应用一张路由表：换掉观察者手里的表、按需起停引擎、写回执 `routes.applied.json`。
///
/// `force`：要强制换引擎的方言文件名（「重新加载 JS」——源码没变也换）。
/// 源码没变的引擎原样复用，在途会话不换 JS；停用或消失的路由，引擎退休收尾。
pub fn apply(
    data_dir: &Path,
    routes: RoutesConfig,
    shared: &SharedRoutes,
    v4: &SharedV4,
    force: &[String],
    sources: &[DialectSource],
) -> RoutesApplied {
    let (fresh, failed) = start_dialects(&routes, sources);
    if let Ok(mut g) = v4.write() {
        let (alive, retired) = g.reload_with_force(fresh, force);
        tracing::info!(version = routes.version, alive, retired, "路由表已应用");
    }
    if let Ok(mut slot) = shared.write() {
        *slot = Arc::new(routes.clone());
    }
    let applied = receipt(&routes, sources, &failed);
    if let Err(e) = atomic_write(
        &routes_applied_path(data_dir),
        &serde_json::to_string_pretty(&applied).unwrap_or_default(),
    ) {
        tracing::warn!(error = %e, "routes.applied.json 写回失败");
    }
    applied
}

/// 热重载要盯的状态：路由文件的内容指纹、各方言源码指纹、「重新加载」计数
#[derive(Debug, Default)]
pub struct Watch {
    fingerprint: u64,
    hashes: Vec<(String, u64)>,
    tokens: BTreeMap<String, u64>,
    loaded: bool,
}

fn fingerprint(path: &Path) -> u64 {
    match std::fs::read_to_string(path) {
        Ok(text) => llm_inspector_dialect_js::source_hash(&text),
        Err(_) => 0,
    }
}

fn reload_tokens(data_dir: &Path) -> BTreeMap<String, u64> {
    std::fs::read_to_string(routes_reload_path(data_dir))
        .ok()
        .and_then(|t| serde_json::from_str::<llm_inspector_runtime_config::ReloadTokens>(&t).ok())
        .map(|r| r.tokens)
        .unwrap_or_default()
}

/// 盯一圈：路由文件、`dialects/` 目录、「重新加载」计数，有变化才重新应用。
/// 返回是否应用了。首轮必应用。
///
/// `routes.json` 坏了：告警，内存里的上一版继续生效（脚本变化、强制重载照常处理）。
pub fn poll(data_dir: &Path, shared: &SharedRoutes, v4: &SharedV4, watch: &mut Watch) -> bool {
    let fingerprint = fingerprint(&routes_path(data_dir));
    let sources = scan_dialects_dir(&data_dir.join("dialects"));
    let hashes: Vec<(String, u64)> = sources
        .iter()
        .map(|s| (s.id.clone(), s.source_hash))
        .collect();
    let tokens = reload_tokens(data_dir);
    let forced: Vec<String> = tokens
        .iter()
        .filter(|(id, t)| watch.tokens.get(*id) != Some(*t))
        .map(|(id, _)| id.clone())
        .collect();
    let file_changed = fingerprint != watch.fingerprint;
    if watch.loaded && !file_changed && hashes == watch.hashes && forced.is_empty() {
        return false;
    }
    let previous: RoutesConfig = shared
        .read()
        .map(|s| (**s).clone())
        .unwrap_or_else(|_| RoutesConfig::builtin_default());
    let routes = if watch.loaded && !file_changed {
        // 表没变：沿用内存里的那张，只处理脚本变化和强制重载
        previous
    } else {
        match load_routes(&routes_path(data_dir)) {
            Ok(Some(r)) => r,
            Ok(None) => RoutesConfig::builtin_default(),
            Err(e) => {
                tracing::warn!(error = %e, "routes.json 解析失败（维持上一版）");
                previous
            }
        }
    };
    apply(data_dir, routes, shared, v4, &forced, &sources);
    *watch = Watch {
        fingerprint,
        hashes,
        tokens,
        loaded: true,
    };
    true
}

/// 起一个每 2 秒盯一轮的任务（两个宿主共用）
pub fn spawn_watcher(
    data_dir: std::path::PathBuf,
    shared: SharedRoutes,
    v4: SharedV4,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut watch = Watch::default();
        loop {
            poll(&data_dir, &shared, &v4, &mut watch);
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
    })
}

/// 装配出一个空的转发器（宿主启动时先建，`apply` 再按表填引擎）
pub fn empty_dispatcher() -> SharedV4 {
    Arc::new(RwLock::new(V4Dispatcher::new(Vec::new())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm_inspector_runtime_config::{RouteMatch, RouteRule};

    const SCRIPT: &str = "export function createAccumulator(h) { return { onRequest() {}, onResponseChunk() {}, onFlowClose() {}, onTick() {} }; }";

    fn write_dialect(dir: &Path, id: &str, source: &str) {
        std::fs::create_dir_all(dir.join("dialects")).unwrap();
        std::fs::write(dir.join("dialects").join(format!("{id}.js")), source).unwrap();
    }

    /// 只给启用的方言路由起引擎；停用的、没绑定路由的、装载失败的如实进回执
    #[test]
    fn engines_start_only_for_enabled_dialect_routes() {
        let dir = tempfile::tempdir().unwrap();
        write_dialect(dir.path(), "on", SCRIPT);
        write_dialect(dir.path(), "off", SCRIPT);
        write_dialect(dir.path(), "broken", "export function createAccumulator( {");
        write_dialect(dir.path(), "orphan", SCRIPT);
        let rule = |id: &str, enabled: bool, d: &str| RouteRule {
            id: id.into(),
            enabled,
            note: None,
            r#match: RouteMatch::default(),
            target: RouteTarget::Dialect(d.into()),
            conversation_key: None,
            source: None,
            provider: None,
        };
        let mut routes = RoutesConfig::builtin_default();
        routes.routes.extend([
            rule("r-on", true, "on"),
            rule("r-on-2", true, "on"), // 同一条脚本的第二条路由
            rule("r-off", false, "off"),
            rule("r-broken", true, "broken"),
            rule("r-missing", true, "no-such-file"),
        ]);
        let sources = scan_dialects_dir(&dir.path().join("dialects"));
        let shared = shared_routes(routes.clone());
        let v4 = empty_dispatcher();
        let applied = apply(dir.path(), routes, &shared, &v4, &[], &sources);

        let g = v4.read().unwrap();
        assert_eq!(g.index_of_route("r-on"), Some(0));
        assert!(g.index_of_route("r-on-2").is_some(), "第二条路由自己的引擎");
        assert_eq!(g.index_of_route("r-off"), None, "停用的路由不起引擎");
        assert_eq!(g.index_of_route("r-broken"), None);
        drop(g);

        let status = |id: &str| {
            applied
                .dialects
                .iter()
                .find(|d| d.id == id)
                .cloned()
                .unwrap()
        };
        assert_eq!(
            (status("on").loaded, status("on").bound_routes.len()),
            (true, 2)
        );
        assert_eq!(
            (status("off").loaded, status("off").error),
            (false, None),
            "停用：没装载、没出错"
        );
        assert_eq!(status("broken").loaded, false);
        assert!(
            status("broken")
                .error
                .unwrap()
                .contains("createAccumulator"),
            "{:?}",
            status("broken")
        );
        let orphan = status("orphan");
        assert_eq!(
            (orphan.loaded, orphan.bound_routes.len()),
            (false, 0),
            "没绑定路由：UI 提示一键添加"
        );
        // 路由指向的脚本文件不存在：在回执里看得见
        let missing = status("no-such-file");
        assert_eq!(
            (missing.loaded, missing.error.is_some()),
            (false, true),
            "{missing:?}"
        );
        let receipt: RoutesApplied = serde_json::from_str(
            &std::fs::read_to_string(routes_applied_path(dir.path())).unwrap(),
        )
        .unwrap();
        // on / off / broken / orphan，加上两个被引用却不存在的：no-such-file 与内置路由的 web-gemini
        assert_eq!(receipt.dialects.len(), 6);
        assert_eq!(receipt.version, applied.version);
        let builtin = status("web-gemini");
        assert!(
            !builtin.loaded
                && builtin
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("web-gemini.js 不存在")),
            "{builtin:?}"
        );
        assert_eq!(receipt.version, 1, "builtin_default 的版本号");
    }

    /// 热重载：改表、改脚本、点「重新加载」各触发一次；没动静时不动
    #[test]
    fn poll_reapplies_on_table_script_or_token_changes() {
        let dir = tempfile::tempdir().unwrap();
        write_dialect(dir.path(), "on", SCRIPT);
        let routes = RoutesConfig::builtin_default();
        atomic_write(
            &routes_path(dir.path()),
            &serde_json::to_string(&routes).unwrap(),
        )
        .unwrap();
        let shared = shared_routes(routes.clone());
        let v4 = empty_dispatcher();
        let mut watch = Watch::default();
        assert!(poll(dir.path(), &shared, &v4, &mut watch), "首轮必应用");
        assert!(
            !poll(dir.path(), &shared, &v4, &mut watch),
            "什么都没变：不动"
        );

        // 点「重新加载」：计数变了 → 触发（这里还没有方言路由，只验证会触发）
        atomic_write(
            &routes_reload_path(dir.path()),
            r#"{"tokens":{"web-gemini":1}}"#,
        )
        .unwrap();
        assert!(poll(dir.path(), &shared, &v4, &mut watch));
        assert!(
            !poll(dir.path(), &shared, &v4, &mut watch),
            "同一个计数不重复触发"
        );

        // 改表：加一条方言路由 → 引擎起来了，观察者手里的表也换了
        let dialect_rule = RouteRule {
            id: "r-on".into(),
            enabled: true,
            note: None,
            r#match: RouteMatch::default(),
            target: RouteTarget::Dialect("on".into()),
            conversation_key: None,
            source: None,
            provider: None,
        };
        let mut edited = routes.clone();
        edited.version = 2;
        edited.routes.push(dialect_rule);
        atomic_write(
            &routes_path(dir.path()),
            &serde_json::to_string(&edited).unwrap(),
        )
        .unwrap();
        assert!(poll(dir.path(), &shared, &v4, &mut watch));
        assert!(v4.read().unwrap().index_of_route("r-on").is_some());
        assert_eq!(shared.read().unwrap().version, 2);

        // 改脚本源码：指纹变了 → 换引擎（代数 +1），表不变
        write_dialect(dir.path(), "on", &format!("{SCRIPT}\n// tweak"));
        assert!(poll(dir.path(), &shared, &v4, &mut watch));
        assert_eq!(v4.read().unwrap().engine_gen("r-on"), Some(1));
        assert_eq!(shared.read().unwrap().version, 2);

        // 表被改坏：告警、维持上一版（引擎、内存里的表都不动）
        std::fs::write(routes_path(dir.path()), "{ broken").unwrap();
        assert!(poll(dir.path(), &shared, &v4, &mut watch));
        assert_eq!(shared.read().unwrap().version, 2, "内存里还是上一版");
        assert!(v4.read().unwrap().index_of_route("r-on").is_some());
        assert!(
            !poll(dir.path(), &shared, &v4, &mut watch),
            "坏文件没再变：不再反复告警"
        );

        // 把路由停用：引擎退休（没有在途会话，当场释放）
        let mut off = edited;
        off.version = 3;
        off.routes.last_mut().unwrap().enabled = false;
        atomic_write(
            &routes_path(dir.path()),
            &serde_json::to_string(&off).unwrap(),
        )
        .unwrap();
        assert!(poll(dir.path(), &shared, &v4, &mut watch));
        assert!(v4.read().unwrap().is_empty(), "停用的路由零引擎");
        assert_eq!(shared.read().unwrap().version, 3);
    }

    /// 启动：文件不在就生成默认表；带 @default-route 的新脚本被播种一次
    #[test]
    fn load_seeds_default_route_once() {
        let dir = tempfile::tempdir().unwrap();
        write_dialect(
            dir.path(),
            "my-chat",
            &format!(
                "// @default-route: {{\"match\": {{\"hosts\": [\"chat.example.com\"]}}}}\n{SCRIPT}"
            ),
        );
        let first = load(dir.path()).unwrap();
        assert!(first.routes.iter().any(|r| r.id == "my-chat-default"));
        assert_eq!(first.version, 2, "播种推进版本号");
        let second = load(dir.path()).unwrap();
        assert_eq!(second.routes.len(), first.routes.len(), "只播种一次");
    }
}
