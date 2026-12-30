//! 查询接口（CLI list/show 用；只读连接）。原 store.rs 拆分（37 号重构）。

use std::path::Path;

use anyhow::Result;
use rusqlite::Connection;


pub struct Query {
    pub(crate) conn: Connection,
    db_path: std::path::PathBuf,
}

impl Query {
    /// 条目 blob 的目录（和库文件并排）
    pub(crate) fn blobs_dir(&self) -> std::path::PathBuf {
        self.db_path
            .parent()
            .map(|d| d.join("blobs"))
            .unwrap_or_default()
    }

    pub fn open(db_path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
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
        self.list_calls_impl(None, limit, &CallFilter::default())
    }

    /// 47 号：带过滤的调用列表（模型筛选下钻走服务端，不做客户端假筛选）。
    pub fn list_calls_filtered(&self, limit: i64, filter: &CallFilter) -> Result<Vec<CallRow>> {
        self.list_calls_impl(None, limit, filter)
    }

    /// 分页：取 id 小于 before_id 的最近 limit 条（SSE/无限滚动用）。
    pub fn list_calls_before(&self, before_id: i64, limit: i64) -> Result<Vec<CallRow>> {
        self.list_calls_impl(Some(before_id), limit, &CallFilter::default())
    }

    /// 47 号：带过滤的分页版本。
    pub fn list_calls_before_filtered(
        &self,
        before_id: i64,
        limit: i64,
        filter: &CallFilter,
    ) -> Result<Vec<CallRow>> {
        self.list_calls_impl(Some(before_id), limit, filter)
    }

    /// 47 号：过滤条件下的总数（分页 total 用；与列表同一 WHERE）。
    pub fn count_calls(&self, filter: &CallFilter) -> Result<i64> {
        let (conds, params) = filter_parts(filter);
        Ok(self.conn.query_row(
            &format!("SELECT COUNT(*) FROM calls WHERE {}", conds.join(" AND ")),
            rusqlite::params_from_iter(params.iter()),
            |r| r.get(0),
        )?)
    }

