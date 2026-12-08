//! 存储门面：独立写线程 + 批量写入 + 完整性语义（A04）。
//!
//! 写线程持续排空队列；每条记录写入成功才标 Complete，失败标 StoreFailed
//! 并继续——**存储故障不阻塞队列消费，不传导到转发**。
//!
//! 37 号重构拆分：samples（full 样本落盘 + 工具）/ migrate（A11 键迁移）/
//! query（只读查询接口），对外路径 `trace_store::store::*` 不变。

pub mod chain;
mod migrate;
mod query;
mod samples;

pub use query::{CallDetail, CallFilter, CallRow, ModelSummary, ProviderSummary, Query, StatsRow};
pub(crate) use migrate::migrate_unknown_sample_keys;

use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;

use anyhow::Result;
use rusqlite::Connection;
use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};

use crate::schema::init_db;

/// 写入侧事件（Observer → Store 的接口）。
#[derive(Debug, Clone)]
pub enum StoreEvent {
    /// v4 两段写·第一段（方言 emit call_start）：request 确切即落 Pending 行
    CallStart {
        flow: u64,
        chain_id: String,
        mount_candidates: Vec<String>,
        /// v6：全量 contentId 列表（Writer 找到挂载点后截断再存 delta 列）
        content_ids: Vec<String>,
        chain_m1: String,
                /// v6：request_head_json 序列化
        head_json: String,
        /// 两段写配对唯一键（rt:<boot>:f<flow>:r<req>）
        runtime_key: String,
        source: String,
        provider: String,
        model: String,
        ts_start: u64,
        pid: Option<u32>,
        process_name: Option<String>,
        destination: String,
    },
    /// v4 两段写·第二段（方言 emit call_end）：UPDATE 补齐 → Complete
    CallEnd {
        session_key: String,
        call_id: String,
        response: String,
        ts_end: u64,
        stop_reason: String,
        parser_errors: u32,
        input_tokens: u64,
        output_tokens: u64,
    },
    /// v4：会话终结——悬空 Pending 行标 interrupted 结案（39 号 §5.3 兜底）
    SessionEnd {
        session_key: String,
        ts_end: u64,
    },
    /// 一次完整的 LLM 调用（经典路径：一次 INSERT 终审；FlowTracker finish 后发出）
    LlmCall {
        flow: u64,
        source: String,
        /// 54 号：两段写匹配键（经典路径 "{flow}:{req}"；无 Pending 行时回退 INSERT）
        call_id: String,
        ts_ms: u64,
        pid: Option<u32>,
        process_name: Option<String>,
        destination: String,
        provider: String,
        model: String,
        input_tokens: u64,
        output_tokens: u64,
        cache_read: u64,
        cache_write: u64,
        cache_read_in_input: bool,
        stop_reason: String,
        parser_errors: u32,
        duration_ms: u64,
        /// 序列化的请求 JSON（原样落盘——20 号裁定）
        request_json: Option<String>,
        /// 序列化的响应快照 JSON
        response_json: Option<String>,
    },
    /// Unknown 流量样本（A11 采样 / full 开发态共用；写入器按策略分流）
    /// 48 号：运行时更新采样策略（未知流量三档 / 脱敏 / host 收窄）。
    /// 写线程在事件边界应用——同一请求的样本一次性写入，不存在半份样本。
    SetSamplesCfg(Box<SamplesCfg>),
    UnknownSample {
        flow: u64,
        pid: Option<u32>,
        process_name: Option<String>,
        ts_ms: u64,
        host: String,
        path: String,
        url: String,
        method: String,
        content_type: Option<String>,
        req_headers: Vec<(String, String)>,
        req_body: Vec<u8>,
        req_decoded: Option<Vec<u8>>,
        resp_status: Option<u16>,
        resp_headers: Vec<(String, String)>,
        resp_body: Vec<u8>,
        resp_decoded: Option<Vec<u8>>,
    },
}

/// Unknown 流量存储策略（33 号：一个机制两档预设 + 关闭位）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownPolicy {
    /// A11 观测降噪：5 对/类/月进 unknown_samples 表
    Sample,
    /// 开发态/发现模式：完整成对样本落 samples/*.json（20 对/host/会话）
    Full,
    /// 不存（jsonl 仍有 FlowStart）
    Off,
}

/// 存储配置（33 号）
#[derive(Debug, Clone, Default)]
pub struct StoreConfig {
    pub unknown_policy: Option<UnknownPolicy>,
    /// 样本脱敏（20 号裁定：自用默认关；分发版默认开）
    pub redact: bool,
    /// full 模式可选 host 收窄
    pub record_host: Option<String>,
}

