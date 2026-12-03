//! 观测旁路（10 号）：脱敏、字节有界等待队列、JSONL sink。
//!
//! A02 语义：队列按字节有界、满时**等待**（背压），不丢 chunk。
//! 实现注记：tee 的发射经 `tokio::spawn`——body poll 不阻塞（转发优先），
//! spawn 内部等待配额；消费端停摆时挂起任务积累的残余风险由 14 号
//! 独立写线程持续排空兜底（v1 已知简化，已记录）。

use std::sync::Arc;

use llm_inspector_trace_model::{HttpObsEvent, ObsEvent};
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;

/// R09 脱敏清单（大小写不敏感；重复 Header 全处理）。
const REDACT_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "cookie",
    "set-cookie",
];

pub fn sanitize_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| {
            let redact = REDACT_HEADERS.iter().any(|r| k.eq_ignore_ascii_case(r));
            (
                k.clone(),
                if redact {
                    "[REDACTED]".to_string()
                } else {
                    v.clone()
                },
            )
        })
        .collect()
}

/// 汇事件：流级 + HTTP 语义级共用一条通道与一份字节配额。
#[derive(Debug, Clone)]
pub enum SinkEvent {
    Flow(ObsEvent),
    Http(HttpObsEvent),
}

fn weight(ev: &SinkEvent) -> u32 {
    let bytes = match ev {
        SinkEvent::Flow(ObsEvent::Chunk { bytes, .. }) => bytes.len() as u32,
        SinkEvent::Flow(_) => 64,
        SinkEvent::Http(HttpObsEvent::RequestChunk { bytes, .. })
        | SinkEvent::Http(HttpObsEvent::ResponseChunk { bytes, .. }) => bytes.len() as u32,
        SinkEvent::Http(HttpObsEvent::WsFrame { payload, .. }) => payload.len() as u32,
        SinkEvent::Http(_) => 256,
    };
    bytes.max(1)
}

/// 观测事件汇：字节有界、满时等待（A02）。
#[derive(Clone)]
pub struct ObsSink {
    tx: mpsc::Sender<SinkEvent>,
    budget: Arc<Semaphore>,
}

pub const DEFAULT_BUDGET_BYTES: usize = 64 * 1024 * 1024;

impl ObsSink {
    pub fn new(
        capacity_events: usize,
        budget_bytes: usize,
    ) -> (mpsc::Receiver<SinkEvent>, Arc<Semaphore>, Self) {
        let (tx, rx) = mpsc::channel(capacity_events.max(1));
        let budget = Arc::new(Semaphore::new(budget_bytes));
        (rx, Arc::clone(&budget), ObsSink { tx, budget })
    }

    /// 发射（等待配额——A02 满时背压；消费端归还配额）。
    pub async fn emit(&self, ev: SinkEvent) {
        let w = weight(&ev) as usize;
        if let Ok(_permit) = self.budget.acquire_many(w as u32).await {
            if self.tx.send(ev).await.is_err() {
                self.budget.add_permits(w); // 消费端消亡：归还，事件放弃
            }
        }
    }

    /// tee 场景：不阻塞 poll，spawn 内等待配额。
    pub fn emit_spawn(&self, ev: SinkEvent) {
        let sink = self.clone();
        tokio::spawn(async move {
            sink.emit(ev).await;
        });
    }
}

// ---------- JSONL sink（14 号由 SQLite 写线程替代）----------

#[derive(Serialize)]
struct JsonlRecord<'a> {
    ts_ms: u64,
    flow: u64,
    #[serde(flatten)]
    ev: JsonlEvent<'a>,
}

#[derive(Serialize)]
enum JsonlEvent<'a> {
    FlowStart {
        pid: Option<u32>,
        process: Option<&'a str>,
        destination: &'a str,
    },
    Chunk {
        dir: &'static str,
        seq: u64,
        size: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
    },
    FlowEnd {
        end_reason: String,
        completeness: String,
    },
    RequestStart {
        method: &'a str,
        path: &'a str,
        scheme: &'a str,
        headers: &'a [(String, String)],
    },
    ResponseStart {
        status: u16,
        headers: &'a [(String, String)],
    },
    WsFrame {
        dir: &'static str,
        opcode: u8,
        seq: u64,
        size: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
    },
}

const PREVIEW_MAX: usize = 256;

fn preview(bytes: &[u8]) -> Option<String> {
    let head = &bytes[..bytes.len().min(PREVIEW_MAX)];
    if head.iter().any(|b| *b < 0x09) {
        return None; // 二进制内容不做预览
    }
    Some(String::from_utf8_lossy(head).into_owned())
}

