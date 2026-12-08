//! FlowTracker：单请求的观测累积器（协议识别/解码/方言会话集成）。
//! 原 observe.rs 拆分（36 号重构）。

use serde_json::Value;
use std::sync::Arc;

use serde_json::json;
use crate::observe::events::{JsonlEvent, JsonlRecord};
use llm_inspector_trace_model::Usage;

/// 54 号：第一段缓存（请求解码只做一次，finish 复用结论不重解码）。
#[derive(Clone)]
pub(crate) struct Phase1Cache {
    pub call_id: String,
    pub session_key: String,
    pub model: Option<String>,
    /// 60 号 v6：canonical 映射缓存（finish 复用 delta/head）
    pub mapped: Option<llm_inspector_llm_protocol::canonical::MappedRequest>,
}

pub(crate) struct FlowTracker {
    pub(crate) provider: llm_inspector_llm_protocol::Provider,
    pub(crate) request_body: crate::observe::spool::SpoolBody,
    /// 层 3 body 指纹待查（路径 Unknown 时置 true，body 到手后持续重试）
    pub(crate) pending_body_check: bool,
    /// 请求体的 content-encoding（"zstd"/"gzip"/"br"/identity）
    pub(crate) request_encoding_kind: Encoding,
    pub(crate) sse: llm_inspector_llm_protocol::SseParser,
    pub(crate) acc: AccKind,
    pub(crate) response_started: bool,
    pub(crate) response_encoding_kind: Encoding,
    /// 响应原始字节（压缩则累积此处，FlowEnd 一次性解压——照抄 claude-tap
    /// `_decode_request_body_for_trace` 的一次性解压模式，消除 O(N²)）
    pub(crate) response_raw: crate::observe::spool::SpoolBody,
    /// 请求元信息（Unknown 采样分类 + LlmCall 元数据用）
    pub(crate) host: String,
    pub(crate) path: String,
    pub(crate) scheme: String,
    pub(crate) method: String,
    pub(crate) content_type: Option<String>,
    pub(crate) start_ms: u64,
    /// 完整样本原料（33 号）
    pub(crate) req_headers: Vec<(String, String)>,
    pub(crate) response_status: Option<u16>,
    pub(crate) response_headers: Vec<(String, String)>,
    /// 命中的 JS 方言（32 号；provider 字段用方言 id 覆盖）
    /// v4 方言路由（dispatcher 引擎索引 + conversationKey 键）——39 号
    pub(crate) v4: Option<(usize, String)>,
    /// 54 号：两段写第一段缓存（call_id/session_key/model——仅小字符串；
    /// 请求体不驻留，46 号纪律）。None = 尚未发第一段。
    pub(crate) phase1: Option<Phase1Cache>,
    /// 60 号：blobs 目录（canonical 映射的 blob 落盘路径——来自 Store，
    /// 不猜 HOME：系统扩展以 root 跑，HOME 是 /var/root）
    pub(crate) blobs_dir: Option<String>,
    /// v3 流式方言会话（通道类：chunk 到即喂，突发边界即结账）
    /// 通道响应增量 gunzip（传输层 content-encoding，JS 不可见）
    pub(crate) dialect_gz: Option<flate2::write::MultiGzDecoder<Vec<u8>>>,
    /// 突发累积（无 stopReason 时的 FlowEnd 兜底）
    /// 最后一次收到数据的事件（35 号：idle-flush checkpoint 用）
    pub(crate) last_activity_ms: u64,
    /// 上次 append 快照时的 response_raw 长度（35 号修订：快照式 append——
    /// 新增 ≥2KB 才再写一份，永不覆盖，演进史保留在 samples/ 序列里）
    pub(crate) snapshot_bytes: usize,
}

