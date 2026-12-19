//! 扩展侧只维护接管规则与 agent 健康快照，不加载插件或存储。
use llm_inspector_runtime_config::rules::CompiledRule;
pub use llm_inspector_runtime_config::{FilterSpec, RuntimeConfig};
use llm_inspector_runtime_config::{atomic_write, compile_rules, config_path, load, rules_claim};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub filters: Option<Vec<FilterSpec>>,
    pub unknown: Option<String>,
    pub redact: Option<bool>,
    pub record_host: Option<String>,
}
pub fn ensure_initial(data_dir: &Path, cli: &CliOverrides) -> anyhow::Result<RuntimeConfig> {
    if cli.filters.is_some()
        || cli.unknown.is_some()
        || cli.redact.is_some()
        || cli.record_host.is_some()
    {
        anyhow::bail!("扩展不再合并 CLI 配置，请由主应用先保存配置");
    }
    let config = load(&config_path(data_dir))?.unwrap_or(RuntimeConfig {
        version: 0,
        filters: vec![],
        unknown: "sample".into(),
        redact: false,
        record_host: String::new(),
        plugins: vec![],
    });
    compile_rules(&config.filters).map_err(|e| anyhow::anyhow!("监听规则非法：{e}"))?;
    Ok(config)
}

#[derive(Default)]
struct State {
    rules: Vec<CompiledRule>,
    config_version: u64,
    agent_pid: u32,
    ready: bool,
    timestamp: u64,
}
static STATE: OnceLock<RwLock<State>> = OnceLock::new();
static ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub const MAX_ACTIVE_FLOWS: usize = 256;

pub struct FlowSlot;
impl FlowSlot {
    /// 接管已在 `should_claim` 中原子预留的槽位（所有权移交本 RAII 守卫，Drop 时释放）。
    pub fn from_reserved() -> Self {
        FlowSlot
    }
}
impl Drop for FlowSlot {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}
pub fn try_flow_slot() -> Option<FlowSlot> {
    ACTIVE
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < MAX_ACTIVE_FLOWS).then_some(n + 1)
        })
        .ok()
        .map(|_| FlowSlot)
}
/// 供 Swift 壳层在 `should_claim` 已预留槽位但 `socketpair` 创建失败未进入 `lis_attach_flow` 时归还槽位。
pub fn release_reserved_slot() {
    let _ = ACTIVE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
        (n > 0).then_some(n - 1)
    });
}
static CLAIMED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PASSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub fn claim_counts() -> (u64, u64) {
    (
        CLAIMED.load(Ordering::Relaxed),
        PASSED.load(Ordering::Relaxed),
    )
}

#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
struct FileStamp {
    modified_ns: u128,
    len: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let modified_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(FileStamp {
        modified_ns,
        len: meta.len(),
    })
}

/// 111 号 §3.4：锁外按文件指纹/版本号缓存正则编译，写锁内仅做纳秒级指针交换；
/// 同时无条件每轮刷新 `agent-status.json` 健康时间戳，严守 <4000ms Fail-Open 看门狗红线。
fn refresh(dir: &Path, last_cfg_stamp: &mut Option<FileStamp>) {
    let cfg_file = config_path(dir);
    let current_stamp = file_stamp(&cfg_file);
    let lock = STATE.get_or_init(|| RwLock::new(State::default()));

    // 仅当配置文件的 (mtime, len) 发生变化（或首次加载）时，才在写锁外读取并编译正则
    let compiled_update: Option<(u64, Vec<CompiledRule>)> = if *last_cfg_stamp != current_stamp {
        *last_cfg_stamp = current_stamp;
        match load(&cfg_file) {
            Ok(Some(c)) => {
                let prev_ver = lock.read().ok().map(|s| s.config_version).unwrap_or(u64::MAX);
                if c.version != prev_ver || prev_ver == 0 {
                    compile_rules(&c.filters).ok().map(|rules| (c.version, rules))
                } else {
                    None
                }
            }
            _ => None, // 缺失或坏配置维持上一版
        }
    } else {
        None
    };

    // 健康心跳每 1s 无条件在锁外读取，确保宿主异常退出时 4s 内自动退回透明直放（Fail-Open）
    let health = std::fs::read(dir.join("agent-status.json"))
        .ok()
        .and_then(|v| serde_json::from_slice::<serde_json::Value>(&v).ok());

    if let Ok(mut s) = lock.write() {
        if let Some((ver, rules)) = compiled_update {
            s.rules = rules;
            s.config_version = ver;
        }
        s.agent_pid = health.as_ref().and_then(|h| h["pid"].as_u64()).unwrap_or(0) as u32;
        s.timestamp = health
            .as_ref()
            .and_then(|h| h["ts_ms"].as_u64())
            .unwrap_or(0);
        s.ready = health
            .as_ref()
            .is_some_and(|h| h["ready"] == true && h["paused"] != true);
    }
}
fn publish_capture_status(dir: &Path) {
    let (claimed, passed) = claim_counts();
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let _ = atomic_write(
        &dir.join("capture-status.json"),
        &serde_json::json!({"ts_ms":timestamp,"pid":std::process::id(),"claimed":claimed,"passed":passed}).to_string(),
    );
}

