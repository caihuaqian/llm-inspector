//! 运行配置 watcher（85/91 号）：`runtime-config.json` 热检 + 心跳 + 周期对账。
//!
//! 91 号后的节奏分工：
//! - **实时**：进程进出由 `proc_events.rs` 的 RingBuf 事件驱动（µs 级），
//!   本 watcher 不再承担"让新进程尽快入表"的职责
//! - **1s tick**：`apply_existing`（配置热检/回执）+ `publish_status`（心跳）
//! - **5s tick**：`reconcile` 差集对账兜底（漏事件/规则变更后的全量校正）
//!
//! 安全红线：首条 Exclude（黑名单模式）拒绝应用——"先选全机再排除"等价于
//! 把全机 TCP 押进用户态栈（2026-12-05 断网教训），保持上一版规则且不写回执。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use llm_inspector_capture_core::FdBudget;
use llm_inspector_runtime_config::{
    CompiledRule, FilterRule, FilterSpec, RuleMode, RuntimeConfig, applied_path, atomic_write,
    compile_rules, config_path, load,
};

use crate::bpf::TgidMap;

/// 捕获侧流量计数与两级并发槽预算（consumer 更新，watcher 发布到 capture-status.json）。
pub(crate) struct CaptureCounters {
    pub claimed: AtomicU64,
    pub passed: AtomicU64,
    pub saturated: AtomicU64,
    pub active: AtomicUsize,
    pub pending: AtomicUsize,
    pub pending_v4: AtomicUsize,
    pub pending_v6: AtomicUsize,
    pub budget: FdBudget,
}

pub(crate) struct ActiveGuard(Arc<CaptureCounters>);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) struct PendingGuard {
    counters: Arc<CaptureCounters>,
    is_ipv6: bool,
}
impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.counters.pending.fetch_sub(1, Ordering::Relaxed);
        if self.is_ipv6 {
            self.counters.pending_v6.fetch_sub(1, Ordering::Relaxed);
        } else {
            self.counters.pending_v4.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn try_inc_under(counter: &AtomicUsize, limit: usize) -> bool {
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < limit).then_some(n + 1)
        })
        .is_ok()
}

impl CaptureCounters {
    pub fn new(budget: FdBudget) -> Arc<Self> {
        Arc::new(Self {
            claimed: AtomicU64::new(0),
            passed: AtomicU64::new(0),
            saturated: AtomicU64::new(0),
            active: AtomicUsize::new(0),
            pending: AtomicUsize::new(0),
            pending_v4: AtomicUsize::new(0),
            pending_v6: AtomicUsize::new(0),
            budget,
        })
    }

    pub fn try_slots(self: &Arc<Self>, is_ipv6: bool) -> Option<(ActiveGuard, PendingGuard)> {
        if !try_inc_under(&self.active, self.budget.max_active_flows) {
            return None;
        }
        let active = ActiveGuard(Arc::clone(self));
        if !try_inc_under(&self.pending, self.budget.max_pending_flows) {
            return None;
        }
        let fam = if is_ipv6 {
            &self.pending_v6
        } else {
            &self.pending_v4
        };
        if !try_inc_under(fam, self.budget.max_pending_per_family) {
            self.pending.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        let pending = PendingGuard {
            counters: Arc::clone(self),
            is_ipv6,
        };
        Some((active, pending))
    }
}

/// 当前生效的规则集（watcher 写，事件消费任务读——eval_one_proc 的规则来源）。
/// 89 号：直接持共享引擎的 CompiledRule（本地 ResolvedRule 枚举已删）。
pub(crate) type CurrentRules = std::sync::RwLock<Vec<CompiledRule>>;

/// 启动初始化（91 §2.4.1 第③步，lib.rs 同步调用）：有可用配置 → 解析之；
/// 无文件/坏 JSON/黑名单 → CLI 引导规则。返回初始规则集。
pub(crate) fn init_rules(
    data_dir: &std::path::Path,
    bootstrap: Vec<CompiledRule>,
) -> Vec<CompiledRule> {
    let Ok(Some(cfg)) = load(&config_path(data_dir)) else {
        return bootstrap; // 无文件/坏 JSON：CLI 引导生效（macOS refresh 同判）
    };
    usable_rules(&cfg).unwrap_or(bootstrap) // 黑名单/坏规则：回落引导（安全方向）
}

/// 配置 → 可用规则（黑名单红线 + 编译）。None = 拒绝应用。
fn usable_rules(cfg: &RuntimeConfig) -> Option<Vec<CompiledRule>> {
    if cfg.filters.first().is_some_and(
        |f| matches!(f, llm_inspector_runtime_config::FilterSpec::Rule(r) if r.exclude),
    ) {
        return None; // 黑名单模式（安全红线，见模块注释）
    }
    resolve(cfg).ok()
}

pub(crate) fn spawn(
    data_dir: PathBuf,
    map: Arc<std::sync::Mutex<TgidMap>>,
    counters: Arc<CaptureCounters>,
    current: Arc<CurrentRules>,
    store: Option<llm_inspector_trace_store::remote::StoreEndpoint>,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut applied_version = 0u64;
        let mut ticks: u64 = 0;
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    ticks += 1;
                    apply_existing(&data_dir, &mut applied_version, &current, &store);
                    publish_status(&data_dir, &counters);
                    // 91 §2.2.1：对账降频至 5s（实时性已由 RingBuf 事件承担）
                    if ticks % 5 == 0 {
                        reconcile(&map, &current_rules_of(&current));
                    }
                }
            }
        }
    });
}

