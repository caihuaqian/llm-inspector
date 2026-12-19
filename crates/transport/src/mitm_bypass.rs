//! 123 号：TLS MITM 免解密绕过控制器（静态 `mitm_bypass` 规则 + 握手证书拒签自动熔断器）。
//!
//! 挂在 `transport::entry::mitm_1to1` 读完明文 `ClientHello` 之后、发假证书握手之前：
//! - 命中静态规则或自动熔断 `Open` 窗口 → 原字节回放 `ClientHello` 走 `blind_relay` 端到端裸透传；
//! - 未命中（或 `HalfOpen` 单连接探测）→ 放行 MITM，由 [`MitmAttemptGuard`] 反馈握手成败。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use llm_inspector_runtime_config::{
    AutoTrippedSnapshot, CompiledBypassRule, MitmBypassApplied, MitmBypassClear, MitmBypassConfig,
    atomic_write, compile_bypass_rules, ensure_mitm_bypass, load_mitm_bypass, matches_bypass,
    mitm_bypass_applied_path, mitm_bypass_clear_path, mitm_bypass_path, normalize_host,
};

const MAX_AUTO_ENTRIES: usize = 1024;
const UNVERIFIED_GLOBAL_TTL_MS: u64 = 10_000;
const MIXED_HOST_TTL_MS: u64 = 15_000;
const PURE_BACKOFF_MS: [u64; 4] = [15_000, 60_000, 300_000, 1_800_000];
const HALF_OPEN_LEASE_MS: u64 = 15_000;
const FRESH_FAIL_WINDOW_MS: u64 = 30_000;
const MIXED_FAIL_WINDOW_MS: u64 = 15_000;

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AutoBypassKey {
    pub process: String,
    pub host: String,
    pub ch_fp: u64,
}