    fn list_calls_impl(
        &self,
        before: Option<i64>,
        limit: i64,
        filter: &CallFilter,
    ) -> Result<Vec<CallRow>> {
        let (mut conds, params) = filter_parts(filter);
        if before.is_some() {
            conds.push("id < ?".into());
        }
        let sql = format!(
            "SELECT id, flow_id, source, ts_ms, pid, process_name, provider, model,
                    input_tokens, output_tokens, cache_read, cache_write,
                    stop_reason, parser_errors, completeness, duration_ms,
                    ttft_ms, first_output_ms, abort_source, conn_reused,
                    connect_ms, wire_req_bytes, wire_resp_bytes
             FROM calls WHERE {} ORDER BY id DESC LIMIT ?",
            conds.join(" AND ")
        );
        let mut bind: Vec<Box<dyn rusqlite::ToSql>> = params;
        if let Some(b) = before {
            bind.push(Box::new(b));
        }
        bind.push(Box::new(limit));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), map_call_row)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// blob 解引用（只读；ref 来自 CallDetail 的 *_blob_ref）。
    pub fn read_blob(&self, blob_ref: &str) -> Option<String> {
        self
            .conn
            .query_row(
                "SELECT 1 FROM calls WHERE response_blob_ref = ?1 OR response_blob_ref = ?1 LIMIT 1",
                [blob_ref],
                |_| Ok(()),
            )
            .ok()?; // 引用必须真实存在（防路径穿越）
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
                    SUM(cache_read), AVG(duration_ms),
                    SUM(CASE WHEN cache_read_in_input THEN input_tokens
                             ELSE input_tokens + cache_read + cache_write END)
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
                hit_denom: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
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
        self.stats_range_dim(bucket, from_ms, to_ms, "provider")
    }

    /// 47 号：序列维度 dim = provider | model（模型缺失归「未记录模型」不丢量）。
    /// totals 与 dim 无关（同一 WHERE 的合计）。
    pub fn stats_range_dim(
        &self,
        bucket: &str,
        from_ms: i64,
        to_ms: i64,
        dim: &str,
    ) -> Result<RangeStats> {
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
            "strftime('%Y-%m-%d', ts_ms/1000, 'unixepoch', '+8 hours', 'weekday 0', '-6 days')"
                .to_string()
        } else {
            format!("strftime('{fmt}', ts_ms/1000, 'unixepoch', '+8 hours')")
        };
        let dim_expr = match dim {
            "model" => "COALESCE(NULLIF(model, ''), '未记录模型')",
            "provider" => "provider",
            _ => anyhow::bail!("dim 必须是 provider/model"),
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {sql_expr} AS b, {dim_expr} AS series, COUNT(*),
                    SUM(input_tokens), SUM(output_tokens), SUM(cache_read)
             FROM calls WHERE provider != 'Unknown' AND ts_ms >= ?1 AND ts_ms < ?2
             GROUP BY b, series ORDER BY b"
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

    /// 47 号 B：模型汇总表（同一范围口径；跨协议同模型合一行不重复计数）。
    pub fn summary_by_model(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
    ) -> Result<Vec<ModelSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(NULLIF(model, ''), '未记录模型'), GROUP_CONCAT(DISTINCT provider),
                    COUNT(*), SUM(input_tokens), SUM(output_tokens),
                    SUM(cache_read), AVG(duration_ms),
                    SUM(CASE WHEN cache_read_in_input THEN input_tokens
                             ELSE input_tokens + cache_read + cache_write END)
             FROM calls WHERE provider != 'Unknown'
               AND (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2)
             GROUP BY 1 ORDER BY COUNT(*) DESC",
        )?;
        let rows = stmt.query_map(rusqlite::params![from_ms, to_ms], |r| {
            Ok(ModelSummary {
                model: r.get(0)?,
                providers: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                calls: r.get(2)?,
                input_tokens: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                output_tokens: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                cache_read: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                avg_duration_ms: r.get::<_, Option<f64>>(6)?.unwrap_or(0.0) as i64,
                hit_denom: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// 47 号 §四：观测缓存命中率口径的分母（每行先算分母再求和，
    /// 不是逐条百分比平均）。cache_read_in_input=true → 分母=input；
    /// 否则 input + cache_read + cache_write。返回 (分子 cache_read, 分母)。
    pub fn cache_hit_range(&self, from_ms: Option<i64>, to_ms: Option<i64>) -> Result<(i64, i64)> {
        let mut stmt = self.conn.prepare(
            "SELECT SUM(cache_read),
                    SUM(CASE WHEN cache_read_in_input THEN input_tokens
                             ELSE input_tokens + cache_read + cache_write END)
             FROM calls WHERE provider != 'Unknown'
               AND (?1 IS NULL OR ts_ms >= ?1) AND (?2 IS NULL OR ts_ms < ?2)",
        )?;
        let (num, denom) = stmt
            .query_row(rusqlite::params![from_ms, to_ms], |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                ))
            })
            .unwrap_or((0, 0));
        Ok((num, denom))
    }

    /// 54 号：按 id 批取（SSE 补全推送——Pending 行变 Complete 后再推一次）。
    /// SSE 轮询游标：当前最大 call id。
    pub fn max_call_id(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM calls", [], |r| r.get(0))?)
    }

    /// 67 号：取名单中**已结案**的行（≠Pending）——SSE 补全推送用。
    /// 修复：原 get_calls_by_ids 无 completeness 过滤，watching 名单第一轮
    /// 轮询就被清空（未结案也返回也移除），Pending→Complete 跃迁永远推不出去。
    pub fn get_settled_by_ids(&self, ids: &[i64]) -> Result<Vec<CallRow>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id, flow_id, source, ts_ms, pid, process_name, provider, model,
                    input_tokens, output_tokens, cache_read, cache_write,
                    stop_reason, parser_errors, completeness, duration_ms,
                    ttft_ms, first_output_ms, abort_source, conn_reused,
                    connect_ms, wire_req_bytes, wire_resp_bytes
             FROM calls WHERE id IN ({placeholders}) AND completeness != 'Pending'"
        ))?;
        let rows = stmt.query_map(rusqlite::params_from_iter(ids.iter()), map_call_row)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// 69 号：未识别 LLM 调用（generic_calls 薄行，倒序）
    pub fn list_generic_calls(&self, limit: i64) -> Result<Vec<GenericCallRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, ts_ms, host, path, method, pid, process_name, model,
                    req_blob_ref, resp_blob_ref, req_bytes, resp_bytes
             FROM generic_calls ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit], |r| {
            Ok(GenericCallRow {
                id: r.get(0)?,
                ts_ms: r.get(1)?,
                host: r.get(2)?,
                path: r.get(3)?,
                method: r.get(4)?,
                pid: r.get(5)?,
                process_name: r.get(6)?,
                model: r.get(7)?,
                req_blob_ref: r.get(8)?,
                resp_blob_ref: r.get(9)?,
                req_bytes: r.get(10)?,
                resp_bytes: r.get(11)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// 当前最大 call id（SSE 轮询游标起点）。
    pub fn max_chain_id(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM calls", [], |r| r.get(0))?)
    }

    /// 单条调用详情（含 blob 引用）。
    pub fn get_call(&self, id: i64) -> Result<Option<CallDetail>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, flow_id, ts_ms, pid, process_name, destination, provider, model,
                    input_tokens, output_tokens, cache_read, cache_write, cache_read_in_input,
                    stop_reason, parser_errors, completeness, duration_ms, response_blob_ref,
                    delta, chain_id, request_head_json, session_ref, response_ref,
                    ttft_ms, first_output_ms, abort_source, conn_reused,
                    connect_ms, wire_req_bytes, wire_resp_bytes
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
                completeness: r.get(15)?,
                duration_ms: r.get(16)?,
                response_blob_ref: r.get(17)?,
                delta: r.get(18)?,
                chain_id: r.get(19)?,
                request_head_json: r.get(20)?,
                session_ref: r.get(21)?,
                response_ref: r.get(22)?,
                ttft_ms: r.get(23)?,
                first_output_ms: r.get(24)?,
                abort_source: r.get(25)?,
                conn_reused: r.get::<_, Option<i64>>(26)?.map(|v| v != 0),
                connect_ms: r.get(27)?,
                wire_req_bytes: r.get(28)?,
                wire_resp_bytes: r.get(29)?,
            })
        })?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }

    /// 65 号：解析某调用的链上前驱（prev 指针 → 父节点行）。
    /// prev_id 三种形态（68 号后）：K=0 存父 chain_id；K=1 存父 chain_m1 值；
    /// 任意 K 存父某个前缀链值（chain_prefixes 反查）。`via` 报告命中方式。
    /// `item_count` 统一为**截断后展示数**（chain_id=全量；chain_m1=去 1 项；
    /// prefix=截到命中前缀处）——前端按"delta 侧取前 N 项"统一处理。
    /// 返回 None = 链首（或行不存在）。
    pub fn chain_prev(&self, id: i64) -> Result<Option<ChainPrev>> {
        let hit = self.conn.query_row(
            "SELECT p.id, p.model, p.ts_ms, p.delta,
                    p.input_tokens, p.output_tokens, p.cache_read,
                    CASE
                      WHEN p.chain_id = c.prev_id THEN 'chain_id'
                      WHEN p.chain_m1 = c.prev_id THEN 'chain_m1'
                      ELSE 'prefix'
                    END
             FROM calls c
             LEFT JOIN chain_prefixes cp ON cp.chain_value = c.prev_id
             JOIN calls p
               ON p.id != c.id
              AND (p.chain_id = c.prev_id OR p.chain_m1 = c.prev_id OR p.id = cp.row_id)
             WHERE c.id = ?1 AND p.ts_ms <= c.ts_ms
             ORDER BY p.ts_ms DESC LIMIT 1",
            [id],
            |r| {
                let delta: Option<String> = r.get(3)?;
                let via: String = r.get(7)?;
                let items = delta
                    .as_deref()
                    .map(|d| d.split(',').filter(|s| !s.is_empty()).count() as i64)
                    .unwrap_or(0);
                // prefix 的截断数需要 prev_id 值重算链——SQL 里拿不到，先置 -1
                let item_count = match via.as_str() {
                    "chain_id" => items,
                    "chain_m1" => items.saturating_sub(1),
                    _ => -1,
                };
                Ok(ChainPrev {
                    row_id: r.get(0)?,
                    model: r.get(1)?,
                    ts_ms: r.get(2)?,
                    item_count,
                    input_tokens: r.get(4)?,
                    output_tokens: r.get(5)?,
                    cache_read: r.get(6)?,
                    via,
                })
            },
        );
        let mut hit = match hit {
            Ok(p) => Some(p),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e.into()),
        };
        // prefix 命中：拿 prev_id + 父 delta，重算截断位置
        if let Some(p) = hit.as_mut() {
            if p.via == "prefix" && p.item_count == -1 {
                // 118 号：从这一行自己的挂载点起算，不是从零
                let target: String = self.conn.query_row(
                    "SELECT prev_id FROM calls WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )?;
                p.item_count = crate::store::chain::truncated_len(
                    &self.conn,
                    &self.blobs_dir(),
                    p.row_id,
                    &target,
                ) as i64;
            }
        }
        Ok(hit)
    }
}

