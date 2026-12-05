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
        Self::summary_range(self, None, None)
    }

    /// 范围版 summary（44 号追加：调用记录页卡片加时间窗）。
    pub fn summary_range(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
    ) -> Result<Vec<ProviderSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT provider, COUNT(*), SUM(input_tokens), SUM(output_tokens),
                    SUM(cache_read), AVG(duration_ms)
             FROM calls WHERE (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2)
             GROUP BY provider ORDER BY COUNT(*) DESC",
        )?;
        let rows = stmt.query_map(rusqlite::params![from_ms, to_ms], |r| {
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
                    provider, COUNT(*), SUM(input_tokens), SUM(output_tokens), SUM(cache_read)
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
                cache_read: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }


    /// 44 号：范围统计 [from_ms, to_ms)（半开：起点计入、终点不计入）。
    /// 统一北京时间 UTC+8 分桶（不依赖机器时区）；周一起始；缺桶补零；
    /// totals 与 rows 同一筛选。现算 GROUP BY（时间索引，25 号裁定）。
    pub fn stats_range(&self, bucket: &str, from_ms: i64, to_ms: i64) -> Result<RangeStats> {
        if from_ms >= to_ms {
            anyhow::bail!("from_ms 必须小于 to_ms（[from, to) 半开区间）");
        }
        // SQL label 配方（与 bucket_keys 同格式）。周 = 'weekday 0,-6 days'
        // （推进到下周日再退 6 天 = 本周一；与 Rust (d+3)/7 对齐等价——epoch 为周四）
        let (fmt, kind) = match bucket {
            "hour" => ("%Y-%m-%d %H:00", 0u8),
            "day" => ("%Y-%m-%d", 1u8),
            "week" => ("%Y-%m-%d", 2u8),
            "month" => ("%Y-%m", 3u8),
            _ => anyhow::bail!("bucket 必须是 hour/day/week/month"),
        };
        let sql_expr = if kind == 2 {
            "strftime('%Y-%m-%d', ts_ms/1000, 'unixepoch', '+8 hours', 'weekday 0', '-6 days')".to_string()
        } else {
            format!("strftime('{fmt}', ts_ms/1000, 'unixepoch', '+8 hours')")
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {sql_expr} AS b, provider, COUNT(*),
                    SUM(input_tokens), SUM(output_tokens), SUM(cache_read)
             FROM calls WHERE provider != 'Unknown' AND ts_ms >= ?1 AND ts_ms < ?2
             GROUP BY b, provider ORDER BY b"
        ))?;
        let rows = stmt.query_map(rusqlite::params![from_ms, to_ms], |r| {
            Ok(StatsRow {
                bucket: r.get(0)?,
                provider: r.get(1)?,
                calls: r.get(2)?,
                input_tokens: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                output_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                cache_read: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
            })
        })?;
        let mut rows: Vec<StatsRow> = rows.collect::<std::result::Result<Vec<_>, _>>()?;

        // 缺桶补零（provider="__none" 零行，前端按 bucket 分组后空桶显示 0）
        let keys = bucket_keys(kind, from_ms, to_ms);
        let present: std::collections::HashSet<String> =
            rows.iter().map(|r| r.bucket.clone()).collect();
        for k in keys {
            if !present.contains(&k) {
                rows.push(StatsRow {
                    bucket: k,
                    provider: "__none".into(),
                    calls: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_read: 0,
                });
            }
        }
        rows.sort_by(|a, b| a.bucket.cmp(&b.bucket).then(a.provider.cmp(&b.provider)));

        let totals = Totals {
            calls: rows.iter().map(|r| r.calls).sum(),
            input_tokens: rows.iter().map(|r| r.input_tokens).sum(),
            output_tokens: rows.iter().map(|r| r.output_tokens).sum(),
            cache_read: rows.iter().map(|r| r.cache_read).sum(),
        };
        Ok(RangeStats {
            bucket: bucket.to_string(),
            from_ms,
            to_ms,
            timezone: "UTC+8".into(),
            totals,
            rows,
        })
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
    pub cache_read: i64,
}

/// 44 号：统一范围统计（卡片与图表同源）。
#[derive(Debug, serde::Serialize)]
pub struct Totals {
    pub calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read: i64,
}

