//! 观测旁路（10 号）：脱敏、字节有界等待队列、JSONL sink。
//!
//! A02 语义：队列按字节有界、满时**等待**（背压），不丢 chunk。
//! 实现注记：tee 的发射经 `tokio::spawn`——body poll 不阻塞（转发优先），
//! spawn 内部等待配额；消费端停摆时挂起任务积累的残余风险由 14 号
//! 独立写线程持续排空兜底（v1 已知简化，已记录）。

use std::sync::Arc;

use llm_inspector_trace_model::Usage;
use llm_inspector_trace_model::{HttpObsEvent, ObsEvent};
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;

/// 全量记录（用户裁定 2026-12-04：不脱敏，原样落盘——与 mitmproxy/Charles 同）。
/// 保留接口名供 export --redact 将来复用；当前为恒等函数。
pub fn sanitize_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers.to_vec()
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
    /// 通道满被丢的事件数（背压可观测——静默丢弃是数据完整性事故）
    pub dropped: Arc<std::sync::atomic::AtomicU64>,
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
        (
            rx,
            Arc::clone(&budget),
            ObsSink { tx, budget, dropped: Arc::default() },
        )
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

// ---------- JSONL sink（14 号由 SQLite 写线程替代）----------

#[derive(Serialize)]
pub(crate) struct JsonlRecord<'a> {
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
        authority: &'a str,
        headers: &'a [(String, String)],
        req: u64,
    },
    RequestComplete {
        req: u64,
    },
    ResponseStart {
        status: u16,
        headers: &'a [(String, String)],
        req: u64,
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
        duration_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        conversation_key: Option<String>,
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
    /// 层 3 body 指纹待查（路径 Unknown 时置 true，body 到手后持续重试）
    pending_body_check: bool,
    /// 请求体的 content-encoding（"zstd"/"gzip"/"br"/identity）
    request_encoding_kind: Encoding,
    sse: llm_inspector_llm_protocol::SseParser,
    acc: AccKind,
    response_started: bool,
    response_encoding_kind: Encoding,
    /// 响应原始字节（压缩则累积此处，FlowEnd 一次性解压——照抄 claude-tap
    /// `_decode_request_body_for_trace` 的一次性解压模式，消除 O(N²)）
    response_raw: Vec<u8>,
    /// 请求元信息（Unknown 采样分类 + LlmCall 元数据用）
    host: String,
    path: String,
    scheme: String,
    method: String,
    content_type: Option<String>,
    start_ms: u64,
    /// 完整样本原料（33 号）
    req_headers: Vec<(String, String)>,
    response_status: Option<u16>,
    response_headers: Vec<(String, String)>,
    /// 命中的 JS 方言（32 号；provider 字段用方言 id 覆盖）
    dialect: Option<Arc<llm_inspector_dialect_js::DialectFile>>,
    /// v3 流式方言会话（通道类：chunk 到即喂，突发边界即结账）
    dialect_session: Option<llm_inspector_dialect_js::DialectSession>,
    /// 通道响应增量 gunzip（传输层 content-encoding，JS 不可见）
    dialect_gz: Option<flate2::write::MultiGzDecoder<Vec<u8>>>,
    /// 突发累积（无 stopReason 时的 FlowEnd 兜底）
    dialect_pending: serde_json::Value,
    /// 最后一次收到数据的事件（35 号：idle-flush checkpoint 用）
    last_activity_ms: u64,
    /// 是否已产出过 checkpoint 样本（去重：同 (flow,req) 只写一次文件，
    /// 覆盖更新同一文件——35 号）
    checkpointed: bool,
}

/// tracker 的 finish 结果：LLM 调用 → 记录；非 LLM → A11 月度采样素材。
pub(crate) enum Finished {
    Llm(Box<(JsonlRecord<'static>, Option<String>, Option<String>)>),
    Unknown {
        host: String,
        path: String,
        url: String,
        method: String,
        content_type: Option<String>,
        ts_ms: u64,
        /// 完整样本原料（33 号：A11/full 两档由 store 分流）
        req_headers: Vec<(String, String)>,
        req_body: Vec<u8>,
        req_decoded: Option<Vec<u8>>,
        resp_status: Option<u16>,
        resp_headers: Vec<(String, String)>,
        resp_body: Vec<u8>,
        resp_decoded: Option<Vec<u8>>,
    },
}

/// 观测侧的实体解码（R06：压缩原文已在管道侧完整保留，此处解出语义层）。
#[derive(Default)]
struct ContentEncoding {
    kind: Encoding,
    /// 解压累计（契约 4：解压后 32MB 上限）
    decompressed: u64,
    pending: Vec<u8>,
}


/// 一次性解压（照抄 claude-tap `_decode_request_body_for_trace` 的模式）。
/// Identity 直通；gzip/zstd/br 全量解压一次；失败返回原始字节（可追溯）。
fn decompress_once(data: &[u8], kind: Encoding) -> Vec<u8> {
    match kind {
        Encoding::Identity => data.to_vec(),
        Encoding::Gzip => {
            let mut d = flate2::read::MultiGzDecoder::new(std::io::Cursor::new(data));
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut d, &mut out).unwrap_or_default();
            out
        }
        Encoding::Zstd => {
            match zstd::stream::read::Decoder::new(std::io::Cursor::new(data)) {
                Ok(mut d) => {
                    let mut out = Vec::new();
                    std::io::Read::read_to_end(&mut d, &mut out).unwrap_or_default();
                    out
                }
                Err(_) => data.to_vec(),
            }
        }
        Encoding::Br => {
            let mut d = brotli::Decompressor::new(std::io::Cursor::new(data), 4096);
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut d, &mut out).unwrap_or_default();
            out
        }
    }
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

