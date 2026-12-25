//! FlowTracker：单请求的观测累积器（协议识别/解码/方言会话集成）。
//! 原 observe.rs 拆分（36 号重构）。

use serde_json::Value;
use std::sync::Arc;

use crate::observe::events::{JsonlEvent, JsonlRecord};
use llm_inspector_trace_model::Usage;
use serde_json::json;

use llm_inspector_runtime_config::RouteTarget;

use super::decode::{
    DECODED_LIMIT, Decoded, Encoding, StreamDecoder, decode, decoded_copy, starts_json_object,
};
use super::keys::{content_text, conversation_key, conversation_key_of};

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
    /// 107 号：查 routes.json 命中的目标（None = 没命中任何规则）
    pub(crate) route: Option<RouteTarget>,
    /// 请求头里带了 anthropic-version / anthropic-beta：形状贫血的 messages 给 Anthropic 投一票
    pub(crate) anthropic_headers: bool,
    /// 协议。请求开始时未知；响应开始时按"路由 × 请求体形状"定（见 route_dispatch）
    pub(crate) provider: llm_inspector_llm_protocol::Provider,
    pub(crate) request_body: crate::observe::spool::SpoolBody,
    /// 还没做协议裁决（响应开始时做一次）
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
    /// 方言响应流的增量解码器（112 号：压缩在观测底座解开，JS 只看明文）
    pub(crate) dialect_dec: Option<StreamDecoder>,
    /// 137 号 H2：请求方向的增量解码器（双向流响应开始后的上行帧；
    /// 首个 ResponseStart 之后的 RequestChunk 才建）
    pub(crate) dialect_req_dec: Option<StreamDecoder>,
    /// 137 号 H1：请求 content-type 为二进制类（connect+proto / grpc /
    /// octet-stream 等）——交给方言的字符串走 Latin-1 保真而非有损 UTF-8
    pub(crate) binary_body: bool,
    /// 139-B：响应 content-type 为二进制类（响应头在 ResponseStart 才到，
    /// 无响应 Content-Type 时沿用请求侧判定）
    pub(crate) resp_binary: bool,
    /// 请求或响应解码失败：结账时计入解析错误（原始字节仍留在样本里）
    pub(crate) decode_failed: bool,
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
    /// 69 号：LlmGeneric——"不认识的 LLM 请求"。薄行进 generic_calls 表
    /// （不进 calls、不参与用量统计）+ 双向原始体（内容寻址 blob）
    Generic {
        host: String,
        path: String,
        method: String,
        ts_ms: u64,
        /// best-effort 从 body 顶层提取（如 "Qwen"）
        model: String,
        req_body: Vec<u8>,
        req_decoded: Option<Vec<u8>>,
        resp_body: Vec<u8>,
        resp_decoded: Option<Vec<u8>>,
    },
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

pub(crate) enum AccKind {
    Anthropic(llm_inspector_llm_protocol::AnthropicAccumulator),
    Responses(llm_inspector_llm_protocol::ResponsesAccumulator),
    Chat(llm_inspector_llm_protocol::ChatCompletionsAccumulator),
    Gemini(llm_inspector_llm_protocol::GeminiAccumulator),
    None,
}

