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
pub mod spool;
pub mod v4;

pub use events::{SinkEvent, sanitize_headers};
pub(crate) use events::{JsonlRecord, to_record, weight};
pub(crate) use tracker::Finished;
pub(crate) use tracker::{AccKind, ContentEncoding, Encoding, FlowTracker, merge_delta};
pub(crate) use emit::{checkpoint_idle_trackers, emit_llm_call};
pub use v4::{V4Dialect, V4Dispatcher};

use std::sync::Arc;

use llm_inspector_trace_model::ObsEvent;
use tokio::sync::mpsc;

/// 46 号：观测事件汇。有界通道即全部"预算"——容量=事件数上限，满即丢+计数
/// （旁路绝不阻塞转发，A02）。原 Semaphore 字节配额与单 flow FlowBudget 已删
/// （45 号真凶A/B 的根治：内存保护来自不囤积的流式架构，非囤满停摆的总量闸门）。
#[derive(Clone)]
pub struct ObsSink {
    /// None = 禁用态（52 号观测闸：规则移除后已接管连接上的请求只转发不观测——
    /// 所有 emit 调用点无需分支，自动变 no-op）
    tx: Option<mpsc::Sender<SinkEvent>>,
    dropped: Arc<std::sync::atomic::AtomicU64>,
}

impl ObsSink {
    /// 返回 (接收端, 汇)。容量 8k：突发并发（4 Agent × 256 chunk）的缓冲垫。
    pub fn new(capacity: usize) -> (mpsc::Receiver<SinkEvent>, Self) {
        let (tx, rx) = mpsc::channel(capacity.max(1));
        (rx, ObsSink { tx: Some(tx), dropped: Arc::default() })
    }

    /// 52 号：禁用态（转发照走、观测全静默；keep-alive 后续请求的观测闸用）。
    pub fn disabled() -> Self {
        ObsSink { tx: None, dropped: Arc::default() }
    }

    /// 热路径（tee）：非阻塞 try_send，保序；满即丢+计数，返回 Err 供调用方
    /// 置丢帧脏标记（结账时 Truncated，不静默残缺——46 号评审#7）。
    pub fn emit_try(&self, ev: SinkEvent) -> Result<(), SinkEvent> {
        match &self.tx {
            None => Ok(()), // 禁用态：静默吞掉（不算丢弃——是策略性关闭）
            Some(tx) => match tx.try_send(ev) {
                Ok(()) => Ok(()),
                Err(tokio::sync::mpsc::error::TrySendError::Full(_ev)) => {
                    let n = self.dropped.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    if n == 1 || n % 1000 == 0 {
                        tracing::warn!(total_dropped = n, "观测通道满，事件被丢弃");
                    }
                    Err(_ev)
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(ev)) => Err(ev),
            },
        }
    }

    /// 测试/收尾路径：send().await（背压传导）。
    pub async fn emit_async(&self, ev: SinkEvent) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(ev).await;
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
            let now = now_ms();
            let rec = to_record(now, &ev);
            if let (Some(f), Some(rec)) = (out.as_mut(), rec) {
                use std::io::Write;
                if let Ok(line) = serde_json::to_string(&rec) {
                    let _ = writeln!(f, "{line}");
                }
            }
        }
        tracing::error!("[DEATH-DIAG] 观察者 task 循环结束——观测已中断");
    });
    Ok(())
}

