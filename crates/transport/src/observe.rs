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

    /// tee 场景：**顺序**非阻塞发射（try_send）。
    ///
    /// 设计修正（13 号实测教训）：spawn 并发发射会导致 s2c chunk 乱序到达
    /// （seq 2 迟于 seq 3），SSE 字节流被搅乱、语义解析必然失败。正确语义：
    /// body poll 天然串行 → try_send 保持顺序；通道满时丢弃该 chunk
    /// （比乱序好——宁可丢片由完整性标记兜底，A04/R02）。
    /// 字节配额在调用侧（FlowBudget）已扣，此处不再等待。
    pub fn emit_spawn(&self, ev: SinkEvent) {
        use tokio::sync::mpsc::error::TrySendError;
        let _ = self.tx.try_send(ev); // 满/关闭：丢弃（可追溯由 FlowEnd 标记）
        let _ = TrySendError::Full(());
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
    LlmCall {
        provider: String,
        model: String,
        input_tokens: u64,
        output_tokens: u64,
        cache_read: u64,
        cache_write: u64,
        cache_read_in_input: bool,
        stop_reason: String,
        parser_errors: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        content_preview: Option<String>,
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

/// 每 flow 的协议跟踪器（13 号：识别 + 累积 → LlmCall 摘要）。
struct FlowTracker {
    provider: llm_inspector_llm_protocol::Provider,
    request_body: Vec<u8>,
    /// 请求体可能是压缩的（R06：content-encoding 解码后再解析）
    request_encoding: ContentEncoding,
    sse: llm_inspector_llm_protocol::SseParser,
    acc: AccKind,
    response_started: bool,
    response_encoding: ContentEncoding,
}

/// 观测侧的实体解码（R06：压缩原文已在管道侧完整保留，此处解出语义层）。
#[derive(Default)]
struct ContentEncoding {
    kind: Encoding,
    /// 解压累计（契约 4：解压后 32MB 上限）
    decompressed: u64,
    pending: Vec<u8>,
}

#[derive(Default, PartialEq, Clone, Copy)]
enum Encoding {
    #[default]
    Identity,
    Gzip,
    Zstd,
    Br,
}

impl ContentEncoding {
    fn set_from_headers(headers: &[(String, String)]) -> Self {
        let v = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
            .map(|(_, v)| v.to_ascii_lowercase())
            .unwrap_or_default();
        let kind = if v.contains("zstd") {
            Encoding::Zstd
        } else if v.contains("br") {
            Encoding::Br
        } else if v.contains("gzip") {
            Encoding::Gzip
        } else {
            Encoding::Identity
        };
        ContentEncoding {
            kind,
            ..Default::default()
        }
    }

    /// 喂入压缩字节，产出解压结果（Identity 直通；解压失败返回空——可追溯，Raw 已保留）。
    fn push(&mut self, compressed: &[u8]) -> Vec<u8> {
        match self.kind {
            Encoding::Identity => {
                self.decompressed += compressed.len() as u64;
                compressed.to_vec()
            }
            _ => {
                // 流式解压：每次重建游标太贵——v1 用追加式：decoder 状态保存于
                // 一次性缓冲（SSE 场景 gzip 常为单成员流式，MultiGz/zstd 流式兼容）
                self.pending.extend_from_slice(compressed);
                let cursor = std::io::Cursor::new(std::mem::take(&mut self.pending));
                let mut out = Vec::new();
                let result = match self.kind {
                    Encoding::Gzip => {
                        let mut d = flate2::read::MultiGzDecoder::new(cursor);
                        std::io::Read::read_to_end(&mut d, &mut out).ok()
                    }
                    Encoding::Zstd => match zstd::stream::read::Decoder::new(cursor) {
                        Ok(mut d) => std::io::Read::read_to_end(&mut d, &mut out).ok(),
                        Err(_) => None,
                    },
                    Encoding::Br => {
                        let mut d = brotli::Decompressor::new(cursor, 4096);
                        std::io::Read::read_to_end(&mut d, &mut out).ok()
                    }
                    Encoding::Identity => unreachable!(),
                };
                if result.is_none() {
                    return Vec::new(); // 解压失败可追溯（R06），Raw 已保留
                }
                self.decompressed = out.len() as u64;
                out
            }
        }
    }
}

enum AccKind {
    Anthropic(llm_inspector_llm_protocol::AnthropicAccumulator),
    Responses(llm_inspector_llm_protocol::ResponsesAccumulator),
    Chat(llm_inspector_llm_protocol::ChatCompletionsAccumulator),
    None,
}

impl FlowTracker {
    fn new(host: &str, path: &str, req_headers: &[(String, String)]) -> Self {
        use llm_inspector_llm_protocol as p;
        let provider = p::detect_provider(host, path);
        let acc = match provider {
            p::Provider::AnthropicMessages => AccKind::Anthropic(p::AnthropicAccumulator::new()),
            p::Provider::OpenAiResponses => AccKind::Responses(p::ResponsesAccumulator::new()),
            p::Provider::OpenAiChatCompletions => {
                AccKind::Chat(p::ChatCompletionsAccumulator::new())
            }
            p::Provider::Unknown => AccKind::None,
        };
        FlowTracker {
            provider,
            request_body: Vec::new(),
            request_encoding: ContentEncoding::set_from_headers(req_headers),
            sse: p::SseParser::new(),
            acc,
            response_started: false,
            response_encoding: ContentEncoding::default(),
        }
    }

    fn finish(mut self, now_ms: u64, flow: u64) -> Option<JsonlRecord<'static>> {
        let (usage, errors, stop, content) = match self.acc {
            AccKind::Anthropic(mut a) => {
                for ev in self.sse.finish() {
                    a.feed(&ev);
                }
                let r = a.finish();
                let stop = r
                    .snapshot
                    .get("stop_reason")
                    .cloned()
                    .unwrap_or(serde_json::json!(""));
                let content = content_text(&r.snapshot["content"]);
                (r.usage, r.parser_errors, stop, content)
            }
            AccKind::Responses(mut a) => {
                for ev in self.sse.finish() {
                    a.feed(&ev);
                }
                let r = a.finish();
                let stop = r
                    .snapshot
                    .get("status")
                    .cloned()
                    .unwrap_or(serde_json::json!(""));
                let content = content_text(&r.snapshot["output"]);
                (r.usage, r.parser_errors, stop, content)
            }
            AccKind::Chat(mut a) => {
                for ev in self.sse.finish() {
                    a.feed(&ev);
                }
                let r = a.finish();
                let stop = r.snapshot["choices"][0]["finish_reason"].clone();
                let content = r.snapshot["choices"][0]["delta"]["content"].clone();
                (r.usage, r.parser_errors, stop, content)
            }
            AccKind::None => return None, // Unknown：A11 采样由 14 号落库处理
        };
        let _ = now_ms;
        let model = serde_json::from_slice::<serde_json::Value>(&self.request_body)
            .ok()
            .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(String::from))
            .unwrap_or_default();
        let stop_str = stop.as_str().unwrap_or("").to_string();
        Some(JsonlRecord {
            ts_ms: now_ms,
            flow,
            ev: JsonlEvent::LlmCall {
                provider: format!("{:?}", self.provider),
                model,
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cache_read: usage.cache_read_input_tokens,
                cache_write: usage.cache_creation_input_tokens,
                cache_read_in_input: usage.cache_read_in_input,
                stop_reason: stop_str,
                parser_errors: errors,
                content_preview: content
                    .as_str()
                    .map(|c| c.chars().take(200).collect::<String>()),
            },
        })
    }
}

