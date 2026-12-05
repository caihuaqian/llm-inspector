//! 观测旁路（10 号）：脱敏、字节有界等待队列、JSONL sink。
//!
//! A02 语义：队列按字节有界、满时**等待**（背压），不丢 chunk。
//! 实现注记：tee 的发射经 `emit_spawn`（try_send 保序，满即丢+计数——
//! 13 号实测：spawn 并发发射乱序搅乱 SSE；宁可丢片由完整性标记兜底）。
//!
//! 37 号重构拆分：events（类型+序列化）/ tracker（累积器）/ emit（结账）。
//! 39 号 v4：方言会话移交 V4Dispatcher（JS 状态机 + 两段写），v3 结账退役。
//! 2026-12-05 重建：mod.rs 因批量替换事故损毁，以 git HEAD 的 observe.rs
//! （36 号 commit，1593 行）为基线 + 当日全部改动（35/36/39 号）重建。

mod emit;
mod events;
mod tracker;
pub mod v4;

pub use events::{SinkEvent, sanitize_headers};
pub(crate) use events::{JsonlRecord, to_record, weight};
pub(crate) use tracker::Finished;
pub(crate) use tracker::{AccKind, ContentEncoding, Encoding, FlowTracker, merge_delta};
pub(crate) use emit::{checkpoint_idle_trackers, emit_llm_call};
pub use v4::{V4Dialect, V4Dispatcher};

use std::sync::Arc;

use llm_inspector_trace_model::ObsEvent;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;

pub const DEFAULT_BUDGET_BYTES: usize = 64 * 1024 * 1024;

/// 观测事件汇：字节有界、满时等待（A02）。
#[derive(Clone)]
pub struct ObsSink {
    tx: mpsc::Sender<SinkEvent>,
    budget: Arc<Semaphore>,
    dropped: Arc<std::sync::atomic::AtomicU64>,
}

impl ObsSink {
    /// 返回 (接收端, 预算信号量, 汇)。
    pub fn new(capacity: usize, budget_bytes: usize) -> (mpsc::Receiver<SinkEvent>, Arc<Semaphore>, Self) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        let budget = Arc::new(Semaphore::new(budget_bytes));
        (rx, Arc::clone(&budget), ObsSink { tx, budget, dropped: Arc::default() })
    }

    /// 发射（等待配额—— A02 满时背压；消费端归还配额）。
    pub async fn emit(&self, ev: SinkEvent) {
        let w = weight(&ev) as usize;
        if let Ok(_permit) = self.budget.acquire_many(w as u32).await {
            if self.tx.send(ev).await.is_err() {
                self.budget.add_permits(w); // 消费端消亡：归还，事件放弃
            }
        }
    }

    /// tee 场景：**顺序**非阻塞发射（try_send）。
    ///
    /// 设计修正（13 号实测教训）：spawn 并发发射会导致 s2c chunk 乱序到达
    /// （seq 2 迟于 seq 3），SSE 字节流被搅乱、语义解析必然失败。正确语义：
    /// body poll 天然串行 → try_send 保持顺序；通道满时丢弃该 chunk
    /// （比乱序好——宁可丢片由完整性标记兜底，A04/R02）。
    pub fn emit_spawn(&self, ev: SinkEvent) {
        use std::sync::atomic::Ordering;
        use tokio::sync::mpsc::error::TrySendError;
        match self.tx.try_send(ev) {
            Ok(()) => {}
            // 满即丢 + 计数告警（静默丢弃是数据完整性事故——16k 容量被
            // 打穿必须被看见，2026-12-05 空快照教训）
            Err(TrySendError::Full(_)) => {
                let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                if n == 1 || n % 1000 == 0 {
                    tracing::warn!(total_dropped = n, "观测通道满，事件被丢弃");
                }
            }
            Err(TrySendError::Closed(_)) => {}
        }
    }
}