/// 69 号：未识别 LLM 调用行（前端「未识别 LLM」列表）
#[derive(Debug, serde::Serialize)]
pub struct GenericCallRow {
    pub id: i64,
    pub ts_ms: i64,
    pub host: String,
    pub path: String,
    pub method: String,
    pub pid: Option<i64>,
    pub process_name: Option<String>,
    pub model: String,
    pub req_blob_ref: Option<String>,
    pub resp_blob_ref: Option<String>,
    pub req_bytes: i64,
    pub resp_bytes: i64,
}

/// 65 号：前驱节点指针（前端增量回溯用）
#[derive(Debug, serde::Serialize)]
pub struct ChainPrev {
    pub row_id: i64,
    pub model: String,
    pub ts_ms: i64,
    pub item_count: i64,
    /// 用量（节点头部统计行用；输入口径 = input_tokens + cache_read，与首页卡片一致）
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read: i64,
    /// 命中方式：chain_id（K=0）| chain_m1（K=1）| prefix（任意 K，68 号）
    pub via: String,
}

/// 47 号：调用列表过滤（服务端筛选——统计页「查看调用」下钻用）。
/// model 为精确匹配；"未记录模型" 约定映射到空字符串。
/// q 为模糊搜索（model/process/provider/destination LIKE + pid 精确）——
/// 前端搜索框直连服务端（客户端只能过滤已加载页，搜不到未加载的）。
#[derive(Debug, Default, Clone, serde::Deserialize)]
pub struct CallFilter {
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    /// 145 号 L2：按调用主键区间点查（`id >= from_id` / `id <= to_id`）
    pub from_id: Option<i64>,
    pub to_id: Option<i64>,
    /// 145 号 L2：按 PID 实例或进程名多选下推过滤
    pub pid: Option<i64>,
    #[serde(default)]
    pub processes: Vec<String>,
    pub model: Option<String>,
    pub q: Option<String>,
    /// 多选模型过滤（空 = 不限；"未记录模型" 匹配空串）
    #[serde(default)]
    pub models: Vec<String>,
    /// 多选协议过滤（空 = 不限）
    #[serde(default)]
    pub providers: Vec<String>,
}