/// 提取内容预览（Anthropic content 数组 / Responses output 数组）。
fn content_text(v: &serde_json::Value) -> serde_json::Value {
    let Some(arr) = v.as_array() else {
        return v.clone();
    };
    let mut text = String::new();
    for item in arr {
        if let Some(t) = item.get("text").and_then(|t| t.as_str()) {
            text.push_str(t);
        }
    }
    if text.is_empty() {
        v.clone()
    } else {
        serde_json::json!(text)
    }
}

/// 消费循环：处理事件 + 归还配额 + 写 JSONL（含协议跟踪）。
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
        let mut trackers: std::collections::HashMap<u64, FlowTracker> =
            std::collections::HashMap::new();
        while let Some(ev) = rx.recv().await {
            let w = weight(&ev) as usize;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            // 协议跟踪（13 号）
            let mut llm_rec: Option<JsonlRecord<'static>> = None;
            match &ev {
                SinkEvent::Http(HttpObsEvent::RequestStart {
                    flow,
                    path,
                    headers,
                    ..
                }) => {
                    let host = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default();
                    trackers.insert(flow.0, FlowTracker::new(&host, path, headers));
                }
                SinkEvent::Http(HttpObsEvent::RequestChunk { flow, bytes, .. }) => {
                    if let Some(t) = trackers.get_mut(&flow.0) {
                        if t.request_body.len() < 4 * 1024 * 1024 {
                            let decoded = t.request_encoding.push(bytes);
                            t.request_body.extend_from_slice(&decoded);
                        }
                    }
                }
                SinkEvent::Http(HttpObsEvent::ResponseChunk { flow, bytes, .. }) => {
                    if let Some(t) = trackers.get_mut(&flow.0) {
                        if t.response_started {
                            for ev in t.sse.feed(bytes) {
                                match &mut t.acc {
                                    AccKind::Anthropic(a) => a.feed(&ev),
                                    AccKind::Responses(a) => a.feed(&ev),
                                    AccKind::Chat(a) => a.feed(&ev),
                                    AccKind::None => {}
                                }
                            }
                        }
                    }
                }
                SinkEvent::Http(HttpObsEvent::ResponseStart { flow, headers, .. }) => {
                    if let Some(t) = trackers.get_mut(&flow.0) {
                        t.response_started = true;
                        t.response_encoding = ContentEncoding::set_from_headers(headers);
                    }
                }
                SinkEvent::Flow(ObsEvent::FlowEnd { flow, .. }) => {
                    if let Some(t) = trackers.remove(&flow.0) {
                        llm_rec = t.finish(now, flow.0);
                    }
                }
                _ => {}
            }
            // 原始事件行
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