/// 打开 JSONL（追加模式——2026-12-05 事故：扩展/CLI 重启不得清空证据流）。
fn open_jsonl(p: &std::path::Path) -> anyhow::Result<std::io::BufWriter<std::fs::File>> {
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    Ok(std::io::BufWriter::new(
        std::fs::OpenOptions::new().create(true).append(true).open(p)?,
    ))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 消费循环（14 号版）：JSONL only。CLI 冒烟用。
pub fn spawn_observer(
    mut rx: mpsc::Receiver<SinkEvent>,
    budget: Arc<Semaphore>,
    jsonl_path: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let mut out = match jsonl_path {
        Some(p) => Some(open_jsonl(p)?),
        None => None,
    };
    tokio::spawn(async move {
        let mut flush_tick = tokio::time::interval(std::time::Duration::from_millis(200));
        flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let ev = tokio::select! {
                ev = rx.recv() => match ev {
                    Some(e) => e,
                    None => {
                        tracing::error!("[DEATH-DIAG] 观察者通道关闭（发射端全部 drop）→ 循环退出");
                        break;
                    }
                },
                _ = flush_tick.tick() => {
                    if let Some(f) = out.as_mut() {
                        use std::io::Write;
                        let _ = f.flush();
                    }
                    continue;
                }
            };
            let w = weight(&ev) as usize;
            let now = now_ms();
            let rec = to_record(now, &ev);
            if let (Some(f), Some(rec)) = (out.as_mut(), rec) {
                use std::io::Write;
                if let Ok(line) = serde_json::to_string(&rec) {
                    let _ = writeln!(f, "{line}");
                }
            }
            budget.add_permits(w);
        }
        tracing::error!("[DEATH-DIAG] 观察者 task 循环结束——观测已中断");
    });
    Ok(())
}

