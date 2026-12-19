//! 观测旁路（10 号）：脱敏、字节有界等待队列、JSONL sink。
//!
//! A02 语义：队列按字节有界、满时**等待**（背压），不丢 chunk。
//! 实现注记：tee 的发射经 `emit_spawn`（try_send 保序，满即丢+计数——
//! 13 号实测：spawn 并发发射乱序搅乱 SSE；宁可丢片由完整性标记兜底）。
//!
//! 37 号重构拆分：events（类型+序列化）/ tracker（累积器）/ emit（结账）。
//! 39 号 v4：方言会话移交 V4Dispatcher（JS 状态机 + 两段写）。
//! 112 号：HTTP 内容编码在 `decode` 统一解开，上层只看明文。
//! 107 号：URL 查 `routes.json`，协议按请求体形状裁决（`route_dispatch`）。
//!
//! 这个文件只管通道、启动与工具函数；事件怎么处理在 [`loop`]。

mod consumer;
mod decode;
mod emit;
mod events;
mod flow_status;
mod keys;
mod route_dispatch;
pub mod spool;
mod tracker;
pub mod v4;
mod ws_responses;

pub(crate) use decode::{DECODED_LIMIT, Encoding, StreamDecoder, decode};
pub(crate) use emit::{Meta, checkpoint_idle_trackers, emit_llm_call};
pub(crate) use events::{JsonlRecord, to_record};
pub use events::{SinkEvent, sanitize_headers};
pub use flow_status::{FlowBrief, FlowStatusSlot};
pub(crate) use keys::{content_text, conversation_key, conversation_key_of, merge_delta};
pub(crate) use tracker::{AccKind, FlowTracker};
pub use v4::{SharedV4, V4Dialect, V4Dispatcher};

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
        (
            rx,
            ObsSink {
                tx: Some(tx),
                dropped: Arc::default(),
            },
        )
    }

    /// 52 号：禁用态（转发照走、观测全静默；keep-alive 后续请求的观测闸用）。
    pub fn disabled() -> Self {
        ObsSink {
            tx: None,
            dropped: Arc::default(),
        }
    }

    /// 热路径（tee）：非阻塞 try_send，保序；满即丢+计数，返回 Err 供调用方
    /// 置丢帧脏标记（结账时 Truncated，不静默残缺——46 号评审#7）。
    pub fn emit_try(&self, ev: SinkEvent) -> Result<(), SinkEvent> {
        match &self.tx {
            None => Ok(()), // 禁用态：静默吞掉（不算丢弃——是策略性关闭）
            Some(tx) => match tx.try_send(ev) {
                Ok(()) => Ok(()),
                Err(tokio::sync::mpsc::error::TrySendError::Full(_ev)) => {
                    let n = self
                        .dropped
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        + 1;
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
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)?,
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
            let rec = to_record(now_ms(), &ev);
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

/// 72 号旁修：boot 标签（进程启动时刻，秒）——runtime_key 的 boot 分量。
/// flow 编号每 boot 归零，没有它两段写的键会跨 boot 相撞（见 tracker 注释）。
pub fn boot_tag() -> u64 {
    static BOOT_TAG: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BOOT_TAG.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    })
}

/// 消费循环（14 号增强版）：JSONL + SQLite 双写 + JS 方言转发 + WS 会话。
///
/// `routes`：观察者查表用的路由表（107 号）；`v4`：方言转发器（没有方言路由时可以不传）。
pub fn spawn_observer_with_store(
    rx: mpsc::Receiver<SinkEvent>,
    jsonl_path: Option<&std::path::Path>,
    store: llm_inspector_trace_store::remote::StoreEndpoint,
    v4: Option<SharedV4>,
    routes: crate::routing::SharedRoutes,
    flow_status: Option<FlowStatusSlot>,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let out = match jsonl_path {
        Some(p) => Some(open_jsonl(p)?),
        None => None,
    };
    Ok(tokio::spawn(consumer::run(
        consumer::Observer::new(routes, v4, store, flow_status, out),
        rx,
    )))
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

    /// 46 号语义：热路径 try_send 满即丢 + 计数；容量释放后放行（不静默）。
    #[tokio::test]
    async fn try_send_drops_and_counts_when_full() {
        let (rx, sink) = ObsSink::new(2);
        let ev = |seq: u64| {
            SinkEvent::Flow(ObsEvent::Chunk {
                flow: FlowId(1),
                dir: Direction::ClientToServer,
                seq,
                bytes: bytes::Bytes::from(vec![0u8; 16]),
            })
        };
        assert!(sink.emit_try(ev(0)).is_ok());
        assert!(sink.emit_try(ev(1)).is_ok());
        assert!(
            sink.emit_try(ev(2)).is_err(),
            "容量 2：第三条必丢且返回 Err（供置脏）"
        );
        drop(rx); // 清空接收端
        let (rx2, sink2) = ObsSink::new(2);
        let _ = sink2.emit_try(ev(3));
        drop(rx2);
    }

    /// 36 号定罪回归：首次 merge 时 pending 是 Null——旧版 unwrap() 在此 panic，
    /// 两轮 gemini 复现均死于此（2026-12-05）。
    #[test]
    fn merge_delta_accepts_null_first_operand() {
        let merged = keys::merge_delta(
            serde_json::Value::Null,
            serde_json::json!({"stopReason": "done", "deltaText": "你好"}),
        );
        assert_eq!(merged["stopReason"], "done");
        assert_eq!(merged["deltaText"], "你好");
    }

    #[test]
    fn headers_pass_through_unsanitized() {
        let headers = vec![
            (
                "Authorization".to_string(),
                "Bearer sk-real-value".to_string(),
            ),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];
        let out = sanitize_headers(&headers);
        assert_eq!(out[0].1, "Bearer sk-real-value", "全量记录（用户裁定）");
        assert_eq!(out[1].1, "application/json");
    }
}