/// tracker 的 finish 结果：LLM 调用 → 记录；非 LLM → A11 月度采样素材。
/// 54 号两段写·第一段产出（ResponseStart 时请求体已齐——一次性解码解析）。
pub(crate) struct CallStartEmit {
    pub session_key: String,
    pub call_id: String,
    pub model: Option<String>,
    pub request_json: Option<String>,
    pub ts_start: u64,
    /// 60 号 v6：canonical 映射产出（链值/delta/head/contentId 列表）
    pub mapped: Option<llm_inspector_llm_protocol::canonical::MappedRequest>,
}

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
pub(crate) struct ContentEncoding {
    pub(crate) kind: Encoding,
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
pub(crate) enum Encoding {
    #[default]
    Identity,
    Gzip,
    Zstd,
    Br,
}

impl ContentEncoding {
    pub(crate) fn set_from_headers(headers: &[(String, String)]) -> Self {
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

pub(crate) enum AccKind {
    Anthropic(llm_inspector_llm_protocol::AnthropicAccumulator),
    Responses(llm_inspector_llm_protocol::ResponsesAccumulator),
    Chat(llm_inspector_llm_protocol::ChatCompletionsAccumulator),
    Gemini(llm_inspector_llm_protocol::GeminiAccumulator),
    None,
}

impl FlowTracker {
    pub(crate) fn new(
        host: &str,
        scheme: &str,
        path: &str,
        method: &str,
        req_headers: &[(String, String)],
        start_ms: u64,
    ) -> Self {
        use llm_inspector_llm_protocol as p;
        let provider = p::detect_provider(host, path);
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
            request_body: crate::observe::spool::SpoolBody::new(),
            request_encoding_kind: req_enc.kind,
            sse: p::SseParser::new(),
            acc,
            response_started: false,
            response_encoding_kind: Encoding::Identity,
            response_raw: crate::observe::spool::SpoolBody::new(),
            host: host.to_string(),
            path: path.to_string(),
            scheme: scheme.to_string(),
            method: method.to_string(),
            content_type,
            start_ms,
            req_headers: req_headers.to_vec(),
            response_status: None,
            response_headers: Vec::new(),
            v4: None,
            phase1: None,
            blobs_dir: None,
            dialect_gz: None,
            last_activity_ms: start_ms,
            snapshot_bytes: 0,
        }
    }

    /// 提取序列化的请求/响应 JSON（供 Store 存 blob）。
    /// 请求：从缓冲直接解析；响应：finish_and_take 顺便带出。
    fn take_raw_json(&mut self) -> (Option<String>, Option<String>) {
        let req = serde_json::from_slice::<serde_json::Value>(&self.request_body.read_all())
            .ok()
            .map(|v| v.to_string());
        (req, None)
    }

    /// finish + 请求/响应 JSON 一起返回（修 response_blob_ref 空的问题）。
    /// provider=Unknown（非 LLM 流量）→ 返回 A11 采样素材，不产 LlmCall。
    /// 35 号修订：**快照式** checkpoint 原料——纯 clone 不消费（方言会话、
    /// 累积器、缓冲全部保留，后续 chunk 继续进本 tracker）。每轮 idle 追加
    /// 一份新样本文件（用户裁定 2026-12-05：append 不覆盖，演进史保留）。
    pub(crate) fn snapshot_unknown(&self, now_ms: u64) -> Finished {
        const SAMPLE_CAP: usize = 2 * 1024 * 1024; // 单样本 2MB（33 号护栏）
        let cap = |mut b: Vec<u8>| {
            b.truncate(SAMPLE_CAP);
            b
        };
        let req_raw = self.request_body.read_all();
        let resp_raw = self.response_raw.read_all();
        let req_decoded = decompress_once(&req_raw, self.request_encoding_kind);
        let req_decoded = (req_decoded != req_raw).then_some(cap(req_decoded));
        let resp_decoded = decompress_once(&resp_raw, self.response_encoding_kind);
        let resp_decoded = (resp_decoded != resp_raw).then_some(cap(resp_decoded));
        let path_only = self.path.split('?').next().unwrap_or("").to_string();
        Finished::Unknown {
            host: self.host.clone(),
            path: path_only,
            url: format!("{}://{}{}", self.scheme, self.host, self.path),
            method: self.method.clone(),
            content_type: self.content_type.clone(),
            ts_ms: now_ms,
            req_headers: self.req_headers.clone(),
            req_body: cap(req_raw),
            req_decoded,
            resp_status: self.response_status,
            resp_headers: self.response_headers.clone(),
            resp_body: cap(resp_raw),
            resp_decoded,
        }
    }

    /// 54 号两段写·第一段：ResponseStart 时刻调用（HTTP 语义保证请求体已齐）。
    /// 解码+解析请求一次，产出 Pending 行发射数据；缓存小字段供 finish 复用。
    /// 幂等（已发过 → None）；非 LLM provider 不发（不写 calls 表）。
    pub(crate) fn phase1_call_start(&mut self, flow: u64, req_n: u64) -> Option<CallStartEmit> {
        use llm_inspector_llm_protocol as p;
        if self.phase1.is_some() || matches!(self.provider, p::Provider::Unknown) {
            return None;
        }
        let decoded = decompress_once(&self.request_body.read_all(), self.request_encoding_kind);
        let value = serde_json::from_slice::<serde_json::Value>(&decoded).ok();
        let request_json = value.as_ref().map(|v| v.to_string());
        let model = value
            .as_ref()
            .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(String::from));
        let conv = conversation_key(request_json.as_deref());
        let session_key = conv.unwrap_or_else(|| format!("flow:{flow}"));
        let call_id = format!("rt:{flow}:{req_n}");

        // 60 号 v6：canonical 映射（链值 + delta + head）+ blob 落盘
        let provider_str = format!("{:?}", self.provider);
        let blobs = llm_inspector_llm_protocol::canonical::BlobsDir(
            self.blobs_dir.clone().map(std::path::PathBuf::from));
        let mapped = request_json
            .as_deref()
            .and_then(|json| llm_inspector_llm_protocol::canonical::map_request(&provider_str, json, &blobs));

        self.phase1 = Some(Phase1Cache {
            call_id: call_id.clone(),
            session_key: session_key.clone(),
            model: model.clone().or_else(|| mapped.as_ref().map(|m| m.head.model.clone()).filter(|m| !m.is_empty())),
            mapped: mapped.clone(),
        });
        Some(CallStartEmit {
            session_key,
            call_id,
            model,
            request_json,
            ts_start: self.start_ms,
            mapped,
        })
    }