/// 存储句柄：send 端 + 关闭。
pub struct Store {
    tx: Option<std_mpsc::Sender<StoreEvent>>,
    handle: Option<JoinHandle<()>>,
    pub db_path: PathBuf,
    pub blobs_dir: PathBuf,
    cfg_unknown_policy: UnknownPolicy,
}

/// 46 号：观察者结账移 spawn_blocking 需要跨 move 持有 Store。
/// 克隆只复制发送端（handle 留原件独有——close 语义归原件，克隆 drop 不 join）。
impl Clone for Store {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            handle: None,
            db_path: self.db_path.clone(),
            blobs_dir: self.blobs_dir.clone(),
            cfg_unknown_policy: self.cfg_unknown_policy,
        }
    }
}

impl Store {
    /// 默认配置打开（A11 采样；兼容旧调用方）。
    pub fn open(base: &Path) -> Result<Self> {
        Self::open_with(base, StoreConfig::default())
    }

    /// 带策略打开（33 号：CLI/扩展按 capture 模式传入）。
    pub fn open_with(base: &Path, cfg: StoreConfig) -> Result<Self> {
        let db_path = base.join("traces.sqlite");
        let blobs_dir = base.join("blobs");
        std::fs::create_dir_all(&blobs_dir)?;

        let conn = init_db(&db_path)?;
        migrate_unknown_sample_keys(&conn, &blobs_dir);
        // 54 号：崩溃遗留的悬空 Pending（扩展进程死于请求中间）→ 诚实结案
        {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            // 年龄闸 1h：在途调用最长 ~10min（conv 超时）；新鲜的留着等 CallEnd
            //（39 号承诺：写线程重启后兜底定位仍可结案），孤儿延迟结案
            let swept = conn.execute(
                "UPDATE calls SET stop_reason='interrupted', completeness='Complete',
                    duration_ms=?1 - ts_ms
                 WHERE completeness='Pending' AND ts_ms < ?1 - ?2",
                rusqlite::params![now_ms, 3_600_000_i64],
            )?;
            if swept > 0 {
                tracing::info!(swept, "54 号：启动清扫悬空 Pending → interrupted");
            }
        }
        let (tx, rx) = std_mpsc::channel::<StoreEvent>();

        let blobs = blobs_dir.clone();
        let samples_dir = base.join("samples");
        let samples_cfg = SamplesCfg {
            policy: cfg.unknown_policy.clone().unwrap_or(UnknownPolicy::Sample),
            redact: cfg.redact,
            record_host: cfg.record_host.clone(),
        };
        let handle = std::thread::Builder::new()
            .name("trace-writer".into())
            .spawn(move || {
                let mut writer = Writer {
                    conn,
                    blobs,
                    samples_dir,
                    samples_cfg,
                    call_rows: Default::default(),
                };
                writer.run(rx);
            })?;

        Ok(Store {
            tx: Some(tx),
            handle: Some(handle),
            db_path,
            blobs_dir,
            cfg_unknown_policy: cfg.unknown_policy.clone().unwrap_or(UnknownPolicy::Sample),
        })
    }

    /// 发射事件到写线程（非阻塞；写线程持续排空）。
    pub fn send(&self, ev: StoreEvent) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(ev);
        }
    }

    /// 当前 Unknown 策略（full 模式判定用：全留档调试增强）。
    pub fn unknown_policy(&self) -> UnknownPolicy {
        self.cfg_unknown_policy
    }

    /// 48 号：运行时热更新采样策略（经写线程事件边界应用）。
    pub fn set_samples_cfg(&self, cfg: SamplesCfg) {
        self.send(StoreEvent::SetSamplesCfg(Box::new(cfg)));
    }

    /// 优雅关闭（等待写线程排空）。
    /// 必须置 None 关闭原始发送端——此前误 drop clone，通道永不关，
    /// 写线程 join 永久挂起（2026-12-05 测试挂死根因）。
    pub fn close(&mut self) {
        self.tx = None;
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.close();
    }
}

// Drop 语义修正：需要显式 drop 原始 tx。用 wrapper 避免 clone 泄漏。
struct Writer {
    conn: Connection,
    blobs: PathBuf,
    samples_dir: PathBuf,
    samples_cfg: SamplesCfg,
    /// v4 两段写映射：(session_key, call_id) → calls.rowid（重启丢失由兜底路径处理）
    call_rows: std::collections::HashMap<(String, String), i64>,
}