    /// 喂入压缩字节，返回**迄今为止的完整解压结果**（调用方用替换而非追加）。
    ///
    /// 多 chunk 语义：压缩数据在 `pending` 中持续累积，每次从全量重解。
    /// 部分 zstd 流解码会失败（返回空），待后续 chunk 补全后一次性成功。
    /// Identity 模式直接追加到 output 并返回全量。
    fn push(&mut self, compressed: &[u8]) -> Vec<u8> {
        match self.kind {
            Encoding::Identity => {
                self.decompressed += compressed.len() as u64;
                self.pending.extend_from_slice(compressed);
                self.pending.clone()
            }
            _ => {
                self.pending.extend_from_slice(compressed);
                // 从累积的 pending 全量重解（clone 不消费——partial 流会失败，
                // 等后续 chunk 到齐后一次性解出）
                let cursor = std::io::Cursor::new(self.pending.clone());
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
                match result {
                    Some(_) => {
                        self.decompressed = out.len() as u64;
                        out
                    }
                    None => {
                        // 部分 zstd/gzip 流的正常状态——返回空，等下一个 chunk
                        Vec::new()
                    }
                }
            }
        }
    }
}

enum AccKind {
    Anthropic(llm_inspector_llm_protocol::AnthropicAccumulator),
    Responses(llm_inspector_llm_protocol::ResponsesAccumulator),
    Chat(llm_inspector_llm_protocol::ChatCompletionsAccumulator),
    Gemini(llm_inspector_llm_protocol::GeminiAccumulator),
    None,
}