impl AutoBypassKey {
    pub fn new(process: Option<&str>, host: &str, ch_fp: u64) -> Self {
        Self {
            process: process
                .map(str::trim)
                .unwrap_or("")
                .to_ascii_lowercase(),
            host: normalize_host(host),
            ch_fp,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectKind {
    /// 客户端发来明确的证书/握手拒绝 TLS Alert，或上游要求双向 mTLS 客户端证书（单次即熔断）。
    ExplicitCertReject,
    /// 上游已通，但向客户端发送 MITM 证书后客户端静默关流（如 `tls handshake eof`）。
    SilentHandshakeAbort,
}

struct StaticSnapshot {
    config: MitmBypassConfig,
    compiled: Vec<CompiledBypassRule>,
}

#[derive(Debug, Clone)]
struct BreakerEntry {
    ever_succeeded: bool,
    consecutive_failures: u32,
    last_failure_ms: u64,
    trip_count: u32,
    open_until_ms: Option<u64>,
    half_open_since_ms: Option<u64>,
    bypassed_flows: u64,
    last_reason: String,
}

impl Default for BreakerEntry {
    fn default() -> Self {
        Self {
            ever_succeeded: false,
            consecutive_failures: 0,
            last_failure_ms: 0,
            trip_count: 0,
            open_until_ms: None,
            half_open_since_ms: None,
            bypassed_flows: 0,
            last_reason: String::new(),
        }
    }
}

pub enum BypassDecision {
    StaticRule(String),
    AutoCircuitOpen {
        reason: String,
        remaining_ms: u64,
    },
    ProceedMitm(MitmAttemptGuard),
}

/// 单次 MITM 握手尝试的守卫：若处于 `HalfOpen` 探测且连接中途异常丢弃，自动释放探测租约。
pub struct MitmAttemptGuard {
    inner: Option<(Arc<MitmBypassController>, AutoBypassKey, bool)>,
}

impl MitmAttemptGuard {
    pub fn noop() -> Self {
        Self { inner: None }
    }

    pub fn record_success(mut self) {
        if let Some((ctrl, key, _)) = self.inner.take() {
            ctrl.record_success_at(&key);
        }
    }

    pub fn record_upstream_err(mut self, err_msg: &str) {
        let Some((ctrl, key, was_probe)) = self.inner.take() else {
            return;
        };
        if is_upstream_mtls_reject(err_msg) {
            ctrl.record_reject_at(&key, RejectKind::ExplicitCertReject, err_msg, now_ms());
        } else if was_probe {
            ctrl.release_probe(&key);
        }
    }

    pub fn record_client_tls_err(mut self, err_msg: &str) {
        let Some((ctrl, key, was_probe)) = self.inner.take() else {
            return;
        };
        if let Some(kind) = classify_client_tls_err(err_msg) {
            ctrl.record_reject_at(&key, kind, err_msg, now_ms());
        } else if was_probe {
            ctrl.release_probe(&key);
        }
    }
}

impl Drop for MitmAttemptGuard {
    fn drop(&mut self) {
        if let Some((ctrl, key, true)) = self.inner.take() {
            ctrl.release_probe(&key);
        }
    }
}

pub struct MitmBypassController {
    static_snap: RwLock<Arc<StaticSnapshot>>,
    breakers: Mutex<HashMap<AutoBypassKey, BreakerEntry>>,
    any_mitm_succeeded: AtomicBool,
    dirty_receipt: AtomicBool,
}

impl Default for MitmBypassController {
    fn default() -> Self {
        Self::from_config(MitmBypassConfig::default())
    }
}

impl MitmBypassController {
    pub fn disabled() -> Self {
        Self::from_config(MitmBypassConfig {
            version: 0,
            auto_bypass: false,
            rules: Vec::new(),
        })
    }

    pub fn from_config(config: MitmBypassConfig) -> Self {
        let compiled = compile_bypass_rules(&config.rules).unwrap_or_default();
        Self {
            static_snap: RwLock::new(Arc::new(StaticSnapshot { config, compiled })),
            breakers: Mutex::new(HashMap::new()),
            any_mitm_succeeded: AtomicBool::new(false),
            dirty_receipt: AtomicBool::new(true),
        }
    }

    pub fn apply_config(&self, config: MitmBypassConfig) -> Result<(), String> {
        let compiled = compile_bypass_rules(&config.rules)?;
        let auto_on = config.auto_bypass;
        if let Ok(mut w) = self.static_snap.write() {
            *w = Arc::new(StaticSnapshot { config, compiled });
        }
        if !auto_on {
            self.clear_auto();
        }
        self.dirty_receipt.store(true, Ordering::Release);
        Ok(())
    }

    pub fn clear_auto(&self) {
        if let Ok(mut map) = self.breakers.lock() {
            if !map.is_empty() {
                map.clear();
                self.dirty_receipt.store(true, Ordering::Release);
            }
        }
    }

    /// 热路径判定：读完明文 `ClientHello` 后调用。
    pub fn check_before_mitm(
        self: &Arc<Self>,
        process: Option<&str>,
        host: &str,
        port: u16,
        ch_fp: u64,
    ) -> BypassDecision {
        self.check_before_mitm_at(process, host, port, ch_fp, now_ms())
    }

    pub fn check_before_mitm_at(
        self: &Arc<Self>,
        process: Option<&str>,
        host: &str,
        port: u16,
        ch_fp: u64,
        now: u64,
    ) -> BypassDecision {
        let snap = self
            .static_snap
            .read()
            .map(|g| Arc::clone(&g))
            .unwrap_or_else(|e| Arc::clone(&e.into_inner()));

        if let Some(label) = matches_bypass(&snap.compiled, process, host, port) {
            return BypassDecision::StaticRule(label.to_string());
        }
        if !snap.config.auto_bypass {
            return BypassDecision::ProceedMitm(MitmAttemptGuard::noop());
        }

        let key = AutoBypassKey::new(process, host, ch_fp);
        let mut map = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get_mut(&key) else {
            return BypassDecision::ProceedMitm(MitmAttemptGuard {
                inner: Some((Arc::clone(self), key, false)),
            });
        };

        if let Some(until) = entry.open_until_ms {
            if now < until {
                entry.bypassed_flows += 1;
                self.dirty_receipt.store(true, Ordering::Release);
                return BypassDecision::AutoCircuitOpen {
                    reason: entry.last_reason.clone(),
                    remaining_ms: until - now,
                };
            }
            // Open 窗口已到期 → 进入 HalfOpen 单连接探测；并发其余连接在探测未决期间继续旁路
            let probing_active = entry
                .half_open_since_ms
                .is_some_and(|t| now.saturating_sub(t) < HALF_OPEN_LEASE_MS);
            if probing_active {
                entry.bypassed_flows += 1;
                return BypassDecision::AutoCircuitOpen {
                    reason: format!("{} (half-open probing)", entry.last_reason),
                    remaining_ms: 0,
                };
            }
            entry.half_open_since_ms = Some(now);
            self.dirty_receipt.store(true, Ordering::Release);
            return BypassDecision::ProceedMitm(MitmAttemptGuard {
                inner: Some((Arc::clone(self), key, true)),
            });
        }

        BypassDecision::ProceedMitm(MitmAttemptGuard {
            inner: Some((Arc::clone(self), key, false)),
        })
    }

    pub fn record_success_at(&self, key: &AutoBypassKey) {
        self.any_mitm_succeeded.store(true, Ordering::Release);
        let mut map = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        self.evict_if_full(&mut map, key);
        let entry = map.entry(key.clone()).or_default();
        let was_open = entry.open_until_ms.is_some() || entry.half_open_since_ms.is_some();
        entry.ever_succeeded = true;
        entry.consecutive_failures = 0;
        entry.trip_count = 0;
        entry.open_until_ms = None;
        entry.half_open_since_ms = None;
        if was_open {
            tracing::info!(
                process = %key.process,
                host = %key.host,
                ch_fp = format_args!("{:016x}", key.ch_fp),
                "MITM_BYPASS_RECOVERED: 半开探测握手成功，恢复正常 MITM 观测"
            );
            self.dirty_receipt.store(true, Ordering::Release);
        }
    }

    pub fn record_reject_at(
        &self,
        key: &AutoBypassKey,
        kind: RejectKind,
        reason: &str,
        now: u64,
    ) {
        let global_ok = self.any_mitm_succeeded.load(Ordering::Acquire);
        let mut map = self.breakers.lock().unwrap_or_else(|e| e.into_inner());
        self.evict_if_full(&mut map, key);
        let entry = map.entry(key.clone()).or_default();

        let in_half_open = entry.open_until_ms.is_some() || entry.half_open_since_ms.is_some();
        entry.half_open_since_ms = None;

        let window = if entry.ever_succeeded {
            MIXED_FAIL_WINDOW_MS
        } else {
            FRESH_FAIL_WINDOW_MS
        };
        if entry.last_failure_ms > 0 && now.saturating_sub(entry.last_failure_ms) > window {
            entry.consecutive_failures = 0;
        }
        entry.consecutive_failures += 1;
        entry.last_failure_ms = now;

        // 对从未成功完成过任何一次 MITM 握手的 (process, host, ch_fp)：
        // 在真实内核 TCP 栈上，TLS 1.3 客户端拒认服务端证书并关流时，因内核接收缓冲区尚有
        // 未读的 CertificateVerify/Finished，OS 会直接发 TCP RST 抹掉在途 Alert（表现为
        // Connection reset / handshake eof）。首次即熔断可保证客户端的第 1 次自动重试就直通自愈；
        // 若是 Happy Eyeballs 竞速取消了慢连接，并行获胜的那条连接紧接着完成 complete_tls 调
        // record_success 会立即清掉 Open 状态并置 ever_succeeded = true（此后需连续 3 次才熔断）。
        let threshold = if in_half_open
            || kind == RejectKind::ExplicitCertReject
            || !entry.ever_succeeded
        {
            1
        } else {
            3
        };

        if entry.consecutive_failures < threshold {
            return;
        }

        let ttl_ms = if !global_ok {
            UNVERIFIED_GLOBAL_TTL_MS
        } else if entry.ever_succeeded {
            MIXED_HOST_TTL_MS
        } else {
            let idx = (entry.trip_count as usize).min(PURE_BACKOFF_MS.len() - 1);
            PURE_BACKOFF_MS[idx]
        };
        entry.trip_count = entry.trip_count.saturating_add(1);
        entry.open_until_ms = Some(now + ttl_ms);
        entry.last_reason = summarize_reason(reason);
        self.dirty_receipt.store(true, Ordering::Release);
        tracing::info!(
            process = %key.process,
            host = %key.host,
            ch_fp = format_args!("{:016x}", key.ch_fp),
            ttl_ms,
            trips = entry.trip_count,
            reason = %entry.last_reason,
            "MITM_AUTO_BYPASS_TRIPPED: 检测到证书拒签，开启盲隧道熔断窗口"
        );
    }

    fn release_probe(&self, key: &AutoBypassKey) {
        if let Ok(mut map) = self.breakers.lock() {
            if let Some(entry) = map.get_mut(key) {
                entry.half_open_since_ms = None;
            }
        }
    }

    fn evict_if_full(&self, map: &mut HashMap<AutoBypassKey, BreakerEntry>, incoming: &AutoBypassKey) {
        if map.len() < MAX_AUTO_ENTRIES || map.contains_key(incoming) {
            return;
        }
        // 优先淘汰未处于 Open 态或最早失败的老条目
        let victim = map
            .iter()
            .min_by_key(|(_, v)| (v.open_until_ms.is_some(), v.last_failure_ms))
            .map(|(k, _)| k.clone());
        if let Some(k) = victim {
            map.remove(&k);
        }
    }

    pub fn build_applied(&self, now: u64) -> MitmBypassApplied {
        let snap = self
            .static_snap
            .read()
            .map(|g| Arc::clone(&g))
            .unwrap_or_else(|e| Arc::clone(&e.into_inner()));
        let mut auto_tripped = Vec::new();
        if let Ok(map) = self.breakers.lock() {
            for (k, v) in map.iter() {
                let Some(until) = v.open_until_ms else {
                    continue;
                };
                if now >= until && v.half_open_since_ms.is_none() {
                    continue;
                }
                let state = if now < until { "open" } else { "half_open" };
                auto_tripped.push(AutoTrippedSnapshot {
                    process: k.process.clone(),
                    host: k.host.clone(),
                    ch_fp: format!("{:016x}", k.ch_fp),
                    state: state.to_string(),
                    reason: v.last_reason.clone(),
                    trips: v.trip_count,
                    bypassed_flows: v.bypassed_flows,
                    expires_at_ms: until,
                });
            }
        }
        auto_tripped.sort_by(|a, b| a.host.cmp(&b.host).then_with(|| a.process.cmp(&b.process)));
        MitmBypassApplied {
            version: snap.config.version,
            applied_at: now,
            auto_bypass: snap.config.auto_bypass,
            rules: snap.config.rules.clone(),
            auto_tripped,
        }
    }

    pub fn flush_receipt_if_dirty(&self, data_dir: &Path) {
        if !self.dirty_receipt.swap(false, Ordering::AcqRel) {
            return;
        }
        let applied = self.build_applied(now_ms());
        if let Ok(json) = serde_json::to_string_pretty(&applied) {
            let _ = atomic_write(&mitm_bypass_applied_path(data_dir), &json);
        }
    }
}

fn summarize_reason(err: &str) -> String {
    let clean = err.trim();
    if clean.chars().count() <= 120 {
        clean.to_string()
    } else {
        let head: String = clean.chars().take(120).collect();
        format!("{head}…")
    }
}

pub fn is_upstream_mtls_reject(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("certificaterequired")
        || (lower.contains("received fatal alert:")
            && (lower.contains("badcertificate") || lower.contains("accessdenied")))
}

pub fn classify_client_tls_err(err: &str) -> Option<RejectKind> {
    let lower = err.to_ascii_lowercase();
    if lower.contains("received fatal alert:")
        && [
            "certificateunknown",
            "unknownca",
            "badcertificate",
            "certificateexpired",
            "certificaterevoked",
            "unsupportedcertificate",
            "accessdenied",
            "decrypterror",
            "handshakefailure",
            "insufficientsecurity",
        ]
        .iter()
        .any(|pat| lower.contains(pat))
    {
        return Some(RejectKind::ExplicitCertReject);
    }
    if [
        "tls handshake eof",
        "unexpected eof",
        "unexpectedeof",
        "connection reset",
        "broken pipe",
        "peer closed connection",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
    {
        return Some(RejectKind::SilentHandshakeAbort);
    }
    None
}

/// 宿主启动加载 `mitm-bypass.json`（缺失则自动生成默认文件）并写出首份生效回执。
pub fn load(data_dir: &Path) -> anyhow::Result<Arc<MitmBypassController>> {
    let cfg = ensure_mitm_bypass(data_dir)?;
    let ctrl = Arc::new(MitmBypassController::from_config(cfg));
    ctrl.flush_receipt_if_dirty(data_dir);
    Ok(ctrl)
}

/// 2 秒轮询 `mitm-bypass.json` 与 `mitm-bypass.clear.json`，并异步刷新 `mitm-bypass.applied.json`。
pub fn spawn_watcher(
    data_dir: PathBuf,
    ctrl: Arc<MitmBypassController>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_version = ctrl
            .static_snap
            .read()
            .map(|s| s.config.version)
            .unwrap_or(0);
        let mut last_clear = read_clear_token(&data_dir);
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            match load_mitm_bypass(&mitm_bypass_path(&data_dir)) {
                Ok(Some(cfg)) if cfg.version != last_version => {
                    last_version = cfg.version;
                    if let Err(e) = ctrl.apply_config(cfg) {
                        tracing::warn!(error = %e, "mitm-bypass.json 规则非法（维持上一版）");
                    } else {
                        tracing::info!(version = last_version, "mitm-bypass.json 热重载生效");
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "mitm-bypass.json 解析失败（维持上一版）");
                }
            }
            let clear_now = read_clear_token(&data_dir);
            if clear_now != last_clear {
                last_clear = clear_now;
                ctrl.clear_auto();
                ctrl.dirty_receipt.store(true, Ordering::Release);
                tracing::info!(clear_token = clear_now, "已清空自动 MITM 熔断旁路表");
            }
            ctrl.flush_receipt_if_dirty(&data_dir);
        }
    })
}

fn read_clear_token(data_dir: &Path) -> u64 {
    std::fs::read_to_string(mitm_bypass_clear_path(data_dir))
        .ok()
        .and_then(|t| serde_json::from_str::<MitmBypassClear>(&t).ok())
        .map(|c| c.clear_token)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_alert_trips_immediately_and_exponentially_backs_off() {
        let ctrl = Arc::new(MitmBypassController::default());
        // 先记一次其它主机的成功，确认全局 CA 已安装就绪（解除 10s 未验证封顶）
        let ok_key = AutoBypassKey::new(Some("Edge"), "api.openai.com", 0x1111);
        ctrl.record_success_at(&ok_key);

        let pin_key = AutoBypassKey::new(Some("WorkBuddy"), "sg.tgalileo.com", 0x2222);
        assert!(matches!(
            ctrl.check_before_mitm_at(Some("WorkBuddy"), "sg.tgalileo.com", 443, 0x2222, 1_000),
            BypassDecision::ProceedMitm(_)
        ));
        ctrl.record_reject_at(
            &pin_key,
            RejectKind::ExplicitCertReject,
            "TLS 握手失败: received fatal alert: CertificateUnknown",
            1_000,
        );

        // 第 1 次熔断：15s 窗口
        match ctrl.check_before_mitm_at(Some("WorkBuddy"), "sg.tgalileo.com", 443, 0x2222, 5_000) {
            BypassDecision::AutoCircuitOpen { remaining_ms, .. } => assert_eq!(remaining_ms, 11_000),
            _ => panic!("应当处于 Open 旁路态"),
        }

        // 16_000ms 到期 → 第 1 条连接进 HalfOpen 探测，并发第 2 条仍走旁路
        let probe = ctrl.check_before_mitm_at(Some("WorkBuddy"), "sg.tgalileo.com", 443, 0x2222, 16_000);
        assert!(matches!(probe, BypassDecision::ProceedMitm(_)));
        assert!(matches!(
            ctrl.check_before_mitm_at(Some("WorkBuddy"), "sg.tgalileo.com", 443, 0x2222, 16_100),
            BypassDecision::AutoCircuitOpen { .. }
        ));
        drop(probe);

        // HalfOpen 探测单次静默 EOF 即直接升级到 60s 退避（无需再凑 2 次）
        let _probe2 =
            ctrl.check_before_mitm_at(Some("WorkBuddy"), "sg.tgalileo.com", 443, 0x2222, 16_200);
        ctrl.record_reject_at(&pin_key, RejectKind::SilentHandshakeAbort, "tls handshake eof", 16_250);
        match ctrl.check_before_mitm_at(Some("WorkBuddy"), "sg.tgalileo.com", 443, 0x2222, 16_250) {
            BypassDecision::AutoCircuitOpen { remaining_ms, .. } => assert_eq!(remaining_ms, 60_000),
            _ => panic!("应当升级为 60s 退避"),
        }
    }

    #[test]
    fn mixed_host_resets_on_success_and_caps_ttl_at_15s() {
        let ctrl = Arc::new(MitmBypassController::default());
        let key = AutoBypassKey::new(Some("WorkBuddy"), "www.workbuddy.ai", 0xabcd);
        // 曾成功过（例如模型调用握手成功）
        ctrl.record_success_at(&key);

        // 偶发 2 次静默 EOF + 1 次成功（模拟 Edge/Codex Happy Eyeballs 预连接取消）→ 绝不熔断！
        ctrl.record_reject_at(&key, RejectKind::SilentHandshakeAbort, "tls handshake eof", 1_000);
        ctrl.record_reject_at(&key, RejectKind::SilentHandshakeAbort, "tls handshake eof", 1_100);
        assert!(matches!(
            ctrl.check_before_mitm_at(Some("WorkBuddy"), "www.workbuddy.ai", 443, 0xabcd, 1_150),
            BypassDecision::ProceedMitm(_)
        ));
        ctrl.record_success_at(&key);

        // 连续 3 次静默 EOF（模拟登录/刷积分连续重试）→ 触发 15s 短窗口放行，不指数拉长
        ctrl.record_reject_at(&key, RejectKind::SilentHandshakeAbort, "tls handshake eof", 2_000);
        ctrl.record_reject_at(&key, RejectKind::SilentHandshakeAbort, "tls handshake eof", 2_100);
        ctrl.record_reject_at(&key, RejectKind::SilentHandshakeAbort, "tls handshake eof", 2_200);
        match ctrl.check_before_mitm_at(Some("WorkBuddy"), "www.workbuddy.ai", 443, 0xabcd, 2_200) {
            BypassDecision::AutoCircuitOpen { remaining_ms, .. } => assert_eq!(remaining_ms, 15_000),
            _ => panic!("应当开启 15s 短旁路窗"),
        }
        // 不同 ch_fp 的同主机连接（如另一个 TLS 客户端栈发 /v2/chat/completions）完全不受波及！
        // 不同 ch_fp 的同主机连接（如另一个 TLS 客户端栈发 /v2/chat/completions）完全不受波及！
        assert!(matches!(
            ctrl.check_before_mitm_at(Some("WorkBuddy"), "www.workbuddy.ai", 443, 0x9999, 2_500),
            BypassDecision::ProceedMitm(_)
        ));
    }

    #[test]
    fn rustls_alert_strings_classified_as_explicit_reject() {
        for alert in [
            rustls::AlertDescription::UnknownCA,
            rustls::AlertDescription::CertificateUnknown,
            rustls::AlertDescription::BadCertificate,
            rustls::AlertDescription::AccessDenied,
            rustls::AlertDescription::DecryptError,
        ] {
            let s = rustls::Error::AlertReceived(alert).to_string();
            assert_eq!(
                classify_client_tls_err(&s),
                Some(RejectKind::ExplicitCertReject),
                "alert string was: {s}"
            );
        }
    }

    #[tokio::test]
    async fn real_tokio_rustls_unknown_issuer_server_side_error_is_classified() {
        let dir = tempfile::tempdir().unwrap();
        let lis_mat = llm_inspector_tls_mitm::CaStore::new(dir.path().join("lis")).init_at().unwrap();
        let other_mat = llm_inspector_tls_mitm::CaStore::new(dir.path().join("other")).init_at().unwrap();
        let auth = llm_inspector_tls_mitm::DynamicCertAuthority::new(
            lis_mat,
            llm_inspector_tls_mitm::CLIENT_ALPN,
        );

        let (client_io, server_io) = tokio::io::duplex(16384);
        let client_task = tokio::spawn(async move {
            use rustls::pki_types::pem::PemObject;
            let mut roots = rustls::RootCertStore::empty();
            roots
                .add(rustls::pki_types::CertificateDer::from_pem_slice(
                    other_mat.cert_pem.as_bytes(),
                ).unwrap())
                .unwrap();
            let ccfg = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
            let connector = tokio_rustls::TlsConnector::from(Arc::new(ccfg));
            let _ = connector
                .connect(
                    rustls::pki_types::ServerName::try_from("test.local".to_string()).unwrap(),
                    client_io,
                )
                .await;
        });

        let hello = llm_inspector_tls_mitm::peek_hello(server_io).await.unwrap();
        let err = llm_inspector_tls_mitm::complete_tls(&auth, hello, Some("test.local"), &[])
            .await
            .err()
            .expect("must fail");
        let _ = client_task.await;
        let msg = err.to_string();
        assert_eq!(
            classify_client_tls_err(&msg),
            Some(RejectKind::ExplicitCertReject),
            "actual complete_tls error was: {msg}"
        );
    }
}