/// provider → 累积器路由（FlowTracker::new 与 body 形状分中共用，69 号提取）。
/// LlmGeneric/Unknown 无解析器（前者 finish 落 generic_calls，后者走采样）。
pub(crate) fn acc_for(provider: llm_inspector_llm_protocol::Provider) -> AccKind {
    use llm_inspector_llm_protocol as p;
    match provider {
        p::Provider::AnthropicMessages => AccKind::Anthropic(p::AnthropicAccumulator::new()),
        p::Provider::OpenAiResponses => AccKind::Responses(p::ResponsesAccumulator::new()),
        p::Provider::OpenAiChatCompletions => AccKind::Chat(p::ChatCompletionsAccumulator::new()),
        p::Provider::Gemini => AccKind::Gemini(p::GeminiAccumulator::new()),
        p::Provider::LlmGeneric | p::Provider::Unknown => AccKind::None,
    }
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
        let header = |name: &str| {
            req_headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };
        let anthropic_headers =
            header("anthropic-version").is_some() || header("anthropic-beta").is_some();
        let content_type = header("content-type");
        // 137 号 H1：二进制 content-type → 方言字符串走 Latin-1 保真
        let binary_body = content_type
            .as_deref()
            .is_some_and(super::decode::is_binary_content_type);
        // 107 号：协议不看 URL。查表与按请求体裁决都在之后（RequestStart / ResponseStart）
        FlowTracker {
            route: None,
            anthropic_headers,
            provider: p::Provider::Unknown,
            pending_body_check: true,
            request_body: crate::observe::spool::SpoolBody::new(),
            request_encoding_kind: Encoding::from_headers(req_headers),
            sse: p::SseParser::new(),
            acc: AccKind::None,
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
            dialect_dec: None,
            dialect_req_dec: None,
            binary_body,
            resp_binary: binary_body,
            decode_failed: false,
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
        // 进行中的流：解出多少留多少，解码出错不在这里记账（原始字节另存）
        let req_decoded = decoded_copy(&req_raw, self.request_encoding_kind).map(cap);
        let resp_decoded = decoded_copy(&resp_raw, self.response_encoding_kind).map(cap);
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

    /// 112 号 Step C：解码出错只记一次——结账时计入解析错误，原始字节仍在样本里
    fn note_decode_failure(&mut self, d: &Decoded) {
        if let Some(e) = d.error {
            if !self.decode_failed {
                tracing::warn!(error = ?e, "观测侧解码失败：内容按解出多少算多少，原始字节已保留");
            }
            self.decode_failed = true;
        }
    }

    /// 请求体解码 + 解析，只做这一次（107 号：裁决和映射共用同一棵树）。
    /// 不压缩的请求体先看第一个字节：不是 JSON 对象就不读回来。
    pub(crate) fn request_value(&mut self) -> Option<serde_json::Value> {
        if self.request_encoding_kind == Encoding::Identity
            && !starts_json_object(self.request_body.head())
        {
            return None;
        }
        let raw = self.request_body.read_all();
        if raw.len() > DECODED_LIMIT {
            return None;
        }
        let decoded = decode(&raw, self.request_encoding_kind);
        self.note_decode_failure(&decoded);
        serde_json::from_slice(&decoded.plain).ok()
    }

    /// 第一段：解码解析 + 映射（单测与不走裁决的调用方用）。
    pub(crate) fn phase1_call_start(&mut self, flow: u64, req: u64) -> Option<CallStartEmit> {
        let value = self.request_value();
        self.call_start_from(flow, req, value.as_ref())
    }

    /// 54 号两段写·第一段：ResponseStart 时刻调用（HTTP 语义保证请求体已齐）。
    /// 请求已解析好，这里只做映射，产出 Pending 行发射数据；缓存小字段供 finish 复用。
    /// 幂等（已发过 → None）；非四家协议不发（不写 calls 表）。
    pub(crate) fn call_start_from(
        &mut self,
        flow: u64,
        req: u64,
        value: Option<&serde_json::Value>,
    ) -> Option<CallStartEmit> {
        use llm_inspector_llm_protocol as p;
        if self.phase1.is_some()
            || matches!(
                self.provider,
                p::Provider::Unknown | p::Provider::LlmGeneric
            )
        {
            return None;
        }
        let model = value
            .and_then(|v| v.get("model"))
            .and_then(|m| m.as_str())
            .map(String::from);
        let conv = value.and_then(conversation_key_of);
        let session_key = conv.unwrap_or_else(|| format!("flow:{flow}"));
        // 72 号旁修（数据丢失事故）：runtime_key 必须含 boot 分量——
        // flow 编号每 boot 归零，旧实现 "rt:{flow}:{req}" 跨 boot 撞车：
        // 旧 boot 同键行让 phase1 的 DO NOTHING 静默跳过 → 无 Pending 行 →
        // 第二段 UPDATE 落空 → 回退 INSERT 撞 UNIQUE → 调用数据整条丢弃
        //（2026-12-09 15 时段 222 次 StoreFailed 即此）。
        // boot_tag 取 observer 进程启动时刻（每 boot 唯一且 boot 内稳定）。
        let call_id = format!("rt:{}:{}:{}", crate::observe::boot_tag(), flow, req);

        // 60 号 v6：canonical 映射（链值 + delta + head）+ blob 落盘
        let provider_str = format!("{:?}", self.provider);
        let blobs = llm_inspector_llm_protocol::canonical::BlobsDir(
            self.blobs_dir.clone().map(std::path::PathBuf::from),
        );
        let transport = llm_inspector_llm_protocol::refs::infer_transport(
            self.response_headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map(|(_, v)| v.as_str()),
            value,
        );
        let mapped = value.and_then(|v| {
            llm_inspector_llm_protocol::canonical::map_request_value_with_transport(
                &provider_str,
                v,
                transport,
                &blobs,
            )
        });

        self.phase1 = Some(Phase1Cache {
            call_id: call_id.clone(),
            session_key: session_key.clone(),
            model: model.clone().or_else(|| {
                mapped
                    .as_ref()
                    .map(|m| m.head.model.clone())
                    .filter(|m| !m.is_empty())
            }),
            mapped: mapped.clone(),
        });
        Some(CallStartEmit {
            session_key,
            call_id,
            model,
            request_json: value.map(|v| v.to_string()),
            ts_start: self.start_ms,
            mapped,
        })
    }

    pub(crate) fn finish_and_take(mut self, now_ms: u64, flow: u64) -> Finished {
        // A11/33：识别不出的流量不写 calls 表；完整成对原料交 store 分流
        if matches!(self.provider, llm_inspector_llm_protocol::Provider::Unknown) {
            return self.snapshot_unknown(now_ms);
        }
        // 69 号：LlmGeneric——"不认识的 LLM 请求"。不走解析器；
        // 薄行（host/model/体量）+ 双向原始体进 generic_calls
        if matches!(
            self.provider,
            llm_inspector_llm_protocol::Provider::LlmGeneric
        ) {
            let req_body = self.request_body.read_all();
            let resp_body = self.response_raw.read_all();
            let req = decode(&req_body, self.request_encoding_kind);
            let resp = decode(&resp_body, self.response_encoding_kind);
            self.note_decode_failure(&req);
            self.note_decode_failure(&resp);
            let model = serde_json::from_slice::<serde_json::Value>(&req.plain)
                .ok()
                .map(|v| {
                    v.get("model")
                        .or_else(|| v.get("request").and_then(|r| r.get("model")))
                        .and_then(|m| m.as_str())
                        .unwrap_or("")
                        .to_string()
                })
                .unwrap_or_default();
            let path = self.path.split('?').next().unwrap_or("").to_string();
            return Finished::Generic {
                host: self.host.clone(),
                path,
                method: self.method.clone(),
                ts_ms: self.start_ms,
                model,
                // decoded 仅在真解压时保留（Identity 下与原文相同——避免双存）
                req_decoded: (req.plain != req_body).then_some(req.plain),
                resp_decoded: (resp.plain != resp_body).then_some(resp.plain),
                req_body,
                resp_body,
            };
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
                    decode(&self.request_body.read_all(), self.request_encoding_kind);
                self.note_decode_failure(&request_decoded);
                let request_value =
                    serde_json::from_slice::<serde_json::Value>(&request_decoded.plain).ok();
                let request_json = request_value.as_ref().map(|v| v.to_string());
                let conv = conversation_key(request_json.as_deref());
                (request_json, request_value, None, conv)
            }
        };

        // 响应体：一次性解压 + 一次性喂给 SSE parser（不再逐 chunk 解压）
        let response_decoded = decode(&self.response_raw.read_all(), self.response_encoding_kind);
        self.note_decode_failure(&response_decoded);
        // 107 号：响应的头几个字节能认出别的协议 → 以响应为准（路由协议配错时的兜底，
        // 不然整段回答喂给了错的解析器）。落库的提供方随之一并改正
        if let Some(p) = llm_inspector_llm_protocol::peek_response_protocol(&response_decoded.plain)
        {
            if p != self.provider {
                tracing::debug!(from = ?self.provider, to = ?p, "响应头与请求侧判断的协议不符：以响应为准");
                self.provider = p.clone();
                self.acc = acc_for(p);
            }
        }
        let mut sse_events = 0usize;
        for ev in self.sse.feed(&response_decoded.plain) {
            sse_events += 1;
            match &mut self.acc {
                AccKind::Anthropic(a) => a.feed(&ev),
                AccKind::Responses(a) => a.feed(&ev),
                AccKind::Chat(a) => a.feed(&ev),
                AccKind::Gemini(a) => a.feed(&ev),
                AccKind::None => {}
            }
        }
        for ev in self.sse.finish() {
            sse_events += 1;
            match &mut self.acc {
                AccKind::Anthropic(a) => a.feed(&ev),
                AccKind::Responses(a) => a.feed(&ev),
                AccKind::Chat(a) => a.feed(&ev),
                AccKind::Gemini(a) => a.feed(&ev),
                AccKind::None => {}
            }
        }
        // 非流式标准响应兜底：四个官方协议均支持一次性 JSON 对象回复
        if sse_events == 0 && starts_json_object(&response_decoded.plain) {
            if let Ok(val) = serde_json::from_slice::<Value>(&response_decoded.plain) {
                match &mut self.acc {
                    AccKind::Anthropic(a) => a.feed_json(&val),
                    AccKind::Responses(a) => a.feed_json(&val),
                    AccKind::Chat(a) => a.feed_json(&val),
                    AccKind::Gemini(a) => a.feed_json(&val),
                    AccKind::None => {}
                }
            }
        }

        // 换出：把 acc 拿出来跑完，self 保持完整可借用
        //（69 号：LlmGeneric 消化失败时还要调 self.snapshot_unknown 落采样）
        let acc = std::mem::replace(&mut self.acc, AccKind::None);
        let (usage, errors, stop, content, response_json) = match acc {
            AccKind::Anthropic(a) => {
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
            AccKind::Responses(a) => {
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
            AccKind::Chat(a) => {
                let r = a.finish();
                let stop = r.snapshot["choices"][0]["finish_reason"].clone();
                let content = r.snapshot["choices"][0]["message"]["content"].clone();
                let resp = serde_json::to_string(&r.snapshot).ok();
                (r.usage, r.parser_errors, stop, content, resp)
            }
            AccKind::Gemini(a) => {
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
                    // 69 号：43 号"LlmGeneric 赌中升级 Gemini"已废——Gemini 现在是
                    // 正门 Provider（host/路径/形状分中），LlmGeneric 不再进这条路径
                    provider: format!("{:?}", self.provider),
                    model,
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    cache_read: usage.cache_read_input_tokens,
                    cache_write: usage.cache_creation_input_tokens,
                    cache_read_in_input: usage.cache_read_in_input,
                    stop_reason: stop_str,
                    parser_errors: errors + u32::from(self.decode_failed),
                    content_preview: content
                        .as_str()
                        .map(|c| c.chars().take(200).collect::<String>()),
                    duration_ms,
                    conversation_key: conv_key,
                    // 54 号：两段写匹配键（第一段发过才非空）
                    call_id: self
                        .phase1
                        .as_ref()
                        .map(|p| p.call_id.clone())
                        .unwrap_or_default(),
                },
            },
            request_json,
            response_json,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 对照组：identity 请求体 model 提取照旧。
    #[test]
    fn plain_request_model_extracted() {
        let plain = br#"{"model":"qwen4-max-preview","messages":[{"role":"user","content":"hi"}]}"#;
        let headers = vec![("content-type".to_string(), "application/json".to_string())];
        let mut t = FlowTracker::new(
            "api.example.com",
            "https",
            "/v1/chat/completions",
            "POST",
            &headers,
            1000,
        );
        t.request_body.extend_from_slice(plain);
        // 107 号：协议不看 URL——先裁决（走 auto 路由），再结案
        t.route = Some(llm_inspector_runtime_config::RouteTarget::Auto);
        t.arbitrate_and_start(8, 1)
            .expect("Chat 形状的请求应认出来");
        match t.finish_and_take(2000, 8) {
            Finished::Llm(boxed) => {
                let (rec, _, _) = *boxed;
                let crate::observe::events::JsonlEvent::LlmCall { model, .. } = &rec.ev else {
                    panic!("应为 LlmCall 事件");
                };
                assert_eq!(model, "qwen4-max-preview");
            }
            other => panic!(
                "应为 LlmCall，得到 {:?} 变体",
                std::mem::discriminant(&other)
            ),
        }
    }

    /// 69 号：LlmGeneric（四家形状都不认领）→ Finished::Generic 薄行
    ///（host/model/双向体），不再赌 Gemini、不再写 calls 空心行
    #[test]
    fn llm_generic_goes_generic_row() {
        let headers = vec![("content-type".to_string(), "application/json".to_string())];
        let mut t = FlowTracker::new(
            "chat2.qianwen.com",
            "https",
            "/api/v2/chat",
            "POST",
            &headers,
            1000,
        );
        t.request_body.extend_from_slice(
            br#"{"model":"Qwen","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
        );
        // 模拟 observe/mod.rs 的形状淘汰赛结果：不认领 → LlmGeneric（无累积器）
        t.provider = llm_inspector_llm_protocol::Provider::LlmGeneric;
        t.acc = AccKind::None;
        t.response_raw.extend_from_slice(b"data: {\"x\":1}\n\n");

        match t.finish_and_take(2000, 9) {
            Finished::Generic {
                host,
                model,
                req_body,
                ..
            } => {
                assert_eq!(host, "chat2.qianwen.com");
                assert_eq!(model, "Qwen", "model best-effort 提取");
                assert!(
                    req_body.windows(7).any(|w| w == b"\"model\""),
                    "请求体完整保留"
                );
            }
            other => panic!("应为 Generic，得到 {:?}", std::mem::discriminant(&other)),
        }
    }

    /// 69 号：Gemini 是正门 Provider（host/路径/形状分中）——Llm 行直接标 Gemini
    #[test]
    fn gemini_provider_first_class() {
        let headers = vec![("content-type".to_string(), "application/json".to_string())];
        let mut t = FlowTracker::new(
            "daily-cloudcode-pa.googleapis.com",
            "https",
            "/v1internal:generateContent",
            "POST",
            &headers,
            1000,
        );
        t.request_body.extend_from_slice(
            br#"{"model":"gemini-x","contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
        );
        t.response_raw.extend_from_slice(
            b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hello\"}]},\"finishReason\":\"STOP\"}]}\n\n",
        );
        t.route = Some(llm_inspector_runtime_config::RouteTarget::Single(
            llm_inspector_runtime_config::StandardProtocol::Gemini,
        ));
        t.arbitrate_and_start(10, 1)
            .expect("Gemini 形状的请求应认出来");

        match t.finish_and_take(2000, 10) {
            Finished::Llm(boxed) => {
                let (rec, ..) = *boxed;
                let crate::observe::events::JsonlEvent::LlmCall {
                    provider, model, ..
                } = &rec.ev
                else {
                    panic!()
                };
                assert_eq!(provider, "Gemini", "正门 Gemini——不再靠 43 号赌桌升级");
                assert_eq!(model, "gemini-x");
            }
            other => panic!("应为 LlmCall，得到 {:?}", std::mem::discriminant(&other)),
        }
    }

    #[test]
    fn non_sse_json_responses_parsed_for_all_four_protocols() {
        let cases: Vec<(
            llm_inspector_runtime_config::StandardProtocol,
            &str,
            &[u8],
            &[u8],
            &str,
            u64,
            u64,
        )> = vec![
            (
                llm_inspector_runtime_config::StandardProtocol::Gemini,
                "/v1internal:generateContent",
                br#"{"model":"gemini-3.5-flash-lite","request":{"contents":[{"role":"user","parts":[{"text":"q"}]}]}}"#,
                br#"{"response":{"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":7}}}"#,
                "STOP",
                11,
                7,
            ),
            (
                llm_inspector_runtime_config::StandardProtocol::AnthropicMessages,
                "/v1/messages",
                br#"{"model":"claude-sonnet-4","messages":[{"role":"user","content":"hi"}]}"#,
                br#"{"id":"m1","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":12,"output_tokens":8}}"#,
                "end_turn",
                12,
                8,
            ),
            (
                llm_inspector_runtime_config::StandardProtocol::OpenAiResponses,
                "/v1/responses",
                br#"{"model":"gpt-6.1-sol","input":[{"role":"user","content":"hi"}]}"#,
                br#"{"id":"r1","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":13,"output_tokens":9}}"#,
                "completed",
                13,
                9,
            ),
            (
                llm_inspector_runtime_config::StandardProtocol::OpenAiChat,
                "/v1/chat/completions",
                br#"{"model":"gpt-5","messages":[{"role":"user","content":"hi"}]}"#,
                br#"{"id":"c1","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":14,"completion_tokens":10}}"#,
                "stop",
                14,
                10,
            ),
        ];
        let headers = vec![("content-type".to_string(), "application/json".to_string())];
        for (proto, path, req, resp, expect_stop, expect_in, expect_out) in cases {
            let mut t = FlowTracker::new("api.example.com", "https", path, "POST", &headers, 1000);
            t.request_body.extend_from_slice(req);
            t.response_raw.extend_from_slice(resp);
            t.route = Some(llm_inspector_runtime_config::RouteTarget::Single(proto));
            t.arbitrate_and_start(1, 1).expect("请求应被识别");
            match t.finish_and_take(2000, 1) {
                Finished::Llm(boxed) => {
                    let (rec, _, resp_json) = *boxed;
                    let crate::observe::events::JsonlEvent::LlmCall {
                        input_tokens,
                        output_tokens,
                        stop_reason,
                        parser_errors,
                        ..
                    } = &rec.ev
                    else {
                        panic!("应为 LlmCall");
                    };
                    assert_eq!(*parser_errors, 0, "{path}");
                    assert_eq!(stop_reason, expect_stop, "{path}");
                    assert_eq!(*input_tokens, expect_in, "{path}");
                    assert_eq!(*output_tokens, expect_out, "{path}");
                    assert!(resp_json.as_deref().unwrap_or("null") != "null", "{path}");
                }
                other => panic!(
                    "{path}: 应为 LlmCall，得到 {:?}",
                    std::mem::discriminant(&other)
                ),
            }
        }
    }
}