fn current_rules_of(current: &Arc<CurrentRules>) -> Vec<CompiledRule> {
    current.read().map(|c| c.clone()).unwrap_or_default()
}

/// 差集对账（91 §2.2.3 防误杀铁律）：**先增后删**；`remove` 前单点复核
/// `eval_one_proc`——老快照拍完后事件刚写入的新进程（快照里没有）经复核
/// 仍匹配则保留，已退出/确实不匹配才删。扫 /proc 期间不持 TgidMap 锁。
fn reconcile(map: &Arc<std::sync::Mutex<TgidMap>>, rules: &[CompiledRule]) {
    let want: HashSet<u32> = crate::proc::matching_tgids(rules).into_iter().collect();
    let mut m = map.lock().unwrap();
    let have: Vec<u32> = m.iter().filter_map(|r| r.ok().map(|(k, _)| k)).collect();
    for pid in &want {
        let _ = m.insert(*pid, 1, 0);
    }
    for pid in have {
        if !want.contains(&pid) && !crate::proc::eval_one_proc(pid, rules) {
            let _ = m.remove(&pid);
        }
    }
}

/// 有新配置（版本号变化）→ 解析规则 + 应用策略 + 回执。
/// 无文件/坏配置/黑名单模式：如实不动（TGID 集合交由事件流与 5s 对账收敛）。
fn apply_existing(
    data_dir: &std::path::Path,
    applied_version: &mut u64,
    current: &Arc<CurrentRules>,
    store: &Option<llm_inspector_trace_store::remote::StoreEndpoint>,
) {
    let Ok(Some(cfg)) = load(&config_path(data_dir)) else {
        return; // 无文件（CLI 引导生效）或坏 JSON（保持上一版——macOS refresh 同判）
    };
    if cfg.version <= *applied_version {
        return; // 没有新版本
    }
    // 黑名单模式（首条 exclude）拒绝应用（安全红线，见模块注释）
    if cfg.filters.first().is_some_and(
        |f| matches!(f, llm_inspector_runtime_config::FilterSpec::Rule(r) if r.exclude),
    ) {
        tracing::warn!(
            "运行配置 v{} 未应用：黑名单模式（首条排除）在 Linux 未开放（断网红线）",
            cfg.version
        );
        return;
    }
    let rules = match resolve(&cfg) {
        Ok(r) => r,
        Err(reason) => {
            tracing::warn!("运行配置 v{} 未应用：{reason}", cfg.version);
            return;
        }
    };
    *applied_version = cfg.version;
    if let Ok(mut c) = current.write() {
        *c = rules;
    }
    // unknown/redact/record_host 热应用到存储（48 号 set_samples_cfg）
    if let Some(store) = store {
        store.set_samples_cfg(samples_cfg(&cfg));
    }
    write_receipt(data_dir, &cfg);
    tracing::info!(
        "运行配置 v{} 已应用（新进程实时入表，存量 5s 对账收敛）",
        cfg.version
    );
}

/// RuntimeConfig → CompiledRule（共享引擎编译；Linux 存量兼容迁移在此）。
/// 坏正则/坏 PID → Err（保持上一版规则不应用，macOS refresh 同判）。
fn resolve(cfg: &RuntimeConfig) -> Result<Vec<CompiledRule>, String> {
    // 89 号 §3.2 存量兼容：旧 name 规则 → path 精确式（basename 全等的忠实转写，
    // 兼容 npm 布局的 .exe 后缀）；旧 pid 规则原样编译（引擎支持，进程死自然
    // 失效，新增已被 PUT 校验挡住）。Str 裸字符串由 compile_rules 按 53 号语义迁移。
    let migrated: Vec<FilterSpec> = cfg
        .filters
        .iter()
        .map(|f| match f {
            FilterSpec::Rule(FilterRule {
                mode: RuleMode::Name,
                value,
                exclude,
            }) => FilterSpec::Rule(FilterRule {
                mode: RuleMode::Path,
                value: name_to_path_exact(value),
                exclude: *exclude,
            }),
            other => other.clone(),
        })
        .collect();
    compile_rules(&migrated).map_err(|e| format!("规则编译失败：{e}"))
}

/// name 精确语义 → path 尾锚正则：`at` → `/(at|at\.exe)$`。
/// （basename 全等的等价表达 + .exe 容忍；目录成分不参与——比 UI 预设的
/// 宽式 `/claude(/|\.exe$|$)` 更忠实于旧 name 语义，preset 的宽式是为
/// versions/x.y.z 布局故意放宽的。）
pub(crate) fn name_to_path_exact(name: &str) -> String {
    format!("/({}|{}\\.exe)$", regex::escape(name), regex::escape(name))
}

