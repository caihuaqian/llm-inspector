//! 存储门面：独立写线程 + 批量写入 + 完整性语义（A04）。
//!
//! 写线程持续排空队列；每条记录写入成功才标 Complete，失败标 StoreFailed
//! 并继续——**存储故障不阻塞队列消费，不传导到转发**。
//!
//! 37 号重构拆分：samples（full 样本落盘 + 工具）/ migrate（A11 键迁移）/
//! query（只读查询接口），对外路径 `trace_store::store::*` 不变。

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
        session_key: String,   // 已归一（含前缀）
        call_id: String,       // 方言生成的 conv 内唯一标识
        source: String,
        provider: String,
        model: String,
        request: String,
        ts_start: u64,
        /// 54 号：进程归属第一段就落行（Pending 期间页面如实显示；
        /// v4 网页路径无进程身份 → None）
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
        content_preview: Option<String>,
        duration_ms: u64,
        /// 会话关联键（网页版 conversationId / Responses 链 / 前缀哈希）
        conversation_key: Option<String>,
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
                     WHERE conversation_key=?2 AND completeness='Pending'",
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
                session_key,
                call_id,
                source,
                provider,
                model,
                request,
                ts_start,
                pid,
                process_name,
                destination,
            } => {
                // 39 号两段写·第一段：session 幂等首建 + Pending 行（request 即刻持久）
                self.conn.execute(
                    "INSERT OR IGNORE INTO sessions (session_key, source, started_ms, status)
                     VALUES (?1, ?2, ?3, 'active')",
                    rusqlite::params![session_key, source, ts_start as i64],
                )?;
                let req_ref = self.write_blob(request.as_bytes());
                self.conn.execute(
                    "INSERT INTO calls (flow_id, source, ts_ms, pid, process_name, destination,
                                        provider, model, conversation_key,
                                        request_blob_ref, call_id, completeness)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'Pending')",
                    rusqlite::params![flow, source, ts_start as i64, pid, process_name,
                                      destination, provider, model, session_key, req_ref, call_id],
                )?;
                let rowid = self.conn.last_insert_rowid();
                tracing::info!(session = %session_key, call = %call_id, rowid,
                    "v4 CallStart 落库（Pending）");
                self.call_rows.insert((session_key, call_id), rowid);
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
                let rowid: i64 = match self.call_rows.remove(&(session_key.clone(), call_id.clone())) {
                    Some(r) => r,
                    None => self
                        .conn
                        .query_row(
                            "SELECT id FROM calls WHERE conversation_key=?1 AND call_id=?2
                                 AND completeness='Pending'
                             ORDER BY id DESC LIMIT 1",
                            rusqlite::params![session_key, call_id],
                            |r| r.get(0),
                        )
                        .optional()?
                        .ok_or_else(|| anyhow::anyhow!("CallEnd({call_id}) 无对应 Pending 行"))?,
                };
                let preview: String = response.chars().take(200).collect();
                let resp_ref = self.write_blob(response.as_bytes());
                tracing::info!(session = %session_key, call = %call_id, rowid,
                    "v4 CallEnd 结案（Complete）");
                self.conn.execute(
                    "UPDATE calls SET response_blob_ref=?1, duration_ms=?2 - ts_ms, stop_reason=?3,
                        parser_errors=?4, input_tokens=?5, output_tokens=?6, content_preview=?7,
                        completeness='Complete'
                     WHERE id=?8",
                    rusqlite::params![resp_ref, ts_end as i64, stop_reason, parser_errors,
                                      input_tokens as i64, output_tokens as i64, preview, rowid],
                )?;
                self.conn.execute(
                    "UPDATE sessions SET last_active_ms=?1 WHERE session_key=?2",
                    rusqlite::params![ts_end as i64, session_key],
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
                content_preview,
                duration_ms,
                conversation_key,
                request_json,
                response_json,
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
                        content_preview=?15, duration_ms=?16, conversation_key=?17,
                        response_blob_ref=?18, completeness='Complete'
                     WHERE conversation_key=?17 AND call_id=?19 AND completeness='Pending'",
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
                        content_preview,
                        duration_ms as i64,
                        conversation_key,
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
                    "INSERT INTO calls (flow_id, source, ts_ms, pid, process_name, destination, provider, model,
                        input_tokens, output_tokens, cache_read, cache_write, cache_read_in_input,
                        stop_reason, parser_errors, content_preview, duration_ms, conversation_key, completeness,
                        request_blob_ref, response_blob_ref, call_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
                    rusqlite::params![
                        flow,
                        source,
                        ts_ms as i64,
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
                        content_preview,
                        duration_ms as i64,
                        conversation_key,
                        // A04：写成功即 Complete（本行 INSERT 成功执行到此处）
                        "Complete",
                        request_ref.unwrap_or_default(),
                        response_ref.unwrap_or_default(),
                        call_id,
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
    fn store_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.send(StoreEvent::LlmCall {
            flow: 1,
            source: "codex".into(),
            call_id: String::new(),
            ts_ms: 12345,
            pid: Some(42),
            process_name: Some("codex".into()),
            destination: "chatgpt.com".into(),
            provider: "OpenAiResponses".into(),
            model: "gpt-6.1-sol".into(),
            input_tokens: 100,
            output_tokens: 5,
            cache_read: 90,
            cache_write: 0,
            cache_read_in_input: true,
            stop_reason: "completed".into(),
            parser_errors: 0,
            content_preview: Some("hello".into()),
            duration_ms: 1234,
            conversation_key: None,
            request_json: Some(r#"{"model":"gpt-6.1"}"#.into()),
            response_json: Some(r#"{"output":[]}"#.into()),
        });
        store.close();

        let q = Query::open(&dir.path().join("traces.sqlite")).unwrap();
        let calls = q.list_calls(10).unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].provider, "OpenAiResponses");
        assert_eq!(calls[0].completeness, "Complete");
        assert_eq!(calls[0].input_tokens, 100);

        let detail = q.get_call(calls[0].id).unwrap().unwrap();
        assert_eq!(detail.model, "gpt-6.1-sol");
        assert!(detail.request_blob_ref.is_some());
    }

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


#[cfg(test)]
mod two_phase_tests {
    /// 真实时钟基点（启动清扫年龄闸要求 ts 在"现在"附近——1.797e12 ≈ 2026-12）
    const TS0: u64 = 1_797_000_000_000;

    /// 54 号：经典路径两段写——CallStart(Pending) → LlmCall(call_id) UPDATE 补全，
    /// 单行 Complete，request blob 保留（LlmCall 不重写请求）。
    #[test]
    fn classic_two_phase_upsert() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(dir.path()).unwrap();
        store.send(crate::StoreEvent::CallStart {
            flow: 9,
            session_key: "s1".into(),
            call_id: "9:1".into(),
            source: "agy".into(),
            provider: "AnthropicMessages".into(),
            model: "GLM-5.3".into(),
            request: r#"{"model":"GLM-5.3"}"#.into(),
            ts_start: 1000,
            pid: Some(42),
            process_name: Some("/bin/agy".into()),
            destination: "api.x.com".into(),
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        {
            // 中途检查：Pending 行已带进程归属（54 号——不再显示"未识别进程"）
            let q = crate::Query::open(&dir.path().join("traces.sqlite")).unwrap();
            let row = q.conn
                .query_row(
                    "SELECT completeness, pid, process_name, destination FROM calls",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, String>(3)?)),
                )
                .unwrap();
            assert_eq!(row.0, "Pending");
            assert_eq!(row.1, Some(42), "pid 第一段已落行");
            assert_eq!(row.2.as_deref(), Some("/bin/agy"));
            assert_eq!(row.3, "api.x.com");
        }
        store.send(crate::StoreEvent::LlmCall {
            flow: 9,
            source: "agy".into(),
            call_id: "9:1".into(),
            ts_ms: 1000,
            pid: Some(42),
            process_name: Some("/bin/agy".into()),
            destination: "api.x.com".into(),
            provider: "AnthropicMessages".into(),
            model: "GLM-5.3".into(),
            input_tokens: 100,
            output_tokens: 7,
            cache_read: 50,
            cache_write: 0,
            cache_read_in_input: true,
            stop_reason: "end_turn".into(),
            parser_errors: 0,
            content_preview: Some("hi".into()),
            duration_ms: 5000,
            conversation_key: Some("s1".into()),
            request_json: None, // 两段路径：请求 blob 已在 Pending 行
            response_json: Some(r#"{"content":"hi"}"#.into()),
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        let q = crate::Query::open(&dir.path().join("traces.sqlite")).unwrap();
        let n: i64 = q.conn.query_row("SELECT COUNT(*) FROM calls", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1, "upsert 不产生第二行");
        let row = q.conn
            .query_row(
                "SELECT completeness, model, input_tokens, stop_reason, request_blob_ref != '', response_blob_ref != '', call_id FROM calls",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?, r.get::<_, bool>(4)?, r.get::<_, bool>(5)?, r.get::<_, String>(6)?)),
            )
            .unwrap();
        assert_eq!(row.0, "Complete");
        assert_eq!(row.1, "GLM-5.3");
        assert_eq!(row.2, 100);
        assert_eq!(row.3, "end_turn");
        assert!(row.4, "request blob 保留（第一段写入）");
        assert!(row.5, "response blob 补写");
        assert_eq!(row.6, "9:1");
    }

    /// 54 号：无 Pending 行的 LlmCall → 回退一次性 INSERT（call_id 落列）。
    #[test]
    fn classic_llmcall_fallback_insert() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::Store::open(dir.path()).unwrap();
        store.send(crate::StoreEvent::LlmCall {
            flow: 3,
            source: "x".into(),
            call_id: "3:1".into(),
            ts_ms: 1,
            pid: None,
            process_name: None,
            destination: String::new(),
            provider: "OpenAiChatCompletions".into(),
            model: "m".into(),
            input_tokens: 1,
            output_tokens: 1,
            cache_read: 0,
            cache_write: 0,
            cache_read_in_input: false,
            stop_reason: "stop".into(),
            parser_errors: 0,
            content_preview: None,
            duration_ms: 0,
            conversation_key: None,
            request_json: Some("{}".into()),
            response_json: None,
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        let q = crate::Query::open(&dir.path().join("traces.sqlite")).unwrap();
        let row = q.conn
            .query_row("SELECT completeness, call_id FROM calls", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .unwrap();
        assert_eq!((row.0.as_str(), row.1.as_str()), ("Complete", "3:1"));
    }

    /// 54 号：启动清扫——悬空 Pending → interrupted（崩溃诚实性）。
    #[test]
    fn boot_sweep_marks_dangling_pending_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = crate::Store::open(dir.path()).unwrap();
            store.send(crate::StoreEvent::CallStart {
                flow: 1,
                session_key: "s".into(),
                call_id: "1:1".into(),
                source: String::new(),
                provider: "P".into(),
                model: String::new(),
                request: String::new(),
                ts_start: 1000,
                pid: None,
                process_name: None,
                destination: String::new(),
            });
            std::thread::sleep(std::time::Duration::from_millis(150));
        } // drop 关写线程（排空）
        let _store2 = crate::Store::open(dir.path()).unwrap(); // 重开 → 触发清扫
        std::thread::sleep(std::time::Duration::from_millis(150));
        let q = crate::Query::open(&dir.path().join("traces.sqlite")).unwrap();
        let row = q.conn
            .query_row("SELECT completeness, stop_reason FROM calls", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .unwrap();
        assert_eq!((row.0.as_str(), row.1.as_str()), ("Complete", "interrupted"));
    }

    use super::*;

    /// 39 号两段写：CallStart 落 Pending（request 即刻持久）→ CallEnd 补齐 Complete；
    /// session 行随首条 CallStart 幂等建立；映射丢失走兜底定位。
    #[test]
    fn call_start_then_end_full_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.send(StoreEvent::CallStart {
            flow: 7,
            session_key: "web:s1".into(),
            call_id: "c1".into(),
            source: "agy".into(),
            provider: "WebGemini".into(),
            model: "Gemini 网页版".into(),
            request: "什么是记忆引擎?".into(),
            ts_start: TS0,
            pid: None,
            process_name: None,
            destination: String::new(),
        });
        store.close();
        // 中途检查：Pending 已持久（模拟观察者死亡后 request 不蒸发）
        {
            let q = Query::open(&dir.path().join("traces.sqlite")).unwrap();
            let (completeness, req): (String, Option<String>) = q.conn
                .query_row("SELECT completeness, request_blob_ref FROM calls", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!(completeness, "Pending");
            assert!(req.is_some_and(|h| !h.is_empty()), "request blob 已落盘");
            let (sess, src, status): (String, String, String) = q.conn
                .query_row("SELECT session_key, source, status FROM sessions", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .unwrap();
            assert_eq!((sess.as_str(), src.as_str(), status.as_str()), ("web:s1", "agy", "active"));
        }
        // 第二段（新 Store 实例 = 映射丢失，走兜底定位）
        let mut store2 = Store::open(dir.path()).unwrap();
        store2.send(StoreEvent::CallEnd {
            session_key: "web:s1".into(),
            call_id: "c1".into(),
            response: "记忆是状态机，知识库是函数。".into(),
            ts_end: TS0 + 60_000,
            stop_reason: "done".into(),
            parser_errors: 0,
            input_tokens: 0,
            output_tokens: 0,
        });
        store2.close();
        let q = Query::open(&dir.path().join("traces.sqlite")).unwrap();
        let (completeness, dur, stop, preview): (String, i64, String, String) = q.conn
            .query_row(
                "SELECT completeness, duration_ms, stop_reason, COALESCE(content_preview,'') FROM calls",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(completeness, "Complete");
        assert_eq!(dur, 60000, "duration = ts_end - ts_start");
        assert_eq!(stop, "done");
        assert!(preview.contains("状态机"));
        let last_active: i64 = q.conn
            .query_row("SELECT last_active_ms FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(last_active, TS0 as i64 + 60_000);
    }
}

#[cfg(test)]
mod session_end_tests {
    use super::*;

    /// 39 号 §5.3 兜底：call_end 永不到达（会话被杀）→ SessionEnd 把悬空
    /// Pending 标 interrupted 结案；session 行关闭。
    #[test]
    fn session_end_marks_dangling_pending_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        store.send(StoreEvent::CallStart {
            flow: 1,
            session_key: "web:s9".into(),
            call_id: "c1".into(),
            source: "gemini.google.com".into(),
            provider: "WebGemini".into(),
            model: String::new(),
            request: "问题".into(),
            ts_start: 1000,
            pid: None,
            process_name: None,
            destination: String::new(),
        });
        store.send(StoreEvent::SessionEnd {
            session_key: "web:s9".into(),
            ts_end: 60000,
        });
        store.close();
        let q = Query::open(&dir.path().join("traces.sqlite")).unwrap();
        let (stop, completeness, dur): (String, String, i64) = q.conn
            .query_row(
                "SELECT COALESCE(stop_reason,''), completeness, duration_ms FROM calls",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((stop.as_str(), completeness.as_str()), ("interrupted", "Complete"));
        assert_eq!(dur, 59000, "duration 到被杀时刻");
        let (status, ended): (String, i64) = q.conn
            .query_row("SELECT status, COALESCE(ended_ms,0) FROM sessions", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((status.as_str(), ended), ("closed", 60000));
    }
}