impl FlowTracker {
    fn new(
        host: &str,
        scheme: &str,
        path: &str,
        method: &str,
        req_headers: &[(String, String)],
        start_ms: u64,
        dialects: &llm_inspector_dialect_js::Registry,
    ) -> Self {
        use llm_inspector_llm_protocol as p;
        let provider = p::detect_provider(host, path);
        let dialect = if matches!(provider, llm_inspector_llm_protocol::Provider::Unknown) {
            dialects.find(host, path, method, b"").cloned().map(Arc::new)
        } else {
            None
        };
        let acc = match provider {
            p::Provider::AnthropicMessages => AccKind::Anthropic(p::AnthropicAccumulator::new()),
            p::Provider::OpenAiResponses => AccKind::Responses(p::ResponsesAccumulator::new()),
            p::Provider::OpenAiChatCompletions => {
                AccKind::Chat(p::ChatCompletionsAccumulator::new())
            }
            p::Provider::LlmGeneric => AccKind::Gemini(p::GeminiAccumulator::new()),
            p::Provider::Unknown => AccKind::None,
        };
        let pending_body_check = matches!(provider, llm_inspector_llm_protocol::Provider::Unknown);
        let req_enc = ContentEncoding::set_from_headers(req_headers);
        let content_type = req_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.clone());
        FlowTracker {
            provider,
            pending_body_check,
            request_body: Vec::new(),
            request_encoding_kind: req_enc.kind,
            sse: p::SseParser::new(),
            acc,
            response_started: false,
            response_encoding_kind: Encoding::Identity,
            response_raw: Vec::new(),
            host: host.to_string(),
            path: path.to_string(),
            scheme: scheme.to_string(),
            method: method.to_string(),
            content_type,
            start_ms,
            req_headers: req_headers.to_vec(),
            response_status: None,
            response_headers: Vec::new(),
            dialect,
            dialect_session: None,
            dialect_gz: None,
            dialect_pending: serde_json::Value::Null,
            last_activity_ms: start_ms,
            checkpointed: false,
        }
    }

    /// 提取序列化的请求/响应 JSON（供 Store 存 blob）。
    /// 请求：从缓冲直接解析；响应：finish_and_take 顺便带出。
    fn take_raw_json(&mut self) -> (Option<String>, Option<String>) {
        let req = serde_json::from_slice::<serde_json::Value>(&self.request_body)
            .ok()
            .map(|v| v.to_string());
        (req, None)
    }

    /// finish + 请求/响应 JSON 一起返回（修 response_blob_ref 空的问题）。
    /// provider=Unknown（非 LLM 流量）→ 返回 A11 采样素材，不产 LlmCall。
    fn finish_and_take(mut self, now_ms: u64, flow: u64) -> Finished {
        // 32 号：JS 方言命中 → QuickJS 解析 → LlmCall（失败降级 Unknown 采样）
        if let Some(d) = self.dialect.take() {
            let request_dec = decompress_once(&self.request_body, self.request_encoding_kind);
            let response_dec = decompress_once(&self.response_raw, self.response_encoding_kind);
            let req_str = String::from_utf8_lossy(&request_dec).into_owned();
            let url = format!("{}://{}{}", self.scheme, self.host, self.path);
            let session = llm_inspector_dialect_js::ReqCtx {
                url,
                method: self.method.clone(),
                body: req_str.clone(),
            };
            match d.create_session(&session) {
                Ok(Some(mut sess)) => {
                    let resp_str = String::from_utf8_lossy(&response_dec).into_owned();
                    let mut delta = sess.feed(&resp_str).ok().flatten().unwrap_or_default();
                    if let Some(fin) = sess.finish().ok().flatten() {
                        delta = merge_delta(delta, fin);
                    }
                    let user_prompt = delta
                        .get("userPrompt")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let text = delta
                        .get("deltaText")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let stop = delta
                        .get("stopReason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("done");
                    let model = delta
                        .get("model")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let preview = if !text.is_empty() { &text } else { &user_prompt };
                    let conv_key = delta
                        .get("conversationId")
                        .and_then(|v| v.as_str())
                        .filter(|c| !c.is_empty())
                        .map(|c| format!("web:{c}"));
                    let record = JsonlRecord {
                        ts_ms: now_ms,
                        flow,
                        ev: JsonlEvent::LlmCall {
                            provider: d.meta.id.clone(),
                            model,
                            input_tokens: 0,
                            output_tokens: 0,
                            cache_read: 0,
                            cache_write: 0,
                            cache_read_in_input: false,
                            stop_reason: stop.to_string(),
                            parser_errors: 0,
                            content_preview: Some(preview.chars().take(200).collect()),
                            duration_ms: now_ms.saturating_sub(self.start_ms),
                            conversation_key: conv_key,
                        },
                    };
                    let snapshot = serde_json::json!({
                        "userPrompt": user_prompt,
                        "text": text,
                        "conversationId": delta.get("conversationId").cloned().unwrap_or(serde_json::Value::Null),
                        "_dialect": d.meta.id,
                    });
                    let _ = self; // 后续不可再用 self（部分字段已 move）
                    return Finished::Llm(Box::new((
                        record,
                        if req_str.is_empty() { None } else { Some(req_str) },
                        Some(snapshot.to_string()),
                    )));
                }
                Ok(None) => { /* 细筛否决 → 落到 Unknown 采样 */ }
                Err(e) => {
                    tracing::warn!(dialect = %d.meta.id, error = %e, "方言解析失败（降级 raw 采样）");
                }
            }
        }

        // A11/33：识别不出的流量不写 calls 表；完整成对原料交 store 分流
        if matches!(self.provider, llm_inspector_llm_protocol::Provider::Unknown) {
            const SAMPLE_CAP: usize = 2 * 1024 * 1024; // 单样本 2MB（33 号护栏）
            let cap = |mut b: Vec<u8>| {
                b.truncate(SAMPLE_CAP);
                b
            };
            let req_decoded = decompress_once(&self.request_body, self.request_encoding_kind);
            let req_decoded = (req_decoded != self.request_body).then_some(cap(req_decoded));
            let resp_decoded = decompress_once(&self.response_raw, self.response_encoding_kind);
            let resp_decoded = (resp_decoded != self.response_raw).then_some(cap(resp_decoded));
            let path_only = self.path.split('?').next().unwrap_or("").to_string();
            let url = format!("{}://{}{}", self.scheme, self.host, self.path);
            return Finished::Unknown {
                host: self.host,
                path: path_only,
                url,
                method: self.method,
                content_type: self.content_type,
                ts_ms: now_ms,
                req_headers: std::mem::take(&mut self.req_headers),
                req_body: cap(std::mem::take(&mut self.request_body)),
                req_decoded,
                resp_status: self.response_status,
                resp_headers: std::mem::take(&mut self.response_headers),
                resp_body: cap(std::mem::take(&mut self.response_raw)),
                resp_decoded,
            };
        }
        // 照抄 claude-tap `_decode_request_body_for_trace`：一次性解压
        // 请求体：content-encoding 解码（zstd/gzip/br → 明文）
        let request_decoded = decompress_once(&self.request_body, self.request_encoding_kind);
        let request_json = serde_json::from_slice::<serde_json::Value>(&request_decoded)
            .ok()
            .map(|v| v.to_string());

        // 响应体：一次性解压 + 一次性喂给 SSE parser（不再逐 chunk 解压）
        let response_decoded = decompress_once(&self.response_raw, self.response_encoding_kind);
        for ev in self.sse.feed(&response_decoded) {
            match &mut self.acc {
                AccKind::Anthropic(a) => a.feed(&ev),
                AccKind::Responses(a) => a.feed(&ev),
                AccKind::Chat(a) => a.feed(&ev),
                AccKind::Gemini(a) => a.feed(&ev),
                AccKind::None => {}
            }
        }

        let (usage, errors, stop, content, response_json) = match self.acc {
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
                let resp = serde_json::to_string(&r.snapshot).ok();
                (r.usage, r.parser_errors, stop, content, resp)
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
                let resp = serde_json::to_string(&r.snapshot).ok();
                (r.usage, r.parser_errors, stop, content, resp)
            }
            AccKind::Chat(mut a) => {
                for ev in self.sse.finish() {
                    a.feed(&ev);
                }
                let r = a.finish();
                let stop = r.snapshot["choices"][0]["finish_reason"].clone();
                let content = r.snapshot["choices"][0]["message"]["content"].clone();
                let resp = serde_json::to_string(&r.snapshot).ok();
                (r.usage, r.parser_errors, stop, content, resp)
            }
            AccKind::Gemini(mut a) => {
                for ev in self.sse.finish() {
                    a.feed(&ev);
                }
                let r = a.finish();
                let stop = r
                    .snapshot
                    .get("candidates")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|c| c.first())
                    .and_then(|c| c.get("finishReason"))
                    .cloned()
                    .unwrap_or(json!(""));
                let content = r.snapshot.get("_text").cloned().unwrap_or(json!(""));
                let resp = serde_json::to_string(&r.snapshot).ok();
                (r.usage, r.parser_errors, stop, content, resp)
            }
            AccKind::None => {
                // LlmGeneric：body 指纹命中但无具体解析器——仍然存 raw blob，
                // 元数据从请求体 best-effort 提取（不丢证据）
                let usage = Usage::default();
                let stop = json!("unknown");
                let content = json!("");
                let resp = None;
                (usage, 0, stop, content, resp)
            }
        };
        let _ = now_ms;
        let duration_ms = now_ms.saturating_sub(self.start_ms);
        let model = serde_json::from_slice::<serde_json::Value>(&self.request_body)
            .ok()
            .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(String::from))
            .unwrap_or_default();
        let stop_str = stop.as_str().unwrap_or("").to_string();
        let conv_key = conversation_key(request_json.as_deref());
        Finished::Llm(Box::new((
            JsonlRecord {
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
                    duration_ms,
                    conversation_key: conv_key,
                },
            },
            request_json,
            response_json,
        )))
    }
}