pub(crate) fn filter_parts(filter: &CallFilter) -> (Vec<String>, Vec<Box<dyn rusqlite::ToSql>>) {
    let mut conds = Vec::new();
    let mut params: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    if let Some(from_id) = filter.from_id {
        conds.push("c.id >= ?".replace("c.", ""));
        params.push(Box::new(from_id));
    }
    if let Some(to_id) = filter.to_id {
        conds.push("id <= ?".into());
        params.push(Box::new(to_id));
    }
    if let Some(from) = filter.from_ms {
        conds.push("ts_ms >= ?".into());
        params.push(Box::new(from));
    }
    if let Some(to) = filter.to_ms {
        conds.push("ts_ms < ?".into());
        params.push(Box::new(to));
    }
    if let Some(pid) = filter.pid {
        conds.push("pid = ?".into());
        params.push(Box::new(pid));
    }
    if !filter.processes.is_empty() {
        let placeholders = vec!["?"; filter.processes.len()].join(",");
        conds.push(format!("COALESCE(process_name, '') IN ({placeholders})"));
        for p in &filter.processes {
            params.push(Box::new(p.clone()));
        }
    }
    if let Some(model) = filter.model.as_deref() {
        conds.push("model = ?".into());
        params.push(Box::new(
            if model == "未记录模型" {
                ""
            } else {
                model
            }
            .to_string(),
        ));
    }
    if !filter.models.is_empty() {
        let placeholders = vec!["?"; filter.models.len()].join(",");
        conds.push(format!("model IN ({placeholders})"));
        for m in &filter.models {
            params.push(Box::new(if m == "未记录模型" {
                String::new()
            } else {
                m.clone()
            }));
        }
    }
    if !filter.providers.is_empty() {
        let placeholders = vec!["?"; filter.providers.len()].join(",");
        conds.push(format!("provider IN ({placeholders})"));
        for p in &filter.providers {
            params.push(Box::new(p.clone()));
        }
    }
    if let Some(q) = filter.q.as_deref() {
        let q = q.trim();
        if !q.is_empty() {
            // 全字段子串匹配（含 pid——旧前端行为即子串，输 674 搜到 67462）
            conds.push(
                "(model LIKE ? OR process_name LIKE ? OR provider LIKE ? OR destination LIKE ? OR CAST(pid AS TEXT) LIKE ?)"
                    .into(),
            );
            let like = format!("%{q}%");
            for _ in 0..5 {
                params.push(Box::new(like.clone()));
            }
        }
    }
    if conds.is_empty() {
        conds.push("1=1".into());
    }
    (conds, params)
}