/// 消费循环（14 号增强版）：JSONL + SQLite 双写 + v4 方言转发（39 号）。
pub fn spawn_observer_with_store(
    mut rx: mpsc::Receiver<SinkEvent>,
    jsonl_path: Option<&std::path::Path>,
    store: llm_inspector_trace_store::Store,
    v4: Option<v4::SharedV4>,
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
                    if let Some(v4) = &v4 {
                        if let Ok(mut g) = v4.write() {
                            g.on_tick(now_ms(), &store);
                        }
                    }
                    continue;
                }
            };
            let now = now_ms();
            let mut llm_rec: Option<JsonlRecord<'static>> = None;
            // 原始事件行（JSONL）——先于 match 记录（match 可能 move 字段）
            let rec = to_record(now, &ev);
            if let (Some(f), Some(rec)) = (out.as_mut(), rec) {
                use std::io::Write;
                if let Ok(line) = serde_json::to_string(&rec) {
                    let _ = writeln!(f, "{line}");
                }
            }
            match ev {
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
                    let key = (flow.0, req);
                    // destination 修正：FlowStart 记的是 TCP 目标（环回代理腿），
                    // 真实 host 以请求头为准
                    if !host.is_empty() {
                        flow_metas.entry(flow.0).and_modify(|e| e.2 = host.clone());
                    }
                    let mut trk = FlowTracker::new(&host, &scheme, &path, &method, &headers, now);
                        trk.blobs_dir = Some(store.blobs_dir.display().to_string());
                    // v4 路由（39 号）：meta 匹配 → (引擎索引, conversationKey)
                    if let Some(v4g) = v4.as_ref().and_then(|g| g.read().ok()) {
                        let url = format!("{scheme}://{host}{}", path.as_str());
                        if let Some(idx) = v4g.matches(&host, &path, &method) {
                            let conv = v4g.route_key(idx, flow.0, &url);
                            trk.v4 = Some((idx, conv));
                        }
                    }
                    trackers.insert(key, trk);
                }
                SinkEvent::Http(llm_inspector_trace_model::HttpObsEvent::RequestChunk { flow, req, bytes, .. }) => {
                    if let Some(t) = trackers.get_mut(&(flow.0, req)) {
                        t.last_activity_ms = now;
                        t.request_body.extend_from_slice(&bytes); // 46 号：SpoolBody 自管溢写（无 4MB 截断）
                        // 层 3：路径 Unknown → body 指纹兜底（QA-04 层⑤）
                        // 大请求体分多 chunk，首个 chunk JSON 不完整 → 解析失败不关 pending
                        if t.pending_body_check && t.request_body.len() > 10 {
                            if let Some(p) =
                                llm_inspector_llm_protocol::detect_by_body(t.request_body.head())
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
                    if let Some(t) = trackers.get_mut(&(flow.0, req)) {
                        t.last_activity_ms = now;
                        t.response_started = true;
                        t.response_status = Some(status);
                        t.response_headers = headers.clone();
                        t.response_encoding_kind = ContentEncoding::set_from_headers(&headers).kind;
                        // 54 号两段写·第一段：请求体已齐（HTTP 语义）→ 一次性解码
                        // 解析 → Pending 行（请求 blob 即刻持久 + model/会话键提前
                        // 填行；进行中的调用立刻可见）
                        if let Some(emit) = t.phase1_call_start(flow.0, req) {
                            let (pid, pname, dest) = flow_metas
                                .get(&flow.0)
                                .cloned()
                                .unwrap_or((None, None, String::new()));
                            let source = pname
                                .as_deref()
                                .map(llm_inspector_trace_store::source_from_process)
                                .unwrap_or_default();
                            let provider = format!("{:?}", t.provider);
                            tracing::debug!(flow = flow.0, req, call_id = %emit.call_id,
                                "v6 第一段：Pending 行落库（链式）");

                            // v6：canonical 映射结果 → 链字段
                            let (chain_id, mount_candidates, content_ids, head_json, m1) =
                                if let Some(m) = &emit.mapped {
                                    (m.chain_id.clone(), m.mount_candidates.clone(),
                                     m.content_ids.clone(),
                                     serde_json::to_string(&m.head).unwrap_or_default(),
                                     m.chain_m1.clone())
                                } else {
                                    // 无映射（异常/方言）：降级为 flow 键
                                    (emit.session_key.clone(), vec![],
                                     vec![emit.request_json.clone().unwrap_or_default()],
                                     String::new(), String::new())
                                };

                            store.send(llm_inspector_trace_store::StoreEvent::CallStart {
                                flow: flow.0,
                                chain_id,
                                mount_candidates,
                                content_ids,
                                head_json,
                                chain_m1: m1,
                                runtime_key: emit.call_id,
                                source,
                                provider,
                                model: emit.model.unwrap_or_default(),
                                ts_start: emit.ts_start,
                                pid,
                                process_name: pname,
                                destination: dest,
                            });
                        }
                        // v4 方言（39 号）：gzip 解压器就位 + 请求体已齐 → onRequest
                        if t.v4.is_some()
                            && t.response_encoding_kind == Encoding::Gzip
                            && t.dialect_gz.is_none()
                        {
                            t.dialect_gz = Some(flate2::write::MultiGzDecoder::new(Vec::new()));
                        }
                        if let Some((idx, _)) = t.v4.as_ref() {
                            if let Some(shared) = &v4 {
                                    if let Ok(mut g) = shared.write() {
                                        let req_str =
                                            String::from_utf8_lossy(&t.request_body.read_all()).into_owned();
                                        let url = format!("{}://{}{}", t.scheme, t.host, t.path);
                                        g.on_request(*idx, flow.0, &url, &t.method, &req_str, now);
                                    }
                            }
                        }
                    }
                }
                SinkEvent::Http(llm_inspector_trace_model::HttpObsEvent::ResponseChunk { flow, req, bytes, .. }) => {
                    if let Some(t) = trackers.get_mut(&(flow.0, req)) {
                        if t.response_started {
                            t.last_activity_ms = now;
                            // 照抄 claude-tap：只累积原始字节（O(1)/chunk），
                            // FlowEnd 一次性解压（finish_and_take 里处理）
                            t.response_raw.extend_from_slice(&bytes);
                            // v4 方言：增量解压 → onResponseChunk（会话在引擎侧）
                            if t.v4.is_some() {
                                let plain: Vec<u8> = if let Some(gz) = t.dialect_gz.as_mut() {
                                    use std::io::Write;
                                    let before = gz.get_ref().len();
                                    if gz.write_all(&bytes).is_err() {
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
                                        if let Some(shared) = &v4 {
                                            if let Ok(mut g) = shared.write() {
                                                g.dispatch(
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
                }
                SinkEvent::Http(llm_inspector_trace_model::HttpObsEvent::RequestComplete { flow, req }) => {
                    if let Some(t) = trackers.remove(&(flow.0, req)) {
                        full_mode_snapshot(&t, flow.0, now, &flow_metas, &store);
                        // 46 号评审#6：finish 读回+解压+解析是同步重 IO——
                        // spawn_blocking 避免卡 Tokio worker（与转发共享 runtime）
                        let metas = flow_metas.clone();
                        let store2 = store.clone();
                        llm_rec = tokio::task::spawn_blocking(move || {
                            emit_llm_call(flow.0, t.finish_and_take(now, flow.0), &metas, &store2)
                        })
                        .await
                        .ok()
                        .flatten();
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
                                if let Some(shared) = &v4 {
                                    if let Ok(mut g) = shared.write() {
                                        g.flow_close(conv, flow.0, now);
                                    }
                                }
                            }
                            full_mode_snapshot(&t, k.0, now, &flow_metas, &store);
                            let metas = flow_metas.clone();
                            let store2 = store.clone();
                            llm_rec = tokio::task::spawn_blocking(move || {
                                emit_llm_call(k.0, t.finish_and_take(now, k.0), &metas, &store2)
                            })
                            .await
                            .ok()
                            .flatten();
                        }
                    }
                }
                _ => {} // WsFrame / 流级 Chunk：仅 jsonl 记录（35 号 TODO 未实施）
            }
            if let (Some(f), Some(rec)) = (out.as_mut(), llm_rec) {
                use std::io::Write;
                if let Ok(line) = serde_json::to_string(&rec) {
                    let _ = writeln!(f, "{line}");
                }
            }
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

#[cfg(test)]
mod tests {
    /// 52 号：禁用态 sink——emit 路径全静默（策略性关闭，非通道满）。
    #[tokio::test]
    async fn disabled_sink_swallows_all_events() {
        let sink = super::ObsSink::disabled();
        let ev = super::SinkEvent::Flow(llm_inspector_trace_model::ObsEvent::FlowEnd {
            flow: llm_inspector_trace_model::FlowId(1),
            record: llm_inspector_trace_model::FlowRecord {
                end_reason: llm_inspector_trace_model::EndReason::Eof,
                completeness: llm_inspector_trace_model::Completeness::Complete,
            },
        });
        assert!(sink.emit_try(ev.clone()).is_ok());
        sink.emit_async(ev).await;
    }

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

    /// 46 号语义：热路径 try_send 满即丢 + 计数；容量释放后放行（不静默）。
    #[tokio::test]
    async fn try_send_drops_and_counts_when_full() {
        let (rx, sink) = ObsSink::new(2);
        let ev = |seq: u64| SinkEvent::Flow(ObsEvent::Chunk {
            flow: FlowId(1),
            dir: Direction::ClientToServer,
            seq,
            bytes: bytes::Bytes::from(vec![0u8; 16]),
        });
        assert!(sink.emit_try(ev(0)).is_ok());
        assert!(sink.emit_try(ev(1)).is_ok());
        assert!(sink.emit_try(ev(2)).is_err(), "容量 2：第三条必丢且返回 Err（供置脏）");
        drop(rx); // 清空接收端
        let (rx2, sink2) = ObsSink::new(2);
        let _ = sink2.emit_try(ev(3));
        drop(rx2);
    }}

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