/// 消费循环（14 号增强版）：JSONL + SQLite 双写 + v4 方言转发（39 号）。
pub fn spawn_observer_with_store(
    mut rx: mpsc::Receiver<SinkEvent>,
    budget: Arc<Semaphore>,
    jsonl_path: Option<&std::path::Path>,
    store: llm_inspector_trace_store::Store,
    mut v4: Option<V4Dispatcher>,
) -> anyhow::Result<()> {
    let mut out = match jsonl_path {
        Some(p) => Some(open_jsonl(p)?),
        None => None,
    };
    tokio::spawn(async move {
        let mut trackers: std::collections::HashMap<(u64, u64), FlowTracker> =
            std::collections::HashMap::new();
        let mut flow_metas: std::collections::HashMap<u64, (Option<u32>, Option<String>, String)> =
            std::collections::HashMap::new();
        let mut flush_tick = tokio::time::interval(std::time::Duration::from_millis(200));
        flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let ev = tokio::select! {
                ev = rx.recv() => match ev {
                    Some(e) => e,
                    None => {
                        // 36 号验尸：唯一合法退出路径 = 所有发射端 drop
                        tracing::error!("[DEATH-DIAG] 观察者通道关闭（发射端全部 drop）→ 循环退出");
                        break;
                    }
                },
                _ = flush_tick.tick() => {
                    if let Some(f) = out.as_mut() {
                        use std::io::Write;
                        let _ = f.flush();
                    }
                    // 35 号 idle-flush：通道腿空闲≥3s → checkpoint 样本落盘
                    checkpoint_idle_trackers(&mut trackers, &store, &flow_metas);
                    // 39 号 v4：onTick 节流 + conv 超时回收 + emit 消费（两段写）
                    if let Some(v4) = v4.as_mut() {
                        v4.on_tick(now_ms(), &store);
                    }
                    continue;
                }
            };
            let w = weight(&ev) as usize;
            let now = now_ms();
            let mut llm_rec: Option<JsonlRecord<'static>> = None;
            match &ev {
                SinkEvent::Flow(ObsEvent::FlowStart { flow }) => {
                    flow_metas.insert(
                        flow.flow.0,
                        (flow.pid, flow.process_name.clone(), flow.destination.clone()),
                    );
                }
                SinkEvent::Http(llm_inspector_trace_model::HttpObsEvent::RequestStart {
                    flow,
                    req,
                    method,
                    path,
                    headers,
                    scheme,
                    authority,
                }) => {
                    let host = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
                        .map(|(_, v)| v.clone())
                        .filter(|h| !h.is_empty())
                        .or_else(|| {
                            let a = authority.clone();
                            (!a.is_empty()).then_some(a)
                        })
                        .unwrap_or_default();
                    // keep-alive 归属修复（32 号）：按 (flow, req) 记账
                    let key = (flow.0, *req);
                    // destination 修正：FlowStart 记的是 TCP 目标（环回代理腿），
                    // 真实 host 以请求头为准
                    if !host.is_empty() {
                        flow_metas.entry(flow.0).and_modify(|e| e.2 = host.clone());
                    }
                    let mut trk = FlowTracker::new(&host, scheme, path, method, headers, now);
                    // v4 路由（39 号）：meta 匹配 → (引擎索引, conversationKey)
                    if let Some(v4) = v4.as_ref() {
                        let url = format!("{scheme}://{host}{path}");
                        if let Some(idx) = v4.matches(&host, path, method) {
                            let conv = v4.route_key(idx, flow.0, &url);
                            trk.v4 = Some((idx, conv));
                        }
                    }
                    trackers.insert(key, trk);
                }
                SinkEvent::Http(llm_inspector_trace_model::HttpObsEvent::RequestChunk { flow, req, bytes, .. }) => {
                    if let Some(t) = trackers.get_mut(&(flow.0, *req)) {
                        t.last_activity_ms = now;
                        if t.request_body.len() < 4 * 1024 * 1024 {
                            t.request_body.extend_from_slice(bytes);
                        }
                        // 层 3：路径 Unknown → body 指纹兜底（QA-04 层⑤）
                        // 大请求体分多 chunk，首个 chunk JSON 不完整 → 解析失败不关 pending
                        if t.pending_body_check && t.request_body.len() > 10 {
                            if let Some(p) =
                                llm_inspector_llm_protocol::detect_by_body(&t.request_body)
                            {
                                t.pending_body_check = false; // 命了才关
                                t.provider = p.clone();
                                if matches!(p, llm_inspector_llm_protocol::Provider::LlmGeneric) {
                                    t.acc = AccKind::Gemini(
                                        llm_inspector_llm_protocol::GeminiAccumulator::new(),
                                    );
                                }
                            }
                        }
                    }
                }
                SinkEvent::Http(llm_inspector_trace_model::HttpObsEvent::ResponseStart { flow, req, status, headers, .. }) => {
                    if let Some(t) = trackers.get_mut(&(flow.0, *req)) {
                        t.last_activity_ms = now;
                        t.response_started = true;
                        t.response_status = Some(*status);
                        t.response_headers = headers.clone();
                        t.response_encoding_kind = ContentEncoding::set_from_headers(headers).kind;
                        // v4 方言（39 号）：gzip 解压器就位 + 请求体已齐 → onRequest
                        if t.v4.is_some()
                            && t.response_encoding_kind == Encoding::Gzip
                            && t.dialect_gz.is_none()
                        {
                            t.dialect_gz = Some(flate2::write::MultiGzDecoder::new(Vec::new()));
                        }
                        if let Some((idx, _)) = t.v4.as_ref() {
                            if let Some(v4) = v4.as_mut() {
                                let req_str =
                                    String::from_utf8_lossy(&t.request_body).into_owned();
                                let url = format!("{}://{}{}", t.scheme, t.host, t.path);
                                v4.on_request(*idx, flow.0, &url, &t.method, &req_str, now);
                            }
                        }
                    }
                }
                SinkEvent::Http(llm_inspector_trace_model::HttpObsEvent::ResponseChunk { flow, req, bytes, .. }) => {
                    if let Some(t) = trackers.get_mut(&(flow.0, *req)) {
                        if t.response_started {
                            t.last_activity_ms = now;
                            // 照抄 claude-tap：只累积原始字节（O(1)/chunk），
                            // FlowEnd 一次性解压（finish_and_take 里处理）
                            t.response_raw.extend_from_slice(bytes);
                            // v4 方言：增量解压 → onResponseChunk（会话在引擎侧）
                            if t.v4.is_some() {
                                let plain: Vec<u8> = if let Some(gz) = t.dialect_gz.as_mut() {
                                    use std::io::Write;
                                    let before = gz.get_ref().len();
                                    if gz.write_all(bytes).is_err() {
                                        Vec::new()
                                    } else {
                                        gz.get_ref()[before..].to_vec()
                                    }
                                } else {
                                    bytes.to_vec()
                                };
                                if !plain.is_empty() {
                                    let chunk_str =
                                        String::from_utf8_lossy(&plain).into_owned();
                                    if let Some((idx, conv)) = t.v4.clone() {
                                        if let Some(v4) = v4.as_mut() {
                                            v4.dispatch(
                                                idx,
                                                &conv,
                                                llm_inspector_dialect_js::v4::JsEvent::ResponseChunk {
                                                    ts: now,
                                                    flow: flow.0,
                                                    chunk: chunk_str,
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                SinkEvent::Http(llm_inspector_trace_model::HttpObsEvent::RequestComplete { flow, req }) => {
                    if let Some(t) = trackers.remove(&(flow.0, *req)) {
                        full_mode_snapshot(&t, flow.0, now, &flow_metas, &store);
                        llm_rec =
                            emit_llm_call(flow.0, t.finish_and_take(now, flow.0), &flow_metas, &store);
                    }
                }
                SinkEvent::Flow(ObsEvent::FlowEnd { flow, .. }) => {
                    // 连接关闭：清该 flow 全部在途请求（各结各账）+ v4 通道关闭事件
                    let keys: Vec<(u64, u64)> = trackers
                        .keys()
                        .filter(|(f, _)| *f == flow.0)
                        .cloned()
                        .collect();
                    for k in keys {
                        if let Some(t) = trackers.remove(&k) {
                            if let Some((idx, conv)) = t.v4.as_ref() {
                                if let Some(v4) = v4.as_mut() {
                                    v4.flow_close(conv, flow.0, now);
                                }
                            }
                            full_mode_snapshot(&t, k.0, now, &flow_metas, &store);
                            llm_rec =
                                emit_llm_call(k.0, t.finish_and_take(now, k.0), &flow_metas, &store);
                        }
                    }
                }
                _ => {} // WsFrame / 流级 Chunk：仅 jsonl 记录（35 号 TODO 未实施）
            }
            // 原始事件行（JSONL）
            let rec = to_record(now, &ev);
            if let (Some(f), Some(rec)) = (out.as_mut(), rec) {
                use std::io::Write;
                if let Ok(line) = serde_json::to_string(&rec) {
                    let _ = writeln!(f, "{line}");
                }
            }
            if let (Some(f), Some(rec)) = (out.as_mut(), llm_rec) {
                use std::io::Write;
                if let Ok(line) = serde_json::to_string(&rec) {
                    let _ = writeln!(f, "{line}");
                }
            }
            budget.add_permits(w);
        }
        // 36 号验尸：观察者本应永不退出。任何路径到达这里都是观测中断事故。
        tracing::error!("[DEATH-DIAG] 观察者 task 循环结束——观测已中断（trackers 全部滞留内存）");
    });
    Ok(())
}

/// full 模式全留档（用户裁定 2026-12-05 调试增强）：detect 命中的 LLM 流量
/// 也落完整成对样本——samples/ 成为全流量快照层，判读不再跨 jsonl/calls/blobs。
/// （Unknown 流量本来就走样本路径；方言 v4 流量 provider=Unknown 同样已覆盖。）
fn full_mode_snapshot(
    t: &FlowTracker,
    flow: u64,
    now: u64,
    flow_metas: &std::collections::HashMap<u64, (Option<u32>, Option<String>, String)>,
    store: &llm_inspector_trace_store::Store,
) {
    use llm_inspector_llm_protocol::Provider;
    if store.unknown_policy() != llm_inspector_trace_store::UnknownPolicy::Full {
        return;
    }
    if matches!(t.provider, Provider::Unknown) {
        return; // Unknown 走 finish 内的样本路径，勿重复
    }
    if let Some(ev) = emit::to_unknown_sample(t.snapshot_unknown(now), flow, now, flow_metas) {
        store.send(ev);
    }
}

/// 每进程并发 flow 观测预算（入口层限流用）。
pub struct FlowBudget {
    pub max: u64,
    used: std::sync::atomic::AtomicU64,
}

impl FlowBudget {
    pub fn new(max: u64) -> Self {
        Self { max, used: std::sync::atomic::AtomicU64::new(0) }
    }
    pub fn try_acquire(&self) -> bool {
        let u = self.used.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if u >= self.max {
            self.used.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            false
        } else {
            true
        }
    }
    pub fn release(&self) {
        self.used.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
    pub fn used(&self) -> u64 {
        self.used.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn exceeded(&self) -> bool {
        self.used.load(std::sync::atomic::Ordering::Relaxed) > self.max
    }
    /// 记录并返回是否仍在预算内。
    pub fn charge(&self, n: u64) -> bool {
        let used = self.used.fetch_add(n, std::sync::atomic::Ordering::Relaxed) + n;
        used <= self.max
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm_inspector_trace_model::{Direction, FlowId};

    /// 36 号定罪回归：首次 merge 时 pending 是 Null——旧版 unwrap() 在此 panic，
    /// 两轮 gemini 复现均死于此（2026-12-05）。
    #[test]
    fn merge_delta_accepts_null_first_operand() {
        let merged = tracker::merge_delta(
            serde_json::Value::Null,
            serde_json::json!({"stopReason": "done", "deltaText": "你好"}),
        );
        assert_eq!(merged["stopReason"], "done");
        assert_eq!(merged["deltaText"], "你好");
    }

    /// 35 号修订回归：长轮询 tracker 的 idle 快照是 **append 不覆盖**——
    /// 旧版一次 checkpoint 后 remove tracker，gemini 回答主体 46KB 全丢。
    #[test]
    fn idle_checkpoint_appends_and_keeps_tracker() {
        use std::collections::HashMap;
        let dir = tempfile::tempdir().unwrap();
        let mut store = llm_inspector_trace_store::Store::open_with(
            dir.path(),
            llm_inspector_trace_store::StoreConfig {
                unknown_policy: Some(llm_inspector_trace_store::UnknownPolicy::Full),
                ..Default::default()
            },
        )
        .unwrap();
        let mut trackers: HashMap<(u64, u64), FlowTracker> = HashMap::new();
        let metas: HashMap<u64, (Option<u32>, Option<String>, String)> = HashMap::new();
        let t = trackers.entry((1, 3)).or_insert_with(|| {
            FlowTracker::new(
                "geminiweb-pa.example.com",
                "https",
                "/v1/processSession?gsessionid=abc",
                "GET",
                &[],
                1000,
            )
        });
        t.response_started = true;
        t.response_raw.extend_from_slice(&vec![b'x'; 2500]);
        t.last_activity_ms = 0; // 远古 → idle

        let count_files = || {
            std::fs::read_dir(dir.path().join("samples"))
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter(|e| e.path().extension().map(|x| x == "json").unwrap_or(false))
                        .count()
                })
                .unwrap_or(0)
        };
        emit::checkpoint_idle_trackers(&mut trackers, &store, &metas);
        store.close();
        assert_eq!(count_files(), 1, "首轮 idle 快照落盘");
        let n1 = count_files();

        // 增量 <2KB：不刷盘
        let t = trackers.get_mut(&(1, 3)).unwrap();
        t.response_raw.extend_from_slice(&vec![b'y'; 100]);
        t.last_activity_ms = 0;
        let mut store2 = llm_inspector_trace_store::Store::open_with(
            dir.path(),
            llm_inspector_trace_store::StoreConfig {
                unknown_policy: Some(llm_inspector_trace_store::UnknownPolicy::Full),
                ..Default::default()
            },
        )
        .unwrap();
        emit::checkpoint_idle_trackers(&mut trackers, &store2, &metas);
        store2.close();
        assert_eq!(count_files(), n1, "增量不足 2KB 不追加");

        // 增量 ≥2KB：追加第二份（tracker 仍在，数据持续累积）
        let t = trackers.get_mut(&(1, 3)).unwrap();
        t.response_raw.extend_from_slice(&vec![b'z'; 3000]);
        t.last_activity_ms = 0;
        let mut store3 = llm_inspector_trace_store::Store::open_with(
            dir.path(),
            llm_inspector_trace_store::StoreConfig {
                unknown_policy: Some(llm_inspector_trace_store::UnknownPolicy::Full),
                ..Default::default()
            },
        )
        .unwrap();
        emit::checkpoint_idle_trackers(&mut trackers, &store3, &metas);
        store3.close();
        assert_eq!(count_files(), n1 + 1, "足量增量追加一份（append 不覆盖）");
        assert!(trackers.contains_key(&(1, 3)), "tracker 保留，通道可续推");
        assert_eq!(trackers.get(&(1, 3)).unwrap().response_raw.len(), 5600);
    }

    #[test]
    fn headers_pass_through_unsanitized() {
        let headers = vec![
            ("Authorization".to_string(), "Bearer sk-real-value".to_string()),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];
        let out = sanitize_headers(&headers);
        assert_eq!(out[0].1, "Bearer sk-real-value", "全量记录（用户裁定）");
        assert_eq!(out[1].1, "application/json");
    }

    #[tokio::test]
    async fn queue_backpressure_waits_then_releases() {
        let (rx, budget, sink) = ObsSink::new(8, 100);
        let task = tokio::spawn(async move {
            sink.emit(SinkEvent::Flow(ObsEvent::Chunk {
                flow: FlowId(1),
                dir: Direction::ClientToServer,
                seq: 0,
                bytes: bytes::Bytes::from(vec![0u8; 200]),
            }))
            .await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!task.is_finished(), "超预算事件应等待（A02），而不是丢弃");
        budget.add_permits(200);
        tokio::time::timeout(std::time::Duration::from_millis(300), task)
            .await
            .expect("归还配额后应放行")
            .unwrap();
        drop(rx);
    }
}

#[cfg(test)]
mod full_snapshot_tests {
    use super::*;

    /// 用户裁定（2026-12-05 调试增强）：full 模式下 detect 命中的流量
    /// 也落完整样本——samples/ 成为全量留档层。
    #[test]
    fn full_mode_snapshots_detected_llm_traffic() {
        use std::collections::HashMap;
        let dir = tempfile::tempdir().unwrap();
        let mut store = llm_inspector_trace_store::Store::open_with(
            dir.path(),
            llm_inspector_trace_store::StoreConfig {
                unknown_policy: Some(llm_inspector_trace_store::UnknownPolicy::Full),
                ..Default::default()
            },
        )
        .unwrap();
        // detect 命中：Anthropic 官方端点
        let t = FlowTracker::new(
            "api.anthropic.com",
            "https",
            "/v1/messages",
            "POST",
            &[("content-type".into(), "application/json".into())],
            1000,
        );
        let metas: HashMap<u64, (Option<u32>, Option<String>, String)> = HashMap::new();
        full_mode_snapshot(&t, 1, 2000, &metas, &store);
        store.close();
        let n = std::fs::read_dir(dir.path().join("samples"))
            .map(|rd| rd.filter_map(|e| e.ok()).count())
            .unwrap_or(0);
        assert_eq!(n, 1, "detect 命中的 LLM 流量在 full 模式下也落样本");

        // 非 full 模式：不落（保持原行为）
        let dir2 = tempfile::tempdir().unwrap();
        let mut store2 = llm_inspector_trace_store::Store::open(dir2.path()).unwrap();
        let t2 = FlowTracker::new(
            "api.anthropic.com",
            "https",
            "/v1/messages",
            "POST",
            &[],
            1000,
        );
        full_mode_snapshot(&t2, 1, 2000, &metas, &store2);
        store2.close();
        let n2 = std::fs::read_dir(dir2.path().join("samples"))
            .map(|rd| rd.filter_map(|e| e.ok()).count())
            .unwrap_or(0);
        assert_eq!(n2, 0, "sample 档不落（仅 full 模式全留档）");
    }
}
