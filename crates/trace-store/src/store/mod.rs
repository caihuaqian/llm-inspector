//! 存储门面：独立写线程 + 批量写入 + 完整性语义（A04）。
//!
//! 写线程持续排空队列；每条记录写入成功才标 Complete，失败标 StoreFailed
//! 并继续——**存储故障不阻塞队列消费，不传导到转发**。
//!
//! 37 号重构拆分：samples（full 样本落盘 + 工具）/ migrate（A11 键迁移）/
//! query（只读查询接口），对外路径 `trace_store::store::*` 不变。

pub mod analytics;
pub mod chain;
mod migrate;
mod mount;
mod query;
mod samples;

pub use analytics::{
    AnalyticsFacets, CacheDiff, DeltaCounts, HeavyBlob, ProcessFacet, SequenceBlock, SliceAnatomy,
    SliceAnatomyReq, TopologyNode, TypeByteStat,
};
pub(crate) use migrate::migrate_unknown_sample_keys;
pub use query::{CallDetail, CallFilter, CallRow, ModelSummary, ProviderSummary, Query, StatsRow};

use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;

use anyhow::Result;
use rusqlite::Connection;

use crate::schema::init_db;

mod events;
pub use events::{CallMetrics, StoreEvent};
/// Unknown 流量存储策略（33 号：一个机制两档预设 + 关闭位）
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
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
    cfg_unknown_policy: std::sync::Arc<std::sync::Mutex<UnknownPolicy>>,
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
            cfg_unknown_policy: std::sync::Arc::clone(&self.cfg_unknown_policy),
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
        let histories = chain::Histories::load(&conn)?;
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
            policy: cfg.unknown_policy.unwrap_or(UnknownPolicy::Sample),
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
                    histories,
                };
                writer.run(rx);
            })?;

        Ok(Store {
            tx: Some(tx),
            handle: Some(handle),
            db_path,
            blobs_dir,
            cfg_unknown_policy: std::sync::Arc::new(std::sync::Mutex::new(
                cfg.unknown_policy.unwrap_or(UnknownPolicy::Sample),
            )),
        })
    }

    /// 发射事件到写线程（非阻塞；写线程持续排空）。
    pub fn send(&self, ev: StoreEvent) {
        if let StoreEvent::SetSamplesCfg(cfg) = &ev {
            *self
                .cfg_unknown_policy
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = cfg.policy;
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(ev);
        }
    }

    /// 当前 Unknown 策略（full 模式判定用：全留档调试增强）。
    pub fn unknown_policy(&self) -> UnknownPolicy {
        *self
            .cfg_unknown_policy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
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
    /// 库里有哪几段历史（119 号）：写线程自己维护，启动时从库重建
    histories: chain::Histories,
}