/// 采样策略（33 号；48 号起可运行时更新）
#[derive(Debug, Clone)]
pub struct SamplesCfg {
    pub policy: UnknownPolicy,
    pub redact: bool,
    pub record_host: Option<String>,
}
/// 单样本体积上限（b64 前）
pub(crate) const SAMPLE_MAX: usize = 2 * 1024 * 1024;

/// 静态资源过滤（33 号评审 #1）：true = 跳过不录。
/// 黑名单制——未知类型保留（发现语义）。
fn is_static_resource(req_ct: Option<&str>, resp_ct: Option<&str>) -> bool {
    let ct = resp_ct
        .or(req_ct)
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    ct.starts_with("image/")
        || ct.starts_with("font/")
        || ct.starts_with("audio/")
        || ct.starts_with("video/")
        || ct == "text/css"
        || ct.contains("javascript")
}

/// 脱敏（33 号评审 #2）：--redact 时替换鉴权头
fn redact_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    const SENSITIVE: &[&str] = &[
        "cookie",
        "set-cookie",
        "authorization",
        "proxy-authorization",
        "x-api-key",
    ];
    headers
        .iter()
        .map(|(k, v)| {
            if SENSITIVE.contains(&k.to_ascii_lowercase().as_str()) {
                (k.clone(), "[REDACTED]".to_string())
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
}

fn b64(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// 文件名安全化
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
        .collect()
}

/// ts_ms → "YYYY-MM"（UTC，civil-from-days，无 chrono 依赖）。
pub fn month_str(ts_ms: u64) -> String {
    let days = (ts_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y0 = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y0 + 1 } else { y0 };
    format!("{y:04}-{m:02}")
}

/// 数据目录属主的 uid/gid（root 扩展写入用户目录后 chown 归还——33 号实测坑：
/// 系统 0700 + root 属主 = 用户自己进不去 samples/）
#[cfg(unix)]
fn dir_owner(path: &std::path::Path) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::metadata(path).ok()?;
    Some((md.uid(), md.gid()))
}

#[cfg(unix)]
fn chown_to_owner(file: &std::path::Path, owner_dir: &std::path::Path) {
    use std::os::unix::fs::chown;
    if let Some((uid, gid)) = dir_owner(owner_dir) {
        let _ = chown(file, Some(uid), Some(gid));
    }
}

fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

impl Writer {
    /// 消费循环：排空事件队列（LlmCall → SQLite；UnknownSample → 按策略）。
    fn run(&mut self, rx: std_mpsc::Receiver<StoreEvent>) {
        for ev in rx {
            if let Err(e) = self.handle(ev) {
                tracing::error!(error = %e, "存储写入失败（StoreFailed，继续排空）");
            }
        }
    }

    fn handle(&mut self, ev: StoreEvent) -> Result<()> {
        match ev {
            StoreEvent::SetSamplesCfg(cfg) => {
                tracing::info!(?cfg, "48 号：采样策略热更新生效");
                self.samples_cfg = *cfg;
                Ok(())
            }
            StoreEvent::SessionEnd { session_key, ts_end } => {
                // conv 回收：该会话的悬空 Pending 行如实结案（stopReason=interrupted）
                tracing::info!(session = %session_key, "v4 SessionEnd：悬空 Pending 标 interrupted");
                self.conn.execute(
                    "UPDATE calls SET stop_reason='interrupted', completeness='Complete',
                        duration_ms=?1 - ts_ms
                     WHERE prev_id=?2 AND completeness='Pending'",
                    rusqlite::params![ts_end as i64, session_key],
                )?;
                self.conn.execute(
                    "UPDATE sessions SET ended_ms=?1, status='closed' WHERE session_key=?2",
                    rusqlite::params![ts_end as i64, session_key],
                )?;
                Ok(())
            }
            StoreEvent::CallStart {
                flow,
                chain_id,
                mount_candidates,
                content_ids,
                chain_m1,
                                head_json,
                runtime_key,
                source,
                provider,
                model,
                ts_start,
                pid,
                process_name,
                destination,
            } => {
                // v6：挂载点查 + INSERT Pending 行
                let mount_hit = crate::store::chain::find_mount(&self.conn, &mount_candidates);

                // 截断：找到挂载点后，只保留新增项（去掉已被链覆盖的前缀）
                let delta = crate::store::chain::truncate_delta(
                    &content_ids, &mount_candidates, &mount_hit,
                );
                self.conn.execute(
                    "INSERT INTO calls (ts_ms, runtime_key, chain_id, prev_id, delta, chain_m1,                                         pid, process_name, destination, provider, model,
                                        source, request_head_json, completeness)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 'Pending')
                     ON CONFLICT(runtime_key) DO NOTHING",
                    rusqlite::params![ts_start as i64, runtime_key, chain_id, mount_hit,
                                      delta, chain_m1,
                                      pid, process_name, destination, provider, model,
                                      source, head_json],
                )?;
                Ok(())
            }
            StoreEvent::CallEnd {
                session_key,
                call_id,
                response,
                ts_end,
                stop_reason,
                parser_errors,
                input_tokens,
                output_tokens,
            } => {
                // 39 号两段写·第二段：UPDATE 补齐 → Complete（duration 从行内 ts_ms 倒算）
                self.conn.execute(
                    "UPDATE calls SET response_blob_ref=?1, duration_ms=?2 - ts_ms, stop_reason=?3,
                        parser_errors=?4, input_tokens=?5, output_tokens=?6,
                        completeness='Complete'
                     WHERE runtime_key=?7 AND completeness='Pending'",
                    rusqlite::params![response, ts_end as i64, stop_reason, parser_errors,
                                      input_tokens as i64, output_tokens as i64, call_id],
                )?;
                Ok(())
            }
            StoreEvent::LlmCall {
                flow,
                source,
                call_id,
                ts_ms,
                pid,
                process_name,
                destination,
                provider,
                model,
                input_tokens,
                output_tokens,
                cache_read,
                cache_write,
                cache_read_in_input,
                stop_reason,
                parser_errors,
                duration_ms,
                request_json,
                response_json,
                ..
            } => {
                // 54 号两段写·第二段：优先 UPDATE 本调用的 Pending 行
                //（request blob 已在第一段持久——不重写；两段路径 request_json=None）
                let response_ref = response_json
                    .as_deref()
                    .map(|j| self.write_blob(j.as_bytes()));
                let updated = self.conn.execute(
                    "UPDATE calls SET flow_id=?1, source=?2, pid=?3, process_name=?4, destination=?5,
                        provider=?6, model=?7, input_tokens=?8, output_tokens=?9, cache_read=?10,
                        cache_write=?11, cache_read_in_input=?12, stop_reason=?13, parser_errors=?14,
                        duration_ms=?15, response_blob_ref=?16, completeness='Complete'
                     WHERE runtime_key=?17 AND completeness='Pending'",
                    rusqlite::params![
                        flow,
                        source,
                        pid,
                        process_name,
                        destination,
                        provider,
                        model,
                        input_tokens as i64,
                        output_tokens as i64,
                        cache_read as i64,
                        cache_write as i64,
                        cache_read_in_input as i64,
                        stop_reason,
                        parser_errors,
                        duration_ms as i64,
                        response_ref.clone().unwrap_or_default(),
                        call_id,
                    ],
                )?;
                if updated > 0 {
                    return Ok(());
                }
                // 回退：无 Pending 行（ResponseStart 未到/旧路径/异常）→ 一次性 INSERT
                let request_ref = request_json
                    .as_deref()
                    .map(|j| self.write_blob(j.as_bytes()));
                self.conn.execute(
                    "INSERT INTO calls (ts_ms, runtime_key, chain_id, flow_id, pid, process_name, destination,
                        provider, model, input_tokens, output_tokens, cache_read, cache_write,
                        cache_read_in_input, stop_reason, parser_errors, duration_ms, source,
                        response_blob_ref, completeness)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, 'Complete')",
                    rusqlite::params![
                        ts_ms as i64,
                        call_id,
                        format!("ar:fallback:{}", call_id),
                        flow,
                        pid,
                        process_name,
                        destination,
                        provider,
                        model,
                        input_tokens as i64,
                        output_tokens as i64,
                        cache_read as i64,
                        cache_write as i64,
                        cache_read_in_input as i64,
                        stop_reason,
                        parser_errors,
                        duration_ms as i64,
                        source,
                        response_ref.unwrap_or_default(),
                    ],
                )?;
                Ok(())
            }
            StoreEvent::UnknownSample {
                flow,
                pid,
                process_name,
                ts_ms,
                host,
                path,
                url,
                method,
                content_type,
                req_headers,
                req_body,
                req_decoded,
                resp_status,
                resp_headers,
                resp_body,
                resp_decoded,
            } => {
                // 静态资源一律不录（两档共用；33 号评审 #1）
                let resp_ct = header_value(&resp_headers, "content-type");
                if is_static_resource(content_type.as_deref(), resp_ct.as_deref()) {
                    return Ok(());
                }
                match self.samples_cfg.policy {
                    UnknownPolicy::Off => Ok(()),
                    UnknownPolicy::Sample => {
                        // A11 修订（2026-12-05）：键 = host + 归一化路径（去 query、
                        // ID 段 → {id}）；每类**滚动保留最近 5 条**（先插后删最老，
                        // 无月窗）。计数持久于 sqlite，跨重启。
                        let norm = crate::sampling::normalize_endpoint_path(&path);
                        let preview: Vec<u8> = req_body.iter().copied().take(1024 * 1024).collect();
                        let body_ref = self.write_blob(&preview);
                        let body_size = req_body.len() as i64;
                        self.conn.execute(
                            "INSERT INTO unknown_samples (month, host, path, ts_ms, method, content_type, body_ref, body_size)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                            rusqlite::params![month_str(ts_ms), host, norm, ts_ms as i64, method, content_type, body_ref, body_size],
                        )?;
                        self.evict_overflow(&host, &norm);
                        Ok(())
                    }
                    UnknownPolicy::Full => self.write_full_sample(
                        flow, &pid, &process_name, ts_ms, &host, &url, &method,
                        &content_type, &req_headers, &req_body, req_decoded.as_ref(),
                        resp_status, &resp_headers, &resp_body, resp_decoded.as_ref(),
                    ),
                }
            }
        }
    }

}
#[cfg(test)]
mod tests {
    use super::*;

    

