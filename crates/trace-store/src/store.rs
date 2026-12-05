//! 存储门面：独立写线程 + 批量写入 + 完整性语义（A04）。
//!
//! 写线程持续排空队列；每条记录写入成功才标 Complete，失败标 StoreFailed
//! 并继续——**存储故障不阻塞队列消费，不传导到转发**。

use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;

use anyhow::Result;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::schema::init_db;

/// 写入侧事件（Observer → Store 的接口）。
#[derive(Debug, Clone)]
pub enum StoreEvent {
    /// 一次完整的 LLM 调用（FlowTracker finish 后发出）
    LlmCall {
        flow: u64,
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
#[derive(Debug, Clone, PartialEq)]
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
                    full_count: Default::default(),
                };
                writer.run(rx);
            })?;

        Ok(Store {
            tx: Some(tx),
            handle: Some(handle),
            db_path,
            blobs_dir,
        })
    }

    /// 发射事件到写线程（非阻塞；写线程持续排空）。
    pub fn send(&self, ev: StoreEvent) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(ev);
        }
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
    /// full 档每 host 会话计数（33 号护栏：20 对/host/会话）
    full_count: std::collections::HashMap<String, usize>,
}

struct SamplesCfg {
    policy: UnknownPolicy,
    redact: bool,
    record_host: Option<String>,
}

const FULL_PER_HOST: usize = 20;
/// 单样本体积上限（b64 前）
const SAMPLE_MAX: usize = 2 * 1024 * 1024;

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