/// 时间桶 × provider 聚合行（dashboard）。
#[derive(Debug, serde::Serialize)]
pub struct StatsRow {
    pub bucket: String,
    /// 序列维度：dim=provider 时协议名，dim=model 时模型名（47 号）
    #[serde(rename = "series")]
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

/// 47 号 B：模型汇总行（表 + CSV）。
#[derive(Debug, serde::Serialize)]
pub struct ModelSummary {
    pub model: String,
    /// 逗号分隔的去重协议列表（跨协议同模型合行，不丢不重）
    pub providers: String,
    pub calls: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read: i64,
    pub avg_duration_ms: i64,
    /// 命中率逐行分母（与卡片 cache_hit_range 同公式——表和卡片同口径）
    pub hit_denom: i64,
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
    pub hit_denom: i64,
}

fn map_call_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CallRow> {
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
        ttft_ms: r.get(16)?,
        first_output_ms: r.get(17)?,
        abort_source: r.get(18)?,
        conn_reused: r.get::<_, Option<i64>>(19)?.map(|v| v != 0),
        connect_ms: r.get(20)?,
        wire_req_bytes: r.get(21)?,
        wire_resp_bytes: r.get(22)?,
    })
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_output_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abort_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conn_reused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire_req_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire_resp_bytes: Option<i64>,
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
    pub completeness: String,
    pub duration_ms: i64,
    pub response_blob_ref: Option<String>,
    /// v6：本调用新增的 contentId（逗号拼）——前端展开用
    pub delta: Option<String>,
    /// v6：链行 ID（materialize 起点）
    pub chain_id: Option<String>,
    /// v6：每请求小参数（LisHead：api/transport/model/params/extra）——「请求」页签
    pub request_head_json: Option<String>,
    /// 100 号：这条记录属于哪个对话（c_xxx / conv_xxx / prompt_cache_key）
    pub session_ref: Option<String>,
    /// 100 号：本次响应的标识（resp_xxx / r_xxx）——下一轮带 previous_response_id 时按它找父行
    pub response_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_output_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abort_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conn_reused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire_req_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire_resp_bytes: Option<i64>,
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
        static COUNTER: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        q.conn
            .execute(
                "INSERT INTO calls (ts_ms, runtime_key, chain_id, provider, model, input_tokens,
                    output_tokens, cache_read, completeness)
                 VALUES (?1, ?2, ?3, ?4, 'm', ?5, ?6, ?7, 'Complete')",
                rusqlite::params![
                    ts,
                    format!("rt:t:{}", n),
                    format!("ar:t:{}", n),
                    provider,
                    in_tok,
                    out_tok,
                    cache
                ],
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
        let r = q
            .stats_range("hour", DAY_START, DAY_START + 86_400_000)
            .unwrap();
        assert_eq!(r.totals.calls, 3);
        assert_eq!(r.totals.input_tokens, 20);
        assert_eq!(r.totals.cache_read, 5);
        let b00: i64 = r
            .rows
            .iter()
            .filter(|x| x.bucket.ends_with("00:00") && x.provider == "A")
            .map(|x| x.calls)
            .sum();
        assert_eq!(b00, 2, "00 点桶 2 条");
        let b01: i64 = r
            .rows
            .iter()
            .filter(|x| x.bucket.ends_with("01:00") && x.provider == "A")
            .map(|x| x.calls)
            .sum();
        assert_eq!(b01, 1, "01 点桶 1 条");
        let buckets: std::collections::HashSet<&str> =
            r.rows.iter().map(|x| x.bucket.as_str()).collect();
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
        let r = q
            .stats_range("week", DAY_START, DAY_START + 86_400_000 * 14)
            .unwrap();
        let real = r.rows.iter().find(|x| x.provider == "A").unwrap();
        assert!(
            real.bucket.starts_with("2026-12-07"),
            "周桶 label={}",
            real.bucket
        );
    }

    /// 47 号 B：dim=model 序列 + 模型汇总表（缺失模型归「未记录模型」；合计与卡片一致）。
    #[test]
    fn model_dim_and_summary_by_model() {
        let (_d, q) = tmpdb();
        ins(&q, DAY_START, "OpenAiResponses", 10, 1, 5);
        ins(&q, DAY_START + 1000, "OpenAiChatCompletions", 7, 2, 0);
        // 两条无模型行（ins 夹具 model 固定 'm'——这里手动插空 model）
        q.conn.execute(
            "INSERT INTO calls (ts_ms, runtime_key, chain_id, provider, model, input_tokens, output_tokens, cache_read)
             VALUES (?1, 'rt:1', 'ar:1', 'AnthropicMessages', '', 3, 0, 0), (?1, 'rt:2', 'ar:2', 'AnthropicMessages', '', 4, 0, 0)",
            rusqlite::params![DAY_START + 2000],
        ).unwrap();
        let from = DAY_START;
        let to = DAY_START + 86_400_000;
        let r = q.stats_range_dim("day", from, to, "model").unwrap();
        let models: std::collections::HashSet<&str> =
            r.rows.iter().map(|x| x.provider.as_str()).collect();
        assert!(models.contains("未记录模型"), "{models:?}");
        assert_eq!(r.totals.calls, 4, "合计与维度无关");
        let unlogged: i64 = r
            .rows
            .iter()
            .filter(|x| x.provider == "未记录模型")
            .map(|x| x.calls)
            .sum();
        assert_eq!(unlogged, 2);
        let sums = q.summary_by_model(Some(from), Some(to)).unwrap();
        let total: i64 = sums.iter().map(|m| m.calls).sum();
        assert_eq!(total, 4, "汇总表合计=卡片合计");
        let anth = sums.iter().find(|m| m.model == "未记录模型").unwrap();
        assert_eq!(anth.providers, "AnthropicMessages");
        assert!(q.stats_range_dim("day", from, to, "bogus").is_err());
    }

    /// 47 号：过滤列表与计数同口径（模型精确匹配 + 半开区间）。
    #[test]
    fn call_filter_model_and_range() {
        let (_d, q) = tmpdb();
        q.conn.execute(
            "INSERT INTO calls (ts_ms, runtime_key, chain_id, provider, model, input_tokens) VALUES
             (?1, 'rt:1', 'ar:1', 'A', 'gpt-9', 1), (?2, 'rt:2', 'ar:2', 'A', 'gpt-9', 2), (?3, 'rt:3', 'ar:3', 'A', '', 4)",
            rusqlite::params![DAY_START, DAY_START + 3600_000, DAY_START + 2 * 3600_000],
        ).unwrap();
        let f = |model: &str, from: i64, to: i64| crate::store::query::CallFilter {
            from_ms: Some(from),
            to_ms: Some(to),
            model: Some(model.into()),
            q: None,
            ..Default::default()
        };
        let rows = q
            .list_calls_filtered(10, &f("gpt-9", DAY_START, DAY_START + 3600_000))
            .unwrap();
        assert_eq!(rows.len(), 1, "半开：终点不计入");
        assert_eq!(
            q.count_calls(&f("gpt-9", DAY_START, DAY_START + 86_400_000))
                .unwrap(),
            2
        );
        assert_eq!(
            q.count_calls(&f("未记录模型", DAY_START, DAY_START + 86_400_000))
                .unwrap(),
            1
        );
        assert_eq!(
            q.list_calls_before_filtered(i64::MAX, 10, &f("gpt-9", 0, i64::MAX))
                .unwrap()
                .len(),
            2
        );
    }

    /// 47 号 §四：命中率口径——cache_read_in_input 时分母不含 cache（示例校验 90%）。
    #[test]
    fn cache_hit_denominator_semantics() {
        let (_d, q) = tmpdb();
        q.conn.execute(
            "INSERT INTO calls (ts_ms, runtime_key, chain_id, provider, model, input_tokens, cache_read, cache_write, cache_read_in_input) VALUES
             (?1, 'rt:1', 'ar:1', 'AnthropicMessages', 'm', 100, 900, 0, 1),
             (?1, 'rt:2', 'ar:2', 'OpenAiResponses', 'm', 1000, 900, 0, 1)",
            rusqlite::params![DAY_START],
        ).unwrap();
        let (num, denom) = q
            .cache_hit_range(Some(DAY_START), Some(DAY_START + 86_400_000))
            .unwrap();
        assert_eq!((num, denom), (1800, 1100));
        // 非 cache_read_in_input：分母 = input + cache_read + cache_write
        q.conn.execute(
            "INSERT INTO calls (ts_ms, runtime_key, chain_id, provider, model, input_tokens, cache_read, cache_write, cache_read_in_input) VALUES
             (?1, 'rt:3', 'ar:3', 'AnthropicMessages', 'm2', 100, 900, 50, 0)",
            rusqlite::params![DAY_START],
        ).unwrap();
        let (num, denom) = q
            .cache_hit_range(Some(DAY_START), Some(DAY_START + 86_400_000))
            .unwrap();
        assert_eq!((num, denom), (2700, 2150));
    }

    /// 非法区间/bucket 报错（不静默回退）。
    #[test]
    fn reversed_range_rejected() {
        let (_d, q) = tmpdb();
        assert!(q.stats_range("day", 200, 100).is_err());
        assert!(q.stats_range("century", 0, 100).is_err());
    }
}