    #[test]
    fn unknown_sampling_quota() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        for i in 0..8 {
            store.send(StoreEvent::UnknownSample {
                flow: i,
                pid: None,
                process_name: None,
                ts_ms: i,
                host: "example.com".into(),
                path: "/api".into(),
                url: "https://example.com/api".into(),
                method: "GET".into(),
                content_type: Some("text/html".into()),
                req_headers: vec![],
                req_body: format!("body-{i}").into_bytes(),
                req_decoded: None,
                resp_status: Some(200),
                resp_headers: vec![("content-type".into(), "text/html".into())],
                resp_body: b"<html></html>".to_vec(),
                resp_decoded: None,
            });
        }
        store.close();

        let q = Query::open(&dir.path().join("traces.sqlite")).unwrap();
        let (count, min_ts, max_ts): (i64, i64, i64) = q
            .conn
            .query_row(
                "SELECT COUNT(*), MIN(ts_ms), MAX(ts_ms) FROM unknown_samples WHERE host='example.com'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(count, 5, "每类滚动保留 5 条");
        assert_eq!((min_ts, max_ts), (3, 7), "留下的是最新的（3..7），最老的 0/1/2 被逐出");
    }

    #[test]
    fn sample_key_collapses_query_and_id_variants() {
        // 归一化键：query 变体 + UUID 变体 → 同一类，共享 5 条滚动配额
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let variants = [
            "/conversation/11111111-2222-3333-4444-555555555555",
            "/conversation/99999999-8888-7777-6666-555555555555?preview=true",
            "/conversation/abc123def456abc123def456abc123de",
            "/conversation/777",
            "/conversation/6b13ab53-5bec-83eb-be43-5d44ca29e2c8",
            "/conversation/12345678-1234-1234-1234-123456789012",
            "/conversation/deadbeefdeadbeefdeadbeefdeadbeef",
        ];
        for (i, p) in variants.iter().enumerate() {
            store.send(StoreEvent::UnknownSample {
                flow: i as u64,
                pid: None,
                process_name: None,
                ts_ms: i as u64,
                host: "chat.example.com".into(),
                path: p.to_string(),
                url: format!("https://chat.example.com{p}"),
                method: "POST".into(),
                content_type: Some("application/json".into()),
                req_headers: vec![],
                req_body: format!("body-{i}").into_bytes(),
                req_decoded: None,
                resp_status: Some(200),
                resp_headers: vec![("content-type".into(), "application/json".into())],
                resp_body: b"{}".to_vec(),
                resp_decoded: None,
            });
        }
        store.close();

        let q = Query::open(&dir.path().join("traces.sqlite")).unwrap();
        let (count, distinct_paths): (i64, i64) = q
            .conn
            .query_row(
                "SELECT COUNT(*), COUNT(DISTINCT path) FROM unknown_samples WHERE host='chat.example.com'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(distinct_paths, 1, "全部变体归一化到同一个类");
        assert_eq!(count, 5, "滚动保留最近 5 条（ts 2..6）");
    }
}


// two_phase_tests: v6 重写待做（60 号管线接通后）


// session_end_tests: v6 重写待做（60 号管线接通后）