/// RuntimeConfig → SamplesCfg（与 inspector-runtime::ConfigPolicyExt 孪生——
/// trait 在 inspector-runtime，为避免重依赖在本地镜像这 10 行）。
fn samples_cfg(cfg: &RuntimeConfig) -> llm_inspector_trace_store::SamplesCfg {
    llm_inspector_trace_store::SamplesCfg {
        policy: match cfg.unknown.as_str() {
            "full" => llm_inspector_trace_store::UnknownPolicy::Full,
            "off" => llm_inspector_trace_store::UnknownPolicy::Off,
            _ => llm_inspector_trace_store::UnknownPolicy::Sample,
        },
        redact: cfg.redact,
        record_host: if cfg.record_host.is_empty() {
            None
        } else {
            Some(cfg.record_host.clone())
        },
    }
}

fn write_receipt(data_dir: &std::path::Path, cfg: &RuntimeConfig) {
    let applied = llm_inspector_runtime_config::Applied {
        version: cfg.version,
        applied_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        filters: cfg.filters.clone(),
        unknown: cfg.unknown.clone(),
        redact: cfg.redact,
        record_host: cfg.record_host.clone(),
        plugins: vec![],
    };
    let _ = atomic_write(
        &applied_path(data_dir),
        &serde_json::to_string(&applied).unwrap_or_default(),
    );
}

/// capture-status.json 心跳（对齐 macOS / Windows：空闲也持续发布，含并发水位）。
fn publish_status(data_dir: &std::path::Path, counters: &CaptureCounters) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let _ = atomic_write(
        &data_dir.join("capture-status.json"),
        &serde_json::json!({
            "ts_ms": ts,
            "pid": std::process::id(),
            "claimed": counters.claimed.load(Ordering::Relaxed),
            "passed": counters.passed.load(Ordering::Relaxed),
            "active": counters.active.load(Ordering::Relaxed),
            "pending": counters.pending.load(Ordering::Relaxed),
            "max_active": counters.budget.max_active_flows,
            "saturated": counters.saturated.load(Ordering::Relaxed),
        })
        .to_string(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm_inspector_runtime_config::RuleMode;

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

    fn rule(mode: RuleMode, value: &str, exclude: bool) -> FilterSpec {
        FilterSpec::Rule(FilterRule {
            mode,
            value: value.into(),
            exclude,
        })
    }

    /// 89 号：Linux 双模式 + 存量三形态全可解析（name 迁移 / pid 原样 / Str 转义）。
    #[test]
    fn all_forms_resolvable() {
        let c = cfg(vec![
            rule(RuleMode::Path, "^/opt/x/", false),
            rule(RuleMode::Cmdline, r"agent/run\.py", false),
            rule(RuleMode::Name, "at", false),
            rule(RuleMode::Pid, "4242", false),
            FilterSpec::Str("legacy".into()),
        ]);
        let rules = resolve(&c).unwrap();
        assert_eq!(rules.len(), 5);
    }

    /// 存量 name 规则迁移为 path 精确式（89 §3.2 + 工单 review 缺口 1 统一）。
    #[test]
    fn legacy_name_migrates_to_exact_path() {
        let c = cfg(vec![rule(RuleMode::Name, "claude", false)]);
        let rules = resolve(&c).unwrap();
        assert_eq!(rules[0].value, "/(claude|claude\\.exe)$");
        // 迁移后语义：命中 claude.exe（npm 布局），不误伤 atfsd 同款场景
        let hit = llm_inspector_runtime_config::rules_claim_proc(
            &rules,
            llm_inspector_runtime_config::ProcInput {
                pid: 1,
                exe: Some("/root/x/node_modules/.bin/../claude.exe"),
                cmdline: None,
            },
        );
        assert!(hit);
        let miss = llm_inspector_runtime_config::rules_claim_proc(
            &rules,
            llm_inspector_runtime_config::ProcInput {
                pid: 1,
                exe: Some("/usr/sbin/atfsd"),
                cmdline: None,
            },
        );
        assert!(!miss);
    }

    /// name 迁移的转义：正则元字符按字面量。
    #[test]
    fn name_to_path_escapes() {
        assert_eq!(name_to_path_exact("a.b"), "/(a\\.b|a\\.b\\.exe)$");
    }

    #[test]
    fn blacklist_mode_rejected_by_caller() {
        // resolve 本身不拦（黑名单判定在 apply_existing）——验证正常解析
        let c = cfg(vec![rule(RuleMode::Name, "sshd", true)]);
        assert_eq!(resolve(&c).unwrap().len(), 1);
    }

    #[test]
    fn bad_regex_rejected() {
        let c = cfg(vec![rule(RuleMode::Cmdline, "(unclosed", false)]);
        assert!(resolve(&c).is_err());
    }
}