pub fn spawn_watcher(dir: PathBuf, stopped: Arc<AtomicBool>) {
    let mut last_cfg_stamp = None;
    refresh(&dir, &mut last_cfg_stamp);
    publish_capture_status(&dir);
    let _ = std::thread::Builder::new()
        .name("lis-capture-config".into())
        .spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                refresh(&dir, &mut last_cfg_stamp);
                // 空闲时也持续发布，菜单就绪判断和流量计数都依赖这份状态。
                publish_capture_status(&dir);
            }
        });
}

/// 判定进程是否命中接管规则（纯判定，不占槽）。
pub fn should_claim(pid: u32, path: &str) -> bool {
    should_claim_inner(pid, path, false)
}

/// 111 号 §3.3：判定命中并在同一时刻原子预留 1 个并发槽（上限 256）。
/// 若并发已满 256 槽，直接记入 `PASSED` 并返回 `false` 交内核原样直连放行，
/// 彻底消除旧版"先 claim 后抢槽失败发假 peerReset 掐断正常连接"的反透明竞态。
pub fn should_claim_and_reserve(pid: u32, path: &str) -> bool {
    should_claim_inner(pid, path, true)
}

fn should_claim_inner(pid: u32, path: &str, reserve_slot: bool) -> bool {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let rule_hit = STATE.get().and_then(|l| l.read().ok()).is_some_and(|s| {
        s.ready
            && ACTIVE.load(Ordering::Relaxed) < MAX_ACTIVE_FLOWS
            && pid != s.agent_pid
            && pid != std::process::id()
            && now.saturating_sub(s.timestamp) < 4000
            && rules_claim(&s.rules, pid, path)
    });
    let claimed = if !rule_hit {
        false
    } else if reserve_slot {
        try_flow_slot()
            .map(|slot| {
                // 槽位计数保持 +1，交由后续 `lis_attach_flow` 的 `FlowSlot::from_reserved()` 接管释放
                std::mem::forget(slot);
            })
            .is_some()
    } else {
        true
    };
    if claimed {
        CLAIMED.fetch_add(1, Ordering::Relaxed);
    } else {
        PASSED.fetch_add(1, Ordering::Relaxed);
    }
    claimed
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_should_claim(pid: u32, path: *const libc::c_char) -> libc::c_int {
    if path.is_null() {
        return 0;
    }
    let Ok(path) = (unsafe { std::ffi::CStr::from_ptr(path) }).to_str() else {
        return 0;
    };
    should_claim_and_reserve(pid, path) as libc::c_int
}
#[unsafe(no_mangle)]
pub extern "C" fn lis_release_slot() {
    release_reserved_slot();
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lis_free_cstring(s: *mut libc::c_char) {
    if !s.is_null() {
        drop(unsafe { std::ffi::CString::from_raw(s) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_watcher_keeps_publishing_capture_status() {
        let dir = tempfile::tempdir().unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        spawn_watcher(dir.path().to_path_buf(), Arc::clone(&stopped));
        let timestamp = || {
            std::fs::read(dir.path().join("capture-status.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|state| state["ts_ms"].as_u64())
                .unwrap_or(0)
        };
        let initial = timestamp();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let updated = loop {
            if timestamp() > initial {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        stopped.store(true, Ordering::Relaxed);
        assert!(initial > 0, "启动时应发布捕获状态");
        assert!(updated, "没有新流量时也应持续发布捕获心跳");
    }

    #[test]
    fn cached_refresh_keeps_4s_fail_open_watchdog_and_256_slot_passthrough() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RuntimeConfig {
            version: 7,
            filters: vec![FilterSpec::Str("codex".into())],
            unknown: "sample".into(),
            redact: false,
            record_host: String::new(),
            plugins: vec![],
        };
        atomic_write(
            &config_path(dir.path()),
            &serde_json::to_string(&cfg).unwrap(),
        )
        .unwrap();

        let now_ms = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
        };
        let write_health = |ts_ms: u64| {
            atomic_write(
                &dir.path().join("agent-status.json"),
                &serde_json::json!({"pid": 999_991, "ready": true, "paused": false, "ts_ms": ts_ms})
                    .to_string(),
            )
            .unwrap();
        };

        let mut stamp = None;
        write_health(now_ms());
        refresh(dir.path(), &mut stamp);
        assert!(stamp.is_some());
        assert!(should_claim(12345, "/opt/bin/codex"));
        assert!(!should_claim(12346, "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));

        // 配置文件未变（跳过正则重编译），但宿主心跳陈旧 >4000ms 时必须立即触发 Fail-Open 不接管
        let saved_stamp = stamp;
        write_health(now_ms().saturating_sub(5000));
        refresh(dir.path(), &mut stamp);
        assert_eq!(stamp, saved_stamp, "配置文件未修改时不应重触发配置加载");
        assert!(
            !should_claim(12345, "/opt/bin/codex"),
            "宿主心跳超时 >4s 必须触发 Fail-Open 直放"
        );

        // 恢复新鲜心跳，验证 256 并发槽顶满时超额流直接返回 false（透明直放，不发假 peerReset）
        write_health(now_ms());
        refresh(dir.path(), &mut stamp);
        let mut held_slots = Vec::new();
        while let Some(s) = try_flow_slot() {
            held_slots.push(s);
        }
        assert!(
            !should_claim_and_reserve(12345, "/opt/bin/codex"),
            "256 槽满时新流应返回 false 走内核透明直放"
        );
        drop(held_slots);

        // 释放后立即可重新原子预留，且归还后计数平衡
        assert!(should_claim_and_reserve(12345, "/opt/bin/codex"));
        release_reserved_slot();
    }
}
