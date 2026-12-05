//! 查询接口（CLI list/show 用；只读连接）。原 store.rs 拆分（37 号重构）。

use std::path::Path;

use anyhow::Result;
use rusqlite::Connection;

use crate::schema;

pub struct Query {
    pub(crate) conn: Connection,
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
            "SELECT id, flow_id, source, ts_ms, pid, process_name, provider, model,
                    input_tokens, output_tokens, cache_read, cache_write,
                    stop_reason, parser_errors, completeness, duration_ms
             FROM calls ORDER BY ts_ms DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], |r| {
            Ok(CallRow {
                id: r.get(0)?,
                flow_id: r.get(1)?,
                source: r.get(2)?,
                ts_ms: r.get(3)?,
                pid: r.get(4)?,
                process_name: r.get(5)?,
                provider: r.get(6)?,
                model: r.get(7)?,
                input_tokens: r.get(8)?,
                output_tokens: r.get(9)?,
                cache_read: r.get(10)?,
                cache_write: r.get(11)?,
                stop_reason: r.get(12)?,
                parser_errors: r.get(13)?,
                completeness: r.get(14)?,
                duration_ms: r.get(15)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// 分页：取 id 小于 before_id 的最近 limit 条（SSE/无限滚动用）。
    pub fn list_calls_before(&self, before_id: i64, limit: i64) -> Result<Vec<CallRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, flow_id, source, ts_ms, pid, process_name, provider, model,
                    input_tokens, output_tokens, cache_read, cache_write,
                    stop_reason, parser_errors, completeness, duration_ms
             FROM calls WHERE id < ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map([before_id, limit], |r| {
            Ok(CallRow {
                id: r.get(0)?,
                flow_id: r.get(1)?,
                source: r.get(2)?,
                ts_ms: r.get(3)?,
                pid: r.get(4)?,
                process_name: r.get(5)?,
                provider: r.get(6)?,
                model: r.get(7)?,
                input_tokens: r.get(8)?,
                output_tokens: r.get(9)?,
                cache_read: r.get(10)?,
                cache_write: r.get(11)?,
                stop_reason: r.get(12)?,
                parser_errors: r.get(13)?,
                completeness: r.get(14)?,
                duration_ms: r.get(15)?,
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
    pub source: Option<String>,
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