/// 采样策略（33 号；48 号起可运行时更新）
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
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
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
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
            StoreEvent::SessionEnd {
                runtime_keys,
                ts_end,
            } => {
                for key in &runtime_keys {
                    self.conn.execute(
                        "UPDATE calls SET stop_reason='interrupted', completeness='Complete',
                            duration_ms=?1 - ts_ms,
                            abort_source=COALESCE(abort_source, 'timeout')
                         WHERE runtime_key=?2 AND completeness='Pending'",
                        rusqlite::params![ts_end as i64, key],
                    )?;
                }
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
                parent_response_ref,
                session_ref,
                is_stateful_turn,
            } => mount::insert_call_start(
                &mut self.conn,
                &self.blobs,
                &mut self.histories,
                mount::CallStartRow {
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
                    parent_response_ref,
                    session_ref,
                    is_stateful_turn,
                },
            ),
            StoreEvent::CallEnd {
                call_id,
                response,
                response_ref,
                session_ref,
                ts_end,
                stop_reason,
                parser_errors,
                input_tokens,
                output_tokens,
                metrics,
            } => {
                let blob_ref = (!response.is_empty()).then(|| self.write_blob(response.as_bytes()));
                let updated = self.conn.execute(
                    "UPDATE calls SET response_blob_ref=COALESCE(?1, response_blob_ref),
                        duration_ms=?2 - ts_ms, stop_reason=?3, parser_errors=?4,
                        input_tokens=?5, output_tokens=?6, response_ref=COALESCE(?7, response_ref),
                        session_ref=COALESCE(NULLIF(session_ref, ''), NULLIF(?8, '')),
                        ttft_ms=COALESCE(?10, ttft_ms),
                        first_output_ms=COALESCE(?11, first_output_ms),
                        abort_source=COALESCE(?12, abort_source),
                        conn_reused=COALESCE(?13, conn_reused),
                        connect_ms=COALESCE(?14, connect_ms),
                        wire_req_bytes=COALESCE(?15, wire_req_bytes),
                        wire_resp_bytes=COALESCE(?16, wire_resp_bytes),
                        completeness='Complete'
                     WHERE runtime_key=?9 AND completeness='Pending'",
                    rusqlite::params![
                        blob_ref,
                        ts_end as i64,
                        stop_reason,
                        parser_errors,
                        input_tokens as i64,
                        output_tokens as i64,
                        response_ref,
                        session_ref,
                        call_id,
                        metrics.ttft_ms.map(|v| v as i64),
                        metrics.first_output_ms.map(|v| v as i64),
                        metrics.abort_source,
                        metrics.conn_reused.map(i64::from),
                        metrics.connect_ms.map(|v| v as i64),
                        metrics.wire_req_bytes.map(|v| v as i64),
                        metrics.wire_resp_bytes.map(|v| v as i64),
                    ],
                )?;
                if updated == 0 {
                    tracing::warn!(runtime_key = %call_id, "CallEnd 未命中任何 Pending 行");
                }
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
                request_json: _,
                response_json,
                parent_response_ref,
                response_ref,
                session_ref,
                metrics,
            } => {
                // 54 号两段写·第二段：优先 UPDATE 本调用的 Pending 行
                //（request blob 已在第一段持久——不重写；两段路径 request_json=None）
                let resp_blob_ref = response_json
                    .as_deref()
                    .map(|j| self.write_blob(j.as_bytes()));
                let updated = self.conn.execute(
                    "UPDATE calls SET flow_id=?1, source=?2, pid=?3, process_name=?4, destination=?5,
                        provider=?6, model=?7, input_tokens=?8, output_tokens=?9, cache_read=?10,
                        cache_write=?11, cache_read_in_input=?12, stop_reason=?13, parser_errors=?14,
                        duration_ms=?15, response_blob_ref=?16, completeness='Complete',
                        response_ref=COALESCE(?18, response_ref), session_ref=COALESCE(?19, session_ref),
                        ttft_ms=?20, first_output_ms=?21, abort_source=?22,
                        conn_reused=?23, connect_ms=?24, wire_req_bytes=?25, wire_resp_bytes=?26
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
                        resp_blob_ref.clone().unwrap_or_default(),
                        call_id,
                        response_ref,
                        session_ref,
                        metrics.ttft_ms.map(|v| v as i64),
                        metrics.first_output_ms.map(|v| v as i64),
                        metrics.abort_source.clone(),
                        metrics.conn_reused.map(i64::from),
                        metrics.connect_ms.map(|v| v as i64),
                        metrics.wire_req_bytes.map(|v| v as i64),
                        metrics.wire_resp_bytes.map(|v| v as i64),
                    ],
                )?;
                if updated > 0 {
                    return Ok(());
                }
                // 回退：无 Pending 行（ResponseStart 未到/旧路径/异常）→ 一次性 INSERT。
                // OR IGNORE：chain_id 是内容寻址——同内容请求重试/跨 boot 重放时
                // 该链节点已存在（首见已记录），静默去重而非 StoreFailed 丢数据
                let prev_id = parent_response_ref
                    .as_deref()
                    .and_then(|r| mount::parent_chain_by_response_ref(&self.conn, r));
                self.conn.execute(
                    "INSERT OR IGNORE INTO calls (ts_ms, runtime_key, chain_id, prev_id, flow_id, pid, process_name, destination,
                        provider, model, input_tokens, output_tokens, cache_read, cache_write,
                        cache_read_in_input, stop_reason, parser_errors, duration_ms, source,
                        response_blob_ref, response_ref, session_ref, completeness,
                        ttft_ms, first_output_ms, abort_source, conn_reused, connect_ms, wire_req_bytes, wire_resp_bytes)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, 'Complete',
                             ?23, ?24, ?25, ?26, ?27, ?28, ?29)",
                    rusqlite::params![
                        ts_ms as i64,
                        call_id,
                        format!("ar:fallback:{call_id}"),
                        prev_id,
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
                        resp_blob_ref.unwrap_or_default(),
                        response_ref,
                        session_ref,
                        metrics.ttft_ms.map(|v| v as i64),
                        metrics.first_output_ms.map(|v| v as i64),
                        metrics.abort_source,
                        metrics.conn_reused.map(i64::from),
                        metrics.connect_ms.map(|v| v as i64),
                        metrics.wire_req_bytes.map(|v| v as i64),
                        metrics.wire_resp_bytes.map(|v| v as i64),
                    ],
                )?;
                Ok(())
            }
            StoreEvent::GenericCall {
                flow,
                ts_ms,
                pid,
                process_name,
                host,
                path,
                method,
                model,
                req_body,
                req_decoded,
                resp_body,
                resp_decoded,
            } => {
                // 69 号：薄行 + 双向原始体（解码后优先——那是给人看的）
                let req_payload = req_decoded.as_deref().unwrap_or(&req_body);
                let resp_payload = resp_decoded.as_deref().unwrap_or(&resp_body);
                let req_ref = self.write_blob(req_payload);
                let resp_ref = self.write_blob(resp_payload);
                self.conn.execute(
                    "INSERT INTO generic_calls (ts_ms, flow, host, path, method, pid,
                                                 process_name, model, req_blob_ref, resp_blob_ref,
                                                 req_bytes, resp_bytes)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    rusqlite::params![
                        ts_ms as i64,
                        flow as i64,
                        host,
                        path,
                        method,
                        pid,
                        process_name,
                        model,
                        req_ref,
                        resp_ref,
                        req_body.len() as i64,
                        resp_body.len() as i64,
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
                        flow,
                        &pid,
                        &process_name,
                        ts_ms,
                        &host,
                        &url,
                        &method,
                        &content_type,
                        &req_headers,
                        &req_body,
                        req_decoded.as_ref(),
                        resp_status,
                        &resp_headers,
                        &resp_body,
                        resp_decoded.as_ref(),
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
        assert_eq!(
            (min_ts, max_ts),
            (3, 7),
            "留下的是最新的（3..7），最老的 0/1/2 被逐出"
        );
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