    pub(crate) fn finish_and_take(mut self, now_ms: u64, flow: u64) -> Finished {
        // A11/33：识别不出的流量不写 calls 表；完整成对原料交 store 分流
        if matches!(self.provider, llm_inspector_llm_protocol::Provider::Unknown) {
            return self.snapshot_unknown(now_ms);
        }
        // 54 号两段写：第一段（ResponseStart）已解码过请求 → 复用结论不再解码
        //（请求 blob 已在 Pending 行；两段路径 LlmCall.request_json=None——46 号
        // 内存纪律：请求字符串不驻留）。未发过第一段（异常路径）走原一次性解码。
        let phase1 = self.phase1.clone();
        let (request_json, request_value, model_from_req, conv_key) = match phase1 {
            Some(p1) => (None, None, p1.model, Some(p1.session_key)),
            None => {
                // 照抄 claude-tap `_decode_request_body_for_trace`：一次性解压
                // 请求体（content-encoding → 明文）。解析一次复用：request_json
                //（落盘/会话键）与 model 提取——49 号：不得读 raw 未解压体
                let request_decoded =
                    decompress_once(&self.request_body.read_all(), self.request_encoding_kind);
                let request_value =
                    serde_json::from_slice::<serde_json::Value>(&request_decoded).ok();
                let request_json = request_value.as_ref().map(|v| v.to_string());
                let conv = conversation_key(request_json.as_deref());
                (request_json, request_value, None, conv)
            }
        };

        // 响应体：一次性解压 + 一次性喂给 SSE parser（不再逐 chunk 解压）
        let response_decoded = decompress_once(&self.response_raw.read_all(), self.response_encoding_kind);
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
        // model 提取：第一段缓存 > 请求体（解压后 JSON——49 号修复）> 响应 snapshot
        //（45 号验收7：大请求截断/网关省字段时兜底）
        let model = model_from_req
            .or_else(|| {
                request_value
                    .as_ref()
                    .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(String::from))
            })
            .or_else(|| {
                response_json
                    .as_deref()
                    .and_then(|r| serde_json::from_str::<serde_json::Value>(r).ok())
                    .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(String::from))
            })
            .unwrap_or_default();
        let stop_str = stop.as_str().unwrap_or("").to_string();
        Finished::Llm(Box::new((
            JsonlRecord {
                ts_ms: now_ms,
                flow,
                ev: JsonlEvent::LlmCall {
                    // 43 号：响应裁决后协议升级——LlmGeneric 且由 GeminiAccumulator
                    // 成功消化（响应 snapshot 有内容）→ 记为 Gemini（展示与统计归族）
                    provider: if matches!(self.provider, llm_inspector_llm_protocol::Provider::LlmGeneric)
                        && response_json.is_some()
                    {
                        // LlmGeneric 只配 GeminiAccumulator（detect_by_body 路由），
                        // 解析产出 snapshot 即判 Gemini（43 号）
                        "Gemini".to_string()
                    } else {
                        format!("{:?}", self.provider)
                    },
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
                    // 54 号：两段写匹配键（第一段发过才非空）
                    call_id: self.phase1.as_ref().map(|p| p.call_id.clone()).unwrap_or_default(),
                },
            },
            request_json,
            response_json,
        )))
    }
}