/// 消费循环：处理事件 + 归还配额 + 写 JSONL。
pub fn spawn_observer(
    mut rx: mpsc::Receiver<SinkEvent>,
    budget: Arc<Semaphore>,
    jsonl_path: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let mut out = match jsonl_path {
        Some(p) => {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
            Some(std::fs::File::create(p)?)
        }
        None => None,
    };
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            let w = weight(&ev) as usize;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let rec = to_record(now, &ev);
            if let (Some(f), Some(rec)) = (out.as_mut(), rec) {
                use std::io::Write;
                if let Ok(line) = serde_json::to_string(&rec) {
                    let _ = writeln!(f, "{line}");
                }
            }
            budget.add_permits(w);
        }
    });
    Ok(())
}

fn to_record<'a>(ts: u64, ev: &'a SinkEvent) -> Option<JsonlRecord<'a>> {
    let (flow, ev) = match ev {
        SinkEvent::Flow(ObsEvent::FlowStart { flow }) => (
            flow.flow.0,
            JsonlEvent::FlowStart {
                pid: flow.pid,
                process: flow.process_name.as_deref(),
                destination: &flow.destination,
            },
        ),
        SinkEvent::Flow(ObsEvent::Chunk {
            flow,
            dir,
            seq,
            bytes,
        }) => (
            flow.0,
            JsonlEvent::Chunk {
                dir: match dir {
                    llm_inspector_trace_model::Direction::ClientToServer => "c2s",
                    llm_inspector_trace_model::Direction::ServerToClient => "s2c",
                },
                seq: *seq,
                size: bytes.len(),
                preview: preview(bytes),
            },
        ),
        SinkEvent::Flow(ObsEvent::FlowEnd { flow, record }) => (
            flow.0,
            JsonlEvent::FlowEnd {
                end_reason: format!("{:?}", record.end_reason),
                completeness: format!("{:?}", record.completeness),
            },
        ),
        SinkEvent::Http(HttpObsEvent::RequestStart {
            flow,
            method,
            path,
            headers,
            scheme,
        }) => (
            flow.0,
            JsonlEvent::RequestStart {
                method,
                path,
                scheme,
                headers,
            },
        ),
        SinkEvent::Http(HttpObsEvent::ResponseStart {
            flow,
            status,
            headers,
        }) => (
            flow.0,
            JsonlEvent::ResponseStart {
                status: *status,
                headers,
            },
        ),
        SinkEvent::Http(HttpObsEvent::RequestChunk { flow, seq, bytes }) => (
            flow.0,
            JsonlEvent::Chunk {
                dir: "c2s",
                seq: *seq,
                size: bytes.len(),
                preview: preview(bytes),
            },
        ),
        SinkEvent::Http(HttpObsEvent::ResponseChunk { flow, seq, bytes }) => (
            flow.0,
            JsonlEvent::Chunk {
                dir: "s2c",
                seq: *seq,
                size: bytes.len(),
                preview: preview(bytes),
            },
        ),
        SinkEvent::Http(HttpObsEvent::WsFrame {
            flow,
            dir,
            opcode,
            seq,
            payload,
        }) => (
            flow.0,
            JsonlEvent::WsFrame {
                dir: match dir {
                    llm_inspector_trace_model::Direction::ClientToServer => "c2s",
                    llm_inspector_trace_model::Direction::ServerToClient => "s2c",
                },
                opcode: *opcode,
                seq: *seq,
                size: payload.len(),
                preview: preview(payload),
            },
        ),
    };
    Some(JsonlRecord {
        ts_ms: ts,
        flow,
        ev,
    })
}

// ---------- 单 flow 预算（契约 4：超出标 Truncated）----------

pub struct FlowBudget {
    pub max: u64,
    used: std::sync::atomic::AtomicU64,
}

impl FlowBudget {
    pub fn new(max: u64) -> Self {
        FlowBudget {
            max,
            used: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// 记录并返回是否仍在预算内。
    pub fn charge(&self, n: u64) -> bool {
        let used = self.used.fetch_add(n, std::sync::atomic::Ordering::Relaxed) + n;
        used <= self.max
    }

    pub fn exceeded(&self) -> bool {
        self.used.load(std::sync::atomic::Ordering::Relaxed) > self.max
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm_inspector_trace_model::{Direction, FlowId};

    #[test]
    fn sanitize_covers_r09_list_case_insensitive() {
        let headers = vec![
            ("Authorization".into(), "Bearer sk-1".into()),
            ("X-API-Key".into(), "k2".into()),
            ("x-api-key".into(), "k3".into()),
            ("Content-Type".into(), "application/json".into()),
        ];
        let out = sanitize_headers(&headers);
        assert_eq!(out[0].1, "[REDACTED]");
        assert_eq!(out[1].1, "[REDACTED]");
        assert_eq!(out[2].1, "[REDACTED]");
        assert_eq!(out[3].1, "application/json");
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