#[derive(Debug, serde::Serialize)]
pub struct RangeStats {
    pub bucket: String,
    pub from_ms: i64,
    pub to_ms: i64,
    pub timezone: String,
    pub totals: Totals,
    pub rows: Vec<StatsRow>,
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


// ――― 44 号：桶 key 序列生成（与 SQL 同一公式，北京时间）―――

/// civil from days（Howard Hinnant 算法，无 chrono）：days → (y, m, d)
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 北京时间的 civil (y,m,d,hh)（毫秒 ts）
fn civil_cn(ts_ms: i64) -> (i64, u32, u32, u32) {
    let local = ts_ms + 8 * 3600 * 1000;
    let days = local.div_euclid(86_400_000);
    let hh = local.rem_euclid(86_400_000) / 3_600_000;
    let (y, m, d) = civil_from_days(days);
    (y, m, d, hh as u32)
}

fn fmt_key(y: i64, m: u32, d: u32) -> String {
    format!("{y:04}-{m:02}-{d:02}")
}

/// civil → days（civil_from_days 逆运算）
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 生成 [from, to) 的全部桶 key（与 SQL GROUP BY 同格式）。
/// kind: 0=hour 1=day 2=week 3=month。
fn bucket_keys(kind: u8, from_ms: i64, to_ms: i64) -> Vec<String> {
    const OFF: i64 = 8 * 3600 * 1000;
    let mut keys = Vec::new();
    match kind {
        0 => {
            let mut i = (from_ms + OFF) / 3_600_000;
            let end = (to_ms + OFF + 3_600_000 - 1) / 3_600_000;
            while i < end {
                let (y, m, d, hh) = civil_cn(i * 3_600_000 - OFF);
                keys.push(format!("{} {:02}:00", fmt_key(y, m, d), hh));
                i += 1;
            }
        }
        1 => {
            let mut i = (from_ms + OFF) / 86_400_000;
            let end = (to_ms + OFF + 86_400_000 - 1) / 86_400_000;
            while i < end {
                let (y, m, d, _) = civil_cn(i * 86_400_000 - OFF);
                keys.push(fmt_key(y, m, d));
                i += 1;
            }
        }
        2 => {
            let mut w = ((from_ms + OFF) / 86_400_000 + 3) / 7;
            let end = ((to_ms + OFF) / 86_400_000 + 3) / 7;
            while w <= end {
                let (y, m, d) = civil_from_days(w * 7 - 3);
                keys.push(fmt_key(y, m, d));
                w += 1;
            }
        }
        3 => {
            let (mut y, mut m, _, _) = civil_cn(from_ms);
            loop {
                keys.push(format!("{y:04}-{m:02}"));
                m += 1;
                if m == 13 {
                    m = 1;
                    y += 1;
                }
                if days_from_civil(y, m, 1) * 86_400_000 - OFF >= to_ms {
                    break;
                }
            }
        }
        _ => {}
    }
    keys
}

#[cfg(test)]
mod stats_range_tests {
    use super::*;

    fn tmpdb() -> (tempfile::TempDir, Query) {
        use rusqlite::OpenFlags;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.sqlite");
        crate::schema::init_db(&db).unwrap();
        let conn = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        (dir, Query { conn, db_path: db })
    }

    fn ins(q: &Query, ts: i64, provider: &str, in_tok: i64, out_tok: i64, cache: i64) {
        q.conn
            .execute(
                "INSERT INTO calls (flow_id, source, ts_ms, provider, model, input_tokens,
                    output_tokens, cache_read, completeness) VALUES (1,'t',?1,?2,'m',?3,?4,?5,'Complete')",
                rusqlite::params![ts, provider, in_tok, out_tok, cache],
            )
            .unwrap();
    }

    /// 北京时间 2026-12-06 00:00 = UTC 2026-12-05 16:00 = 1796486400000
    const DAY_START: i64 = 1796486400000;

    /// 半开区间：起点计入、终点不计入；hour 桶归属北京时间。
    #[test]
    fn hour_half_open_and_bucketing() {
        let (_d, q) = tmpdb();
        ins(&q, DAY_START, "A", 10, 1, 5);
        ins(&q, DAY_START + 3_600_000 - 1, "A", 7, 2, 0);
        ins(&q, DAY_START + 3_600_000, "A", 3, 3, 0);
        ins(&q, DAY_START + 86_400_000, "A", 99, 99, 99); // 终点 ✗
        let r = q.stats_range("hour", DAY_START, DAY_START + 86_400_000).unwrap();
        assert_eq!(r.totals.calls, 3);
        assert_eq!(r.totals.input_tokens, 20);
        assert_eq!(r.totals.cache_read, 5);
        let b00: i64 = r.rows.iter().filter(|x| x.bucket.ends_with("00:00") && x.provider == "A").map(|x| x.calls).sum();
        assert_eq!(b00, 2, "00 点桶 2 条");
        let b01: i64 = r.rows.iter().filter(|x| x.bucket.ends_with("01:00") && x.provider == "A").map(|x| x.calls).sum();
        assert_eq!(b01, 1, "01 点桶 1 条");
        let buckets: std::collections::HashSet<&str> = r.rows.iter().map(|x| x.bucket.as_str()).collect();
        assert_eq!(buckets.len(), 24, "24 小时桶（含补零）");
        assert!(buckets.contains("2026-12-06 23:00"), "北京时间最后一桶");
    }

    /// 同范围换粒度合计一致 + cache_read 不漏。
    #[test]
    fn day_totals_match_week_and_month() {
        let (_d, q) = tmpdb();
        ins(&q, DAY_START, "A", 10, 1, 0);
        ins(&q, DAY_START + 86_400_000 * 3, "B", 20, 2, 4);
        let from = DAY_START;
        let to = DAY_START + 86_400_000 * 30;
        for bucket in ["day", "week", "month"] {
            let r = q.stats_range(bucket, from, to).unwrap();
            assert_eq!(r.totals.calls, 2, "{bucket}");
            assert_eq!(r.totals.input_tokens, 30, "{bucket}");
            assert_eq!(r.totals.cache_read, 4, "{bucket}");
        }
    }

    /// 周一起始：2026-12-07 是周一，其桶 label 为 2026-12-07。
    #[test]
    fn week_bucket_starts_monday() {
        let (_d, q) = tmpdb();
        let monday = DAY_START + 86_400_000;
        ins(&q, monday + 1000, "A", 1, 1, 0);
        let r = q.stats_range("week", DAY_START, DAY_START + 86_400_000 * 14).unwrap();
        let real = r.rows.iter().find(|x| x.provider == "A").unwrap();
        assert!(real.bucket.starts_with("2026-12-07"), "周桶 label={}", real.bucket);
    }

    /// 非法区间/bucket 报错（不静默回退）。
    #[test]
    fn reversed_range_rejected() {
        let (_d, q) = tmpdb();
        assert!(q.stats_range("day", 200, 100).is_err());
        assert!(q.stats_range("century", 0, 100).is_err());
    }
}
