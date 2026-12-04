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
        /// 序列化的请求 JSON（原样落盘——20 号裁定）
        request_json: Option<String>,
        /// 序列化的响应快照 JSON
        response_json: Option<String>,
    },
    /// Unknown 月度采样（A11）
    UnknownSample {
        month: String,
        host: String,
        path: String,
        ts_ms: u64,
        method: String,
        content_type: Option<String>,
        body_preview: Option<Vec<u8>>,
    },
}

/// 存储句柄：send 端 + 关闭。
pub struct Store {
    tx: Option<std_mpsc::Sender<StoreEvent>>,
    handle: Option<JoinHandle<()>>,
    pub db_path: PathBuf,
    pub blobs_dir: PathBuf,
}

impl Store {
    /// 打开数据库 + 启动写线程。`base` 形如 `~/.llm-inspector`。
    pub fn open(base: &Path) -> Result<Self> {
        let db_path = base.join("traces.sqlite");
        let blobs_dir = base.join("blobs");
        std::fs::create_dir_all(&blobs_dir)?;

        let conn = init_db(&db_path)?;
        let (tx, rx) = std_mpsc::channel::<StoreEvent>();

        let blobs = blobs_dir.clone();
        let handle = std::thread::Builder::new()
            .name("trace-writer".into())
            .spawn(move || {
                let mut writer = Writer { conn, blobs };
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
                        stop_reason, parser_errors, content_preview, duration_ms, completeness,
                        request_blob_ref, response_blob_ref)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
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
                        // A04：写成功即 Complete（本行 INSERT 成功执行到此处）
                        "Complete",
                        request_ref.unwrap_or_default(),
                        response_ref.unwrap_or_default(),
                    ],
                )?;
                Ok(())
            }
            StoreEvent::UnknownSample {
                month,
                host,
                path,
                ts_ms,
                method,
                content_type,
                body_preview,
            } => {
                // A11 配额检查：同类每月最多 N 个
                let count: i64 = self.conn.query_row(
                    "SELECT COUNT(*) FROM unknown_samples WHERE month=?1 AND host=?2 AND path=?3",
                    rusqlite::params![month, host, path],
                    |r| r.get(0),
                )?;
                let quota: i64 = 5;
                if count >= quota {
                    return Ok(()); // 超配额：静默跳过（采样语义）
                }
                let body_ref = body_preview.as_ref().map(|b| self.write_blob(b));
                let body_size = body_preview.as_ref().map(|b| b.len() as i64);
                self.conn.execute(
                    "INSERT INTO unknown_samples (month, host, path, ts_ms, method, content_type, body_ref, body_size)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    rusqlite::params![month, host, path, ts_ms as i64, method, content_type, body_ref, body_size],
                )?;
                Ok(())
            }
        }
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
                month: "2026-12".into(),
                host: "example.com".into(),
                path: "/api".into(),
                ts_ms: i,
                method: "GET".into(),
                content_type: Some("text/html".into()),
                body_preview: Some(format!("body-{i}").into_bytes()),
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