/// 两个 DialectDelta 的 v0 归并（feed + finish 两段）：文本拼接、其余首见优先。
/// 36 号定罪修复（2026-12-05）：首次归并时 a 是 Null（dialect_pending 初值）
/// —— 旧版 `as_object_mut().unwrap()` 直接 panic，观察者 task 被 tokio 吞掉，
/// 两轮 gemini 复现均死于此（tracker.rs:513 / 旧 observe.rs:686）。
pub(crate) fn merge_delta(mut a: serde_json::Value, b: serde_json::Value) -> serde_json::Value {
    if !a.is_object() {
        a = serde_json::json!({});
    }
    // 文本：双方都有 → 拼接；仅 b 有 → 直接采用（旧版此处会静默丢弃 b 的文本）
    match (
        a.get("deltaText").and_then(|v| v.as_str()),
        b.get("deltaText").and_then(|v| v.as_str()),
    ) {
        (Some(x), Some(y)) => {
            a["deltaText"] = serde_json::Value::String(format!("{x}{y}"));
        }
        (None, Some(y)) => {
            a["deltaText"] = serde_json::Value::String(y.to_string());
        }
        _ => {}
    }
    if let (Some(am), Some(obj)) = (a.as_object_mut(), b.as_object()) {
        for (k, v) in obj {
            if k == "deltaText" { continue; }
            am.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    a
}

/// 会话关联键（33+ 号）：
/// - Responses：previous_response_id 链（有则直接用）
/// - 其余：sha256(首条用户消息文本)[:16]——同会话各轮共享消息前缀
pub(crate) fn conversation_key(request_json: Option<&str>) -> Option<String> {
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
pub(crate) fn content_text(v: &serde_json::Value) -> serde_json::Value {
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


#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    /// 49 号回归：codex 请求体 zstd 压缩（content-encoding: zstd）——
    /// model 必须从**解压后**的 JSON 提取（旧实现对 raw 体 from_slice 必败 → 56 行全空）
    #[test]
    fn zstd_request_model_extracted() {
        let plain = br#"{"model":"gpt-6.1-sol","stream":true,"input":[{"type":"message","role":"user","content":[{"input_text":"hi"}]}]}"#;
        let mut enc = zstd::Encoder::new(Vec::new(), 3).unwrap();
        enc.write_all(plain).unwrap();
        let compressed = enc.finish().unwrap();
        assert_ne!(&compressed[..8], &plain[..8], "夹具自检:确为压缩字节");

        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("content-encoding".to_string(), "zstd".to_string()),
        ];
        let mut t = FlowTracker::new(
            "chatgpt.com",
            "https",
            "/backend-api/codex/responses",
            "POST",
            &headers,
            1000,
        );
        t.request_body.extend_from_slice(&compressed);

        match t.finish_and_take(2000, 7) {
            Finished::Llm(boxed) => {
                let (rec, req_json, _) = *boxed;
                let crate::observe::events::JsonlEvent::LlmCall { model, .. } = &rec.ev else {
                    panic!("应为 LlmCall 事件");
                };
                assert_eq!(model, "gpt-6.1-sol");
                assert!(req_json.is_some(), "请求 JSON 应可解析（解压后）");
            }
            other => panic!("应为 LlmCall，得到 {:?} 变体", std::mem::discriminant(&other)),
        }
    }

    /// 54 号两段写：ResponseStart 后 phase1 产出（model/键）；finish 复用缓存
    ///（model 不空、request_json None——请求 blob 已在第一段持久）。
    #[test]
    fn phase1_then_finish_reuses_cache() {
        let plain = br#"{"model":"GLM-5.3","input":[{"type":"message","role":"user","content":[{"input_text":"hi"}]}]}"#;
        let mut enc = zstd::Encoder::new(Vec::new(), 3).unwrap();
        use std::io::Write as _;
        enc.write_all(plain).unwrap();
        let compressed = enc.finish().unwrap();
        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("content-encoding".to_string(), "zstd".to_string()),
        ];
        let mut t = FlowTracker::new(
            "api.anthropic.com", "https", "/v1/messages", "POST", &headers, 1000,
        );
        t.request_body.extend_from_slice(&compressed);

        // 第一段：ResponseStart 时刻
        let emit = t.phase1_call_start(7, 1).expect("应产出第一段");
        assert_eq!(emit.call_id, "rt:7:1");
        assert_eq!(emit.model.as_deref(), Some("GLM-5.3"));
        assert!(emit.request_json.is_some(), "请求 JSON 随第一段持久");
        assert!(emit.session_key.len() > 0);
        // 幂等：再次调用不再产出
        assert!(t.phase1_call_start(7, 1).is_none());

        // 第二段：finish 复用缓存（model 仍提取成功；request_json=None 不重写 blob）
        match t.finish_and_take(9000, 7) {
            Finished::Llm(boxed) => {
                let (rec, req_json, _) = *boxed;
                let crate::observe::events::JsonlEvent::LlmCall { model, call_id, .. } = &rec.ev
                else { panic!("应为 LlmCall") };
                assert_eq!(model, "GLM-5.3", "finish 用第一段缓存的 model");
                assert_eq!(call_id, "rt:7:1");
                assert!(req_json.is_none(), "两段路径不再携带请求 JSON（blob 已持久）");
            }
            other => panic!("应为 LlmCall"),
        }
    }

    /// 对照组：identity 请求体 model 提取照旧。
    #[test]
    fn plain_request_model_extracted() {
        let plain = br#"{"model":"qwen4-max-preview","messages":[{"role":"user","content":"hi"}]}"#;
        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
        ];
        let mut t = FlowTracker::new(
            "api.example.com",
            "https",
            "/v1/chat/completions",
            "POST",
            &headers,
            1000,
        );
        t.request_body.extend_from_slice(plain);
        match t.finish_and_take(2000, 8) {
            Finished::Llm(boxed) => {
                let (rec, _, _) = *boxed;
                let crate::observe::events::JsonlEvent::LlmCall { model, .. } = &rec.ev else {
                    panic!("应为 LlmCall 事件");
                };
                assert_eq!(model, "qwen4-max-preview");
            }
            other => panic!("应为 LlmCall，得到 {:?} 变体", std::mem::discriminant(&other)),
        }
    }
}