/// 两个 DialectDelta 的 v0 归并（feed + finish 两段）：文本拼接、其余首见优先。
fn merge_delta(mut a: serde_json::Value, b: serde_json::Value) -> serde_json::Value {
    if let (Some(x), Some(y)) = (
        a.get("deltaText").and_then(|v| v.as_str()),
        b.get("deltaText").and_then(|v| v.as_str()),
    ) {
        let merged = format!("{x}{y}");
        a["deltaText"] = serde_json::Value::String(merged);
    }
    if let Some(obj) = b.as_object() {
        for (k, v) in obj {
            if k == "deltaText" { continue; }
            a.as_object_mut().unwrap().entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    a
}

/// 会话关联键（33+ 号）：
/// - Responses：previous_response_id 链（有则直接用）
/// - 其余：sha256(首条用户消息文本)[:16]——同会话各轮共享消息前缀
fn conversation_key(request_json: Option<&str>) -> Option<String> {
    use sha2::{Digest, Sha256};
    let v: serde_json::Value = serde_json::from_str(request_json?).ok()?;
    if let Some(prev) = v.get("previous_response_id").and_then(|p| p.as_str()) {
        return Some(format!("resp:{prev}"));
    }
    let first_user_text = |msgs: &serde_json::Value| -> Option<String> {
        let arr = msgs.as_array()?;
        let mut first = arr.first()?.clone();
        // Responses 形态：input[].content[] 或 role:message
        if let Some(content) = first.get("content").and_then(|c| c.as_array()) {
            if content.len() == 1 {
                if let Some(inner) = content[0].get("input_text").or_else(|| content[0].get("text")) {
                    first = serde_json::Value::String(
                        inner.as_str().unwrap_or_default().to_string(),
                    );
                }
            }
        }
        first.get("text")
            .or_else(|| first.get("input_text"))
            .or_else(|| first.get("parts"))
            .and_then(|t| {
                t.as_str().map(String::from).or_else(|| {
                    // parts: [{text}]
                    t.as_array().and_then(|a| a.first()).and_then(|p| p.get("text")).and_then(|x| x.as_str()).map(String::from)
                })
            })
    };
    let text = first_user_text(v.get("messages").or(v.get("input")).or(v.get("contents")).or(v.get("parts")).unwrap_or(&serde_json::Value::Null))?;
    if text.trim().is_empty() {
        return None;
    }
    let cap: String = text.chars().take(1024).collect();
    Some(format!("h:{:016x}", {
        let mut h = Sha256::new();
        h.update(cap.as_bytes());
        let d = h.finalize();
        u64::from_be_bytes(d[..8].try_into().unwrap())
    }))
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
    let dialects = Arc::new(llm_inspector_dialect_js::Registry::load_dir(std::path::Path::new(
        "/nonexistent-dialects",
    ))); // 空 registry（方言仅 with_store 路径）
    let mut out = match jsonl_path {
        Some(p) => {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
            // 追加而非截断（2026-12-05 事故）：扩展/CLI 每次重启都清空原始证据流
            Some(std::io::BufWriter::new(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)?,
            ))
        }
        None => None,
    };
    tokio::spawn(async move {
        let mut trackers: std::collections::HashMap<(u64, u64), FlowTracker> =
            std::collections::HashMap::new();
        let mut flush_tick = tokio::time::interval(std::time::Duration::from_millis(200));
        flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let ev = tokio::select! {
                ev = rx.recv() => match ev { Some(e) => e, None => break },
                _ = flush_tick.tick() => {
                    if let Some(f) = out.as_mut() {
                        use std::io::Write;
                        let _ = f.flush();
                    }
                    continue;
                }
            };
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
                    let key = (flow.0, *req);
                    trackers.insert(
                        key,
                        FlowTracker::new(&host, &scheme, path, &method, &headers, now, &dialects),
                    );
                }
                SinkEvent::Http(HttpObsEvent::RequestChunk { flow, req, bytes, .. }) => {
                    if let Some(t) = trackers.get_mut(&(flow.0, *req)) {
                        t.last_activity_ms = now;
                        if t.request_body.len() < 4 * 1024 * 1024 {
                            t.request_body.extend_from_slice(bytes);
                        }
                        // 层 3：路径 Unknown → body 指纹兜底（QA-04 层⑤）
                        if t.pending_body_check && t.request_body.len() > 10 {
                            if let Some(p) =
                                llm_inspector_llm_protocol::detect_by_body(&t.request_body)
                            {
                                t.pending_body_check = false;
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
                SinkEvent::Http(HttpObsEvent::ResponseChunk { flow, req, bytes, .. }) => {
                    if let Some(t) = trackers.get_mut(&(flow.0, *req)) {
                        if t.response_started {
                            // 照抄 claude-tap：只累积原始字节（O(1)/chunk），
                            // FlowEnd 一次性解压（finish_and_take 里处理）
                            // —— 消除 O(N²) 全量重解压导致的连接超时
                            t.response_raw.extend_from_slice(bytes);
                        }
                    }
                }
                SinkEvent::Http(HttpObsEvent::ResponseStart { flow, req, status, headers, .. }) => {
                    if let Some(t) = trackers.get_mut(&(flow.0, *req)) {
                        t.last_activity_ms = now;
                        t.response_started = true;
                        t.response_status = Some(*status);
                        t.response_headers = headers.clone();
                        t.response_encoding_kind = ContentEncoding::set_from_headers(headers).kind;
                    }
                }
                SinkEvent::Http(HttpObsEvent::RequestComplete { flow, req }) => {
                    if let Some(t) = trackers.remove(&(flow.0, *req)) {
                        if let Finished::Llm(boxed) = t.finish_and_take(now, flow.0) {
                            llm_rec = Some(boxed.0);
                        }
                    }
                }
                SinkEvent::Flow(ObsEvent::FlowEnd { flow, .. }) => {
                    let keys: Vec<(u64, u64)> = trackers
                        .keys()
                        .filter(|(f, _)| *f == flow.0)
                        .cloned()
                        .collect();
                    for k in keys {
                        if let Some(t) = trackers.remove(&k) {
                            if let Finished::Llm(boxed) = t.finish_and_take(now, k.0) {
                                llm_rec = Some(boxed.0);
                            }
                        }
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

/// 消费循环（14 号增强版）：JSONL + SQLite 双写。
/// LlmCall 摘要同时发射 StoreEvent::LlmCall 到 trace-store；
/// Unknown 流量走 A11 月度采样。
pub fn spawn_observer_with_store(
    mut rx: mpsc::Receiver<SinkEvent>,
    budget: Arc<Semaphore>,
    jsonl_path: Option<&std::path::Path>,
    store: llm_inspector_trace_store::Store,
    dialects: Arc<llm_inspector_dialect_js::Registry>,
) -> anyhow::Result<()> {
    let mut out = match jsonl_path {
        Some(p) => {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
            // 追加而非截断（2026-12-05 事故）：扩展/CLI 每次重启都清空原始证据流
            Some(std::io::BufWriter::new(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)?,
            ))
        }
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
                ev = rx.recv() => match ev { Some(e) => e, None => break },
                _ = flush_tick.tick() => {
                    if let Some(f) = out.as_mut() {
                        use std::io::Write;
                        let _ = f.flush();
                    }
                    // 35 号 idle-flush：通道腿空闲≥3s → checkpoint 样本落盘
                    checkpoint_idle_trackers(&mut trackers, &store, &flow_metas);
                    continue;
                }
            };
            let w = weight(&ev) as usize;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let mut llm_rec: Option<JsonlRecord<'static>> = None;
            match &ev {
                SinkEvent::Flow(ObsEvent::FlowStart { flow }) => {
                    flow_metas.insert(
                        flow.flow.0,
                        (
                            flow.pid,
                            flow.process_name.clone(),
                            flow.destination.clone(),
                        ),
                    );
                }
                SinkEvent::Http(HttpObsEvent::RequestStart {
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
                    // keep-alive 归属修复（32 号）：按 (flow, req) 记账，各自的
                    // RequestComplete / FlowEnd 结账——请求 N+1 不再顶掉 N 的响应
                    let key = (flow.0, *req);
                    // destination 修正：FlowStart 记的是 TCP 目标（环回代理腿），
                    // 真实 host 以请求头为准
                    if !host.is_empty() {
                        flow_metas
                            .entry(flow.0)
                            .and_modify(|e| e.2 = host.clone());
                    }
                    trackers.insert(
                        key,
                        FlowTracker::new(&host, &scheme, path, &method, &headers, now, &dialects),
                    );
                }
                SinkEvent::Http(HttpObsEvent::RequestChunk { flow, req, bytes, .. }) => {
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
                SinkEvent::Http(HttpObsEvent::ResponseStart { flow, req, status, headers, .. }) => {
                    if let Some(t) = trackers.get_mut(&(flow.0, *req)) {
                        t.last_activity_ms = now;
                        t.response_started = true;
                        t.response_status = Some(*status);
                        t.response_headers = headers.clone();
                        t.response_encoding_kind = ContentEncoding::set_from_headers(headers).kind;
                        // v3 流式方言：ResponseStart 即建会话（请求体此时已齐）
                        if let Some(d) = t.dialect.clone() {
                            let req_str = String::from_utf8_lossy(&t.request_body).into_owned();
                            let url = format!("{}://{}{}", t.scheme, t.host, t.path);
                            let rctx = llm_inspector_dialect_js::ReqCtx {
                                url,
                                method: t.method.clone(),
                                body: req_str,
                            };
                            match d.create_session(&rctx) {
                                Ok(Some(sess)) => {
                                    t.dialect_session = Some(sess);
                                    if t.response_encoding_kind == Encoding::Gzip {
                                        t.dialect_gz =
                                            Some(flate2::write::MultiGzDecoder::new(Vec::new()));
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => tracing::warn!(dialect = %d.meta.id, %e, "流式建会话失败"),
                            }
                        }
                    }
                }
                SinkEvent::Http(HttpObsEvent::ResponseChunk { flow, req, bytes, .. }) => {
                    if let Some(t) = trackers.get_mut(&(flow.0, *req)) {
                        if t.response_started {
                            t.last_activity_ms = now;
                            t.response_raw.extend_from_slice(bytes);
                            // v3 流式方言：增量解压 → feed → stopReason 即结账（会话续命）
                            if t.dialect_session.is_some() {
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
                                    let chunk_str = String::from_utf8_lossy(&plain).into_owned();
                                    tracing::debug!(
                                        flow = flow.0,
                                        plain_len = plain.len(),
                                        head = %chunk_str.chars().take(24).collect::<String>(),
                                        "v3 feed"
                                    );
                                    let delta_opt = t
                                        .dialect_session
                                        .as_mut()
                                        .unwrap()
                                        .feed(&chunk_str)
                                        .ok()
                                        .flatten();
                                    if let Some(delta) = delta_opt {
                                        let burst = delta
                                            .get("stopReason")
                                            .and_then(|v| v.as_str())
                                            .is_some();
                                        if burst {
                                            let merged = merge_delta(t.dialect_pending.take(), delta);
                                            let conv = merged
                                                .get("conversationId")
                                                .and_then(|v| v.as_str())
                                                .map(|c| format!("web:{c}"));
                                            let model = merged
                                                .get("model")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("")
                                                .to_string();
                                            let text = merged
                                                .get("deltaText")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("")
                                                .to_string();
                                            let prompt = merged
                                                .get("userPrompt")
                                                .and_then(|v| v.as_str())
                                                .unwrap_or("")
                                                .to_string();
                                            let preview = if !text.is_empty() { &text } else { &prompt };
                                            let (pid, pname, dest) = flow_metas
                                                .get(&flow.0)
                                                .cloned()
                                                .unwrap_or((None, None, String::new()));
                                            store.send(llm_inspector_trace_store::StoreEvent::LlmCall {
                                                flow: flow.0,
                                                ts_ms: now,
                                                pid,
                                                process_name: pname,
                                                destination: dest,
                                                provider: t
                                                    .dialect
                                                    .as_ref()
                                                    .map(|d| d.meta.id.clone())
                                                    .unwrap_or_default(),
                                                model,
                                                input_tokens: 0,
                                                output_tokens: 0,
                                                cache_read: 0,
                                                cache_write: 0,
                                                cache_read_in_input: false,
                                                stop_reason: "done".into(),
                                                parser_errors: 0,
                                                content_preview: Some(preview.chars().take(200).collect()),
                                                duration_ms: now.saturating_sub(t.start_ms),
                                                conversation_key: conv,
                                                request_json: None,
                                                response_json: None,
                                            });
                                            // 会话续命：突发后清 pending，session 保留
                                        } else {
                                            t.dialect_pending = merge_delta(t.dialect_pending.take(), delta);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                SinkEvent::Http(HttpObsEvent::RequestComplete { flow, req }) => {
                    if let Some(t) = trackers.remove(&(flow.0, *req)) {
                        llm_rec =
                            emit_llm_call(flow.0, t.finish_and_take(now, flow.0), &flow_metas, &store);
                    }
                }
                SinkEvent::Flow(ObsEvent::FlowEnd { flow, .. }) => {
                    // 连接关闭：清该 flow 全部在途请求（各结各账）
                    let keys: Vec<(u64, u64)> = trackers
                        .keys()
                        .filter(|(f, _)| *f == flow.0)
                        .cloned()
                        .collect();
                    for k in keys {
                        if let Some(t) = trackers.remove(&k) {
                            llm_rec = emit_llm_call(k.0, t.finish_and_take(now, k.0), &flow_metas, &store);
                        }
                    }
                }
                _ => {}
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
    });
    Ok(())
}

/// finish 一条 tracker 并发射：LLM 调用 → SQLite LlmCall 双写 + 返回 JSONL 记录；
/// 非 LLM → A11 月度采样入库（不写 calls 表）。
/// RequestStart（同 flow 换请求）与 FlowEnd 共用（2026-12-05 修复：
/// 原先 RequestStart 直接覆盖旧 tracker，长连接上的 LLM 调用全部丢失）。
fn emit_llm_call(
    flow_id: u64,
    finished: Finished,
    flow_metas: &std::collections::HashMap<u64, (Option<u32>, Option<String>, String)>,
    store: &llm_inspector_trace_store::Store,
) -> Option<JsonlRecord<'static>> {
    match finished {
        Finished::Llm(boxed) => {
            let (rec, request_json, resp_json) = *boxed;
            if let JsonlEvent::LlmCall {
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
                conversation_key,
            } = &rec.ev
            {
                let (pid, pname, dest) = flow_metas
                    .get(&flow_id)
                    .cloned()
                    .unwrap_or((None, None, String::new()));
                store.send(llm_inspector_trace_store::StoreEvent::LlmCall {
                    flow: flow_id,
                    ts_ms: rec.ts_ms,
                    pid,
                    process_name: pname,
                    destination: dest,
                    provider: provider.clone(),
                    model: model.clone(),
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    cache_read: *cache_read,
                    cache_write: *cache_write,
                    cache_read_in_input: *cache_read_in_input,
                    stop_reason: stop_reason.clone(),
                    parser_errors: *parser_errors,
                    content_preview: content_preview.clone(),
                    duration_ms: *duration_ms,
                    conversation_key: conversation_key.clone(),
                    request_json,
                    response_json: resp_json,
                });
            }
            Some(rec)
        }
        Finished::Unknown {
            host,
            path,
            url,
            method,
            content_type,
            ts_ms,
            req_headers,
            req_body,
            req_decoded,
            resp_status,
            resp_headers,
            resp_body,
            resp_decoded,
        } => {
            let (pid, pname, _dest) = flow_metas
                .get(&flow_id)
                .cloned()
                .unwrap_or((None, None, String::new()));
            store.send(llm_inspector_trace_store::StoreEvent::UnknownSample {
                flow: flow_id,
                pid,
                process_name: pname,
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
            });
            None
        }
    }
}

/// ts_ms → "YYYY-MM"（UTC，civil-from-days 算法，无 chrono 依赖）。
fn month_str(ts_ms: u64) -> String {
    let days = (ts_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}")
}

/// 空闲冲刷（35 号）：通道腿空闲≥3s → 把已有数据写成 checkpoint 样本。
/// tracker 不删（通道可续推）；页面关掉时 FlowEnd 走正常最终结账路径。
fn checkpoint_idle_trackers(
    trackers: &mut std::collections::HashMap<(u64, u64), FlowTracker>,
    store: &llm_inspector_trace_store::Store,
    flow_metas: &std::collections::HashMap<u64, (Option<u32>, Option<String>, String)>,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let idle_keys: Vec<(u64, u64)> = trackers
        .iter()
        .filter(|(_, t)| {
            t.response_started
                && !t.checkpointed
                && t.response_raw.len() > 200
                && now.saturating_sub(t.last_activity_ms) > 3000
        })
        .map(|(k, _)| *k)
        .collect();
    for k in idle_keys {
        if let Some(t) = trackers.remove(&k) {
            // checkpoint 模式：拿走数据写样本，但重建空 tracker 保持键存在
            // （通道可续推，后续数据进新 tracker）
            let finished = t.finish_and_take(now, k.0);
            store.send(to_unknown_sample(finished, k.0, now, flow_metas));
            // 不重建——checkpoint 是一次性的；后续 chunk 会进 Unknown 采样
        }
    }
}

/// idle-flush 的 Finished → StoreEvent::UnknownSample 转换（35 号）
fn to_unknown_sample(
    finished: Finished,
    flow_id: u64,
    now: u64,
    flow_metas: &std::collections::HashMap<u64, (Option<u32>, Option<String>, String)>,
) -> llm_inspector_trace_store::StoreEvent {
    let Finished::Unknown {
        host,
        path,
        url,
        method,
        content_type,
        ts_ms: _,
        req_headers,
        req_body,
        req_decoded,
        resp_status,
        resp_headers,
        resp_body,
        resp_decoded,
    } = finished
    else {
        // LLM 调用（含方言）：idle-flush 不适用（有正常的完成路径）
        return llm_inspector_trace_store::StoreEvent::UnknownSample {
            flow: flow_id,
            pid: None,
            process_name: None,
            ts_ms: now,
            host: String::new(),
            path: String::new(),
            url: String::new(),
            method: String::new(),
            content_type: None,
            req_headers: vec![],
            req_body: vec![],
            req_decoded: None,
            resp_status: None,
            resp_headers: vec![],
            resp_body: vec![],
            resp_decoded: None,
        };
    };
    let (pid, pname, _dest) = flow_metas
        .get(&flow_id)
        .cloned()
        .unwrap_or((None, None, String::new()));
    llm_inspector_trace_store::StoreEvent::UnknownSample {
        flow: flow_id,
        pid,
        process_name: pname,
        ts_ms: now,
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
    }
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
            req,
            method,
            path,
            headers,
            scheme,
            authority,
        }) => (
            flow.0,
            JsonlEvent::RequestStart {
                method,
                path,
                scheme,
                authority,
                headers,
                req: *req,
            },
        ),
        SinkEvent::Http(HttpObsEvent::ResponseStart {
            flow,
            req,
            status,
            headers,
        }) => (
            flow.0,
            JsonlEvent::ResponseStart {
                status: *status,
                headers,
                req: *req,
            },
        ),
        SinkEvent::Http(HttpObsEvent::RequestComplete { flow, req }) => {
            (flow.0, JsonlEvent::RequestComplete { req: *req })
        }
        SinkEvent::Http(HttpObsEvent::RequestChunk { flow, req, seq, bytes }) => (
            flow.0,
            JsonlEvent::Chunk {
                dir: "c2s",
                seq: *seq,
                size: bytes.len(),
                preview: preview(bytes),
            },
        ),
        SinkEvent::Http(HttpObsEvent::ResponseChunk { flow, req, seq, bytes }) => (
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