fn text_of(data: &[u8]) -> String {
    String::from_utf8_lossy(data).into_owned()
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
    fn run(&mut self, rx: std_mpsc::Receiver<StoreEvent>) {
        for ev in rx {
            if let Err(e) = self.handle(ev) {
                tracing::error!(error = %e, "存储写入失败（StoreFailed，继续排空）");
            }
        }
    }

    fn handle(&mut self, ev: StoreEvent) -> Result<()> {
        match ev {
            StoreEvent::LlmCall {
                flow,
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
                let request_ref = request_json
                    .as_deref()
                    .map(|j| self.write_blob(j.as_bytes()));
                let response_ref = response_json
                    .as_deref()
                    .map(|j| self.write_blob(j.as_bytes()));
                self.conn.execute(
                    "INSERT INTO calls (flow_id, ts_ms, pid, process_name, destination, provider, model,
                        input_tokens, output_tokens, cache_read, cache_write, cache_read_in_input,
                        stop_reason, parser_errors, content_preview, duration_ms, conversation_key, completeness,
                        request_blob_ref, response_blob_ref)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
                    rusqlite::params![
                        flow,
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
                        // A11：5 对/类/月（请求体 1MB 预览进 blob）
                        let month = month_str(ts_ms);
                        let count: i64 = self.conn.query_row(
                            "SELECT COUNT(*) FROM unknown_samples WHERE month=?1 AND host=?2 AND path=?3",
                            rusqlite::params![month, host, path],
                            |r| r.get(0),
                        )?;
                        if count >= 5 {
                            return Ok(());
                        }
                        let preview: Vec<u8> = req_body.iter().copied().take(1024 * 1024).collect();
                        let body_ref = self.write_blob(&preview);
                        let body_size = req_body.len() as i64;
                        self.conn.execute(
                            "INSERT INTO unknown_samples (month, host, path, ts_ms, method, content_type, body_ref, body_size)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                            rusqlite::params![month, host, path, ts_ms as i64, method, content_type, body_ref, body_size],
                        )?;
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

    /// full 档：完整成对样本 → samples/*.json（33 号；schema_version=1，
    /// 0600/0700，可选脱敏；护栏：20 对/host/会话、2MB/样本）
    #[allow(clippy::too_many_arguments)]
    fn write_full_sample(
        &mut self,
        flow: u64,
        pid: &Option<u32>,
        process_name: &Option<String>,
        ts_ms: u64,
        host: &str,
        url: &str,
        method: &str,
        content_type: &Option<String>,
        req_headers: &[(String, String)],
        req_body: &[u8],
        req_decoded: Option<&Vec<u8>>,
        resp_status: Option<u16>,
        resp_headers: &[(String, String)],
        resp_body: &[u8],
        resp_decoded: Option<&Vec<u8>>,
    ) -> Result<()> {
        if let Some(rh) = &self.samples_cfg.record_host {
            if !host.contains(rh.as_str()) {
                return Ok(());
            }
        }
        let n = self.full_count.entry(host.to_string()).or_insert(0usize);
        if *n >= FULL_PER_HOST {
            return Ok(());
        }
        *n += 1;

        std::fs::create_dir_all(&self.samples_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &self.samples_dir,
                std::fs::Permissions::from_mode(0o700),
            );
            // root 扩展场景：目录归还用户属主（否则 0700+root = 用户无法访问）
            if let Some(base) = self.samples_dir.parent() {
                chown_to_owner(&self.samples_dir, base);
            }
        }
        let (rq_h, rs_h) = if self.samples_cfg.redact {
            (redact_headers(req_headers), redact_headers(resp_headers))
        } else {
            (req_headers.to_vec(), resp_headers.to_vec())
        };
        let cap = |b: &[u8]| -> Vec<u8> { b.iter().copied().take(SAMPLE_MAX).collect() };
        let body_text = |d: Option<&Vec<u8>>| {
            d.map(|x| String::from_utf8_lossy(&cap(x)).into_owned())
                .filter(|t| !t.is_empty())
        };
        let sample = serde_json::json!({
            "schema_version": 1,
            "ts_ms": ts_ms,
            "flow": flow,
            "pid": pid,
            "process": process_name,
            "request": {
                "method": method,
                "url": url,
                "headers": rq_h,
                "body_b64": b64(&cap(req_body)),
                "body_text": body_text(req_decoded),
                "content_type": content_type,
            },
            "response": {
                "status": resp_status,
                "headers": rs_h,
                "body_b64": b64(&cap(resp_body)),
                "body_text": body_text(resp_decoded),
            },
            "meta": {
                "unknown_policy": "full",
                "record_host": self.samples_cfg.record_host,
                "redact": self.samples_cfg.redact,
            },
        });
        let path_hash: String = {
            let mut h: u64 = 0;
            for b in url.bytes() {
                h = h.wrapping_mul(31).wrapping_add(b as u64);
            }
            format!("{h:08x}")
        };
        let name = format!(
            "{}-{}-{}-{}.json",
            ts_ms,
            flow,
            sanitize(host),
            &path_hash[..8.min(path_hash.len())]
        );
        let fpath = self.samples_dir.join(name);
        std::fs::write(&fpath, serde_json::to_vec(&sample)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &fpath,
                std::fs::Permissions::from_mode(0o600),
            );
            if let Some(base) = self.samples_dir.parent() {
                chown_to_owner(&fpath, base);
            }
        }
        Ok(())
    }

    /// 写 blob 文件（content-addressed：SHA-256 前缀）。
    fn write_blob(&self, data: &[u8]) -> String {
        let hash = Sha256::digest(data);
        let name = format!("{:x}", hash);
        let path = self.blobs.join(&name);
        if !path.exists() {
            let _ = std::fs::write(&path, data);
        }
        name
    }
}

/// 查询接口（CLI list/show 用；只读连接）。
pub struct Query {
    conn: Connection,
    db_path: std::path::PathBuf,
}

impl Query {
    pub fn open(db_path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        // 只读连接也走 WAL 读侧（多进程并发读写的关键）
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        Ok(Query {
            conn,
            db_path: db_path.to_path_buf(),
        })
    }

    /// 最近 N 条调用。
    pub fn list_calls(&self, limit: i64) -> Result<Vec<CallRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, flow_id, ts_ms, pid, process_name, provider, model,
                    input_tokens, output_tokens, cache_read, cache_write,
                    stop_reason, parser_errors, completeness, duration_ms
             FROM calls ORDER BY ts_ms DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], |r| {
            Ok(CallRow {
                id: r.get(0)?,
                flow_id: r.get(1)?,
                ts_ms: r.get(2)?,
                pid: r.get(3)?,
                process_name: r.get(4)?,
                provider: r.get(5)?,
                model: r.get(6)?,
                input_tokens: r.get(7)?,
                output_tokens: r.get(8)?,
                cache_read: r.get(9)?,
                cache_write: r.get(10)?,
                stop_reason: r.get(11)?,
                parser_errors: r.get(12)?,
                completeness: r.get(13)?,
                duration_ms: r.get(14)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// 分页：取 id 小于 before_id 的最近 limit 条（SSE/无限滚动用）。
    pub fn list_calls_before(&self, before_id: i64, limit: i64) -> Result<Vec<CallRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, flow_id, ts_ms, pid, process_name, provider, model,
                    input_tokens, output_tokens, cache_read, cache_write,
                    stop_reason, parser_errors, completeness, duration_ms
             FROM calls WHERE id < ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map([before_id, limit], |r| {
            Ok(CallRow {
                id: r.get(0)?,
                flow_id: r.get(1)?,
                ts_ms: r.get(2)?,
                pid: r.get(3)?,
                process_name: r.get(4)?,
                provider: r.get(5)?,
                model: r.get(6)?,
                input_tokens: r.get(7)?,
                output_tokens: r.get(8)?,
                cache_read: r.get(9)?,
                cache_write: r.get(10)?,
                stop_reason: r.get(11)?,
                parser_errors: r.get(12)?,
                completeness: r.get(13)?,
                duration_ms: r.get(14)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// blob 解引用（只读；ref 来自 CallDetail 的 *_blob_ref）。
    pub fn read_blob(&self, blob_ref: &str) -> Option<String> {
        let path = self
            .conn
            .query_row(
                "SELECT 1 FROM calls WHERE request_blob_ref = ?1 OR response_blob_ref = ?1 LIMIT 1",
                [blob_ref],
                |_| Ok(()),
            )
            .ok()?; // 引用必须真实存在（防路径穿越）
        let _ = path;
        let base = std::path::Path::new(&self.db_path).parent()?.join("blobs");
        std::fs::read_to_string(base.join(blob_ref)).ok()
    }

    /// 聚合：按 provider 汇总（次数 / tokens / 时长）。
    pub fn summary_by_provider(&self) -> Result<Vec<ProviderSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT provider, COUNT(*), SUM(input_tokens), SUM(output_tokens),
                    SUM(cache_read), AVG(duration_ms)
             FROM calls GROUP BY provider ORDER BY COUNT(*) DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ProviderSummary {
                provider: r.get(0)?,
                calls: r.get(1)?,
                input_tokens: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                output_tokens: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                cache_read: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                avg_duration_ms: r.get::<_, Option<f64>>(5)?.unwrap_or(0.0) as i64,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// 时间桶聚合（25 号 dashboard）：bucket = hour|day|week|month。
    /// 现算 GROUP BY（idx_calls_ts 走索引；十万级再考虑物化表——用户 2026-12-05 裁定）。
    pub fn stats(&self, bucket: &str, range_ms: i64) -> Result<Vec<StatsRow>> {
        let fmt = match bucket {
            "hour" => "%Y-%m-%d %H:00",
            "day" => "%Y-%m-%d",
            "week" => "%Y-%W",
            "month" => "%Y-%m",
            _ => anyhow::bail!("bucket 必须是 hour/day/week/month"),
        };
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64 - range_ms)
            .unwrap_or(0);
        let mut stmt = self.conn.prepare(
            "SELECT strftime(?1, ts_ms/1000, 'unixepoch', 'localtime') AS bucket,
                    provider, COUNT(*), SUM(input_tokens), SUM(output_tokens)
             FROM calls WHERE provider != 'Unknown' AND ts_ms > ?2
             GROUP BY bucket, provider ORDER BY bucket",
        )?;
        let rows = stmt.query_map(rusqlite::params![fmt, since], |r| {
            Ok(StatsRow {
                bucket: r.get(0)?,
                provider: r.get(1)?,
                calls: r.get(2)?,
                input_tokens: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                output_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// 当前最大 call id（SSE 轮询游标起点）。
    pub fn max_call_id(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM calls", [], |r| r.get(0))?)
    }

    /// 单条调用详情（含 blob 引用）。
    pub fn get_call(&self, id: i64) -> Result<Option<CallDetail>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, flow_id, ts_ms, pid, process_name, destination, provider, model,
                    input_tokens, output_tokens, cache_read, cache_write, cache_read_in_input,
                    stop_reason, parser_errors, content_preview, completeness, duration_ms,
                    request_blob_ref, response_blob_ref
             FROM calls WHERE id=?1",
        )?;
        let mut rows = stmt.query_map([id], |r| {
            Ok(CallDetail {
                id: r.get(0)?,
                flow_id: r.get(1)?,
                ts_ms: r.get(2)?,
                pid: r.get(3)?,
                process_name: r.get(4)?,
                destination: r.get(5)?,
                provider: r.get(6)?,
                model: r.get(7)?,
                input_tokens: r.get(8)?,
                output_tokens: r.get(9)?,
                cache_read: r.get(10)?,
                cache_write: r.get(11)?,
                cache_read_in_input: r.get::<_, i64>(12)? != 0,
                stop_reason: r.get(13)?,
                parser_errors: r.get(14)?,
                content_preview: r.get(15)?,
                completeness: r.get(16)?,
                duration_ms: r.get(17)?,
                request_blob_ref: r.get(18)?,
                response_blob_ref: r.get(19)?,
            })
        })?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }
}

/// 时间桶 × provider 聚合行（dashboard）。
#[derive(Debug, serde::Serialize)]
pub struct StatsRow {
    pub bucket: String,
    pub provider: String,
    pub calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

/// 按 provider 的聚合行（25 号阶段 0 读面）。
#[derive(Debug, serde::Serialize)]
pub struct ProviderSummary {
    pub provider: String,
    pub calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read: i64,
    pub avg_duration_ms: i64,
}

#[derive(Debug, serde::Serialize)]
pub struct CallRow {
    pub id: i64,
    pub flow_id: i64,
    pub ts_ms: i64,
    pub pid: Option<i64>,
    pub process_name: Option<String>,
    pub provider: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub stop_reason: Option<String>,
    pub parser_errors: i64,
    pub completeness: String,
    pub duration_ms: i64,
}

#[derive(Debug, serde::Serialize)]
pub struct CallDetail {
    pub id: i64,
    pub flow_id: i64,
    pub ts_ms: i64,
    pub pid: Option<i64>,
    pub process_name: Option<String>,
    pub destination: Option<String>,
    pub provider: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cache_read_in_input: bool,
    pub stop_reason: Option<String>,
    pub parser_errors: i64,
    pub content_preview: Option<String>,
    pub completeness: String,
    pub duration_ms: i64,
    pub request_blob_ref: Option<String>,
    pub response_blob_ref: Option<String>,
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
        let count: i64 = q
            .conn
            .query_row(
                "SELECT COUNT(*) FROM unknown_samples WHERE host='example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 5, "配额 5，超出的被跳过");
    }
}

#[cfg(test)]
mod full_sample_tests {
    use super::*;

    fn sample_ev(flow: u64, host: &str, ct: &str) -> StoreEvent {
        StoreEvent::UnknownSample {
            flow,
            pid: Some(42),
            process_name: Some("Microsoft Edge".into()),
            ts_ms: 1_000 + flow,
            host: host.into(),
            path: "/api/chat".into(),
            url: format!("https://{host}/api/chat"),
            method: "POST".into(),
            content_type: Some(ct.into()),
            req_headers: vec![
                ("host".into(), host.into()),
                ("cookie".into(), "SID=secret".into()),
            ],
            req_body: b"f.req=%5B%5B".to_vec(),
            req_decoded: Some(b"f.req=[[".to_vec()),
            resp_status: Some(200),
            resp_headers: vec![("content-type".into(), ct.into())],
            resp_body: b")]}'\n[[[\"wrb.fr\"".to_vec(),
            resp_decoded: None,
        }
    }

    #[test]
    fn full_mode_writes_schema_versioned_file_with_perms() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with(
            dir.path(),
            StoreConfig { unknown_policy: Some(UnknownPolicy::Full), ..Default::default() },
        )
        .unwrap();
        store.send(sample_ev(1, "gemini.google.com", "application/json"));
        store.close();

        let sdir = dir.path().join("samples");
        let files: Vec<_> = std::fs::read_dir(&sdir).unwrap().filter_map(|e| e.ok()).collect();
        assert_eq!(files.len(), 1, "full 模式应产出一个样本文件");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(files[0].path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "样本文件必须 0600");
            let dmode = std::fs::metadata(&sdir).unwrap().permissions().mode();
            assert_eq!(dmode & 0o777, 0o700, "samples 目录必须 0700");
        }
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(files[0].path()).unwrap()).unwrap();
        assert_eq!(v["schema_version"], 1, "schema_version=1");
        assert_eq!(v["request"]["method"], "POST");
        assert_eq!(v["response"]["status"], 200);
        assert!(v["request"]["body_b64"].is_string());
        assert_eq!(v["request"]["body_text"], "f.req=[[");
        assert_eq!(v["request"]["headers"][1][1], "SID=secret", "未开 redact 原样保留");
    }

    #[test]
    fn full_mode_redacts_sensitive_headers() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with(
            dir.path(),
            StoreConfig {
                unknown_policy: Some(UnknownPolicy::Full),
                redact: true,
                ..Default::default()
            },
        )
        .unwrap();
        store.send(sample_ev(1, "a.com", "application/json"));
        store.close();
        let f = std::fs::read_dir(dir.path().join("samples")).unwrap().next().unwrap().unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(f.path()).unwrap()).unwrap();
        assert_eq!(v["request"]["headers"][1][1], "[REDACTED]", "cookie 必须被脱敏");
    }

    #[test]
    fn static_resources_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with(
            dir.path(),
            StoreConfig { unknown_policy: Some(UnknownPolicy::Full), ..Default::default() },
        )
        .unwrap();
        for (i, ct) in ["image/png", "font/woff2", "text/css", "application/javascript"].iter().enumerate() {
            store.send(sample_ev(i as u64 + 1, "cdn.example.com", ct));
        }
        store.close();
        let sdir = dir.path().join("samples");
        let n = std::fs::read_dir(&sdir).map(|d| d.count()).unwrap_or(0);
        assert_eq!(n, 0, "静态资源一律不录");
    }

    #[test]
    fn full_mode_quota_per_host() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with(
            dir.path(),
            StoreConfig { unknown_policy: Some(UnknownPolicy::Full), ..Default::default() },
        )
        .unwrap();
        for i in 0..30 {
            store.send(sample_ev(i, "same.example.com", "application/json"));
        }
        store.send(sample_ev(99, "other.example.com", "application/json"));
        store.close();
        let n = std::fs::read_dir(dir.path().join("samples")).unwrap().count();
        assert_eq!(n, FULL_PER_HOST + 1, "每 host 20 对护栏 + 其他 host 1");
    }
}
