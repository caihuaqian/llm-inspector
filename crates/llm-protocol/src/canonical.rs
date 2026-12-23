//! # canonical（60 号）：lis-call/1 统一格式与四 API 映射
//!
//! 四种标准 LLM API 的请求映射到统一结构（system / tools / messages），
//! 再拉平为 contents[] 有序序列（8 类类型化对象），以链式存储。
//!
//! ## 类型系统（8 类）
//!
//! | 前缀 | 含义 | 参与链哈希 |
//! |---|---|---|
//! | `sy_` | system 提示词 | ✓ |
//! | `tl_` | 工具定义（整列表） | ✓ |
//! | `ur_` | 用户消息 | ✓ |
//! | `tr_` | 工具结果 | ✓ |
//! | `tc_` | 工具调用 | ✓ |
//! | `rs_` | 助手文本 | ✓ |
//! | `th_` | 思维链 | **✗ 跳过** |
//! | `rw_` | 原始兜底 | ✓ |
//!
//! ## contentId
//!
//! `两位类型 + "_" + 64 hex(sha256(canonical JSON))` = 定长 67 字符。
//!
//! ## 链值（增量哈希，th_ 跳过）
//!
//! ```text
//! c₀ = H(第一个非 th_ 项的 ID)
//! cᵢ = H(c_{i-1} ‖ 下一个非 th_ 项的 ID)
//! ```

use serde_json::Value;
use sha2::{Digest, Sha256};

/// blob 写入目录（Observer 在映射前设置——自动落盘，存在即跳过）
/// blob 写入目录（传参——tokio .await 会切线程，thread_local 不可靠）
#[derive(Clone, Default)]
pub struct BlobsDir(pub Option<std::path::PathBuf>);

// ――― 类型与常量 ―――

/// contentId 类型前缀（两位 + 下划线）
pub const TYPE_SYSTEM: &str = "sy_";
pub const TYPE_TOOLS: &str = "tl_";
pub const TYPE_USER: &str = "ur_";
pub const TYPE_TOOL_RESULT: &str = "tr_";
pub const TYPE_TOOL_CALL: &str = "tc_";
pub const TYPE_RESPONSE: &str = "rs_";
pub const TYPE_THINKING: &str = "th_";
pub const TYPE_RAW: &str = "rw_";
pub const TYPE_ARRAY: &str = "ar_";
/// 生成文件（108 号）：回答附带的文件本体，JSON {name, type, content}；只出现在响应 blob 里
pub const TYPE_FILE: &str = "gf_";

/// 是否参与链哈希（th_ 跳过）
pub fn hash_participates(type_prefix: &str) -> bool {
    type_prefix != TYPE_THINKING
}

// ――― contentId 生成 ―――

/// canonical JSON 序列化（键排序、无空白——确定性输出）
pub(crate) fn canonical_json(v: &Value) -> String {
    let mut sorted = v.clone();
    sort_json_keys(&mut sorted);
    serde_json::to_string(&sorted).unwrap_or_default()
}

fn sort_json_keys(v: &mut Value) {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<_> = map
                .iter()
                .map(|(k, val)| (k.clone(), val.clone()))
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            map.clear();
            for (k, mut val) in entries {
                sort_json_keys(&mut val);
                map.insert(k, val);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                sort_json_keys(item);
            }
        }
        _ => {}
    }
}

/// 生成 contentId：`type_prefix + hex(sha256(canonical JSON))`
/// 如果 BLOBS_DIR 已设置，同时写入 blob 文件（存在即跳过）
pub fn make_content_id(type_prefix: &str, content: &Value, blobs: &BlobsDir) -> String {
    let canonical = canonical_json(content);
    let hash = Sha256::digest(canonical.as_bytes());
    let id = format!("{}{}", type_prefix, hex(&hash));
    if let Some(dir) = &blobs.0 {
        let path = dir.join(&id);
        if !path.exists() {
            let _ = std::fs::write(path, canonical.as_bytes());
        }
    }
    id
}

// ――― 链值计算 ―――
// 100 号：实现移入 `chain.rs`（含带种子的增量形态）；此处保留再导出，
// 既有调用方与单测的 `canonical::chain_values` 路径不变。
use crate::chain::hex;
pub use crate::chain::{chain_values, chain_values_with_seed, decode_chain_digest};

// ――― 统一结构 ―――

/// lis-call/1 的顶层结构
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct LisCall {
    pub format: String,
    pub api: String,
    pub transport: String,
    pub model: String,
    pub system: Option<Value>,
    pub tools: Option<Value>,
    pub messages: Vec<LisMessage>,
    pub params: Value,
    pub extra: Value,
}

/// 统一消息
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LisMessage {
    pub role: String,
    pub parts: Vec<Value>,
}

/// 请求映射产出：contents 序列（有序 contentId）+ head（小参数）
#[derive(Debug, Clone, Default)]
pub struct MappedRequest {
    /// contents 有序 contentId 列表（含 th_）
    pub content_ids: Vec<String>,
    /// 链值（th_ 跳过后的累积）
    pub chain_id: String,
    /// K=2 去尾哈希（供 Writer 写入 chain_m1 / chain_m2 列）
    pub chain_m1: String,
    /// 挂载点查用：从尾到头的候选 chain 值（每步去掉一个非 th_ 项）
    pub mount_candidates: Vec<String>,
    /// head（request_head_json 的内容）
    pub head: LisHead,
    /// 100 号：请求携带的"上一轮响应 ID"（如 OpenAI `previous_response_id`）——
    /// 写库时用于按 `response_ref` 反查父行填 `prev_id`，不单独落列
    pub parent_response_ref: Option<String>,
    /// 100 号：外部会话标识（落 `calls.session_ref` 列）
    pub session_ref: Option<String>,
}

/// 每请求小参数
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct LisHead {
    pub api: String,
    pub transport: String,
    pub model: String,
    pub params: Value,
    pub extra: Value,
}

// ――― 四 API 映射（请求侧） ―――

/// 将请求 JSON 映射为 MappedRequest（兼容包装：不覆盖 transport）
/// provider 决定走哪个映射函数；非 JSON / 未知 provider 返回 rw_ 单件
pub fn map_request(provider: &str, body: &str, blobs: &BlobsDir) -> Option<MappedRequest> {
    map_request_with_transport(provider, body, None, blobs)
}

/// 同 [`map_request`]，另如实化 `head.transport`（100 号 §3.2(1)）：
/// - `transport_override = Some("ws" | "sse" | "http")`：调用方已知传输形态
/// - `None`：请求顶层 `"stream": true/false` → `"sse"`/`"http"`；
///   没写 `stream` 则保持各协议原默认值
///
/// 同时提取协议级引用（`parent_response_ref` / `session_ref`）。
pub fn map_request_with_transport(
    provider: &str,
    body: &str,
    transport_override: Option<&str>,
    blobs: &BlobsDir,
) -> Option<MappedRequest> {
    map_request_value_with_transport(
        provider,
        &serde_json::from_str::<Value>(body).ok()?,
        transport_override,
        blobs,
    )
}

/// 同 [`map_request_with_transport`]，但请求已经解析成 `Value`：仲裁用过一次的树直接
/// 交给映射，不再解析第二遍（107 号）。
pub fn map_request_value_with_transport(
    provider: &str,
    v: &Value,
    transport_override: Option<&str>,
    blobs: &BlobsDir,
) -> Option<MappedRequest> {
    if !v.is_object() {
        return None;
    }
    let mut mapped = match provider {
        "AnthropicMessages" => map_anthropic(&v, blobs),
        "OpenAiResponses" => map_responses(&v, blobs),
        "OpenAiChatCompletions" => map_chat(&v, blobs),
        "Gemini" | "LlmGeneric" => map_gemini(&v, blobs),
        _ => map_raw(&v, blobs),
    }?;
    if let Some(t) = transport_override {
        mapped.head.transport = t.to_string();
    } else if let Some(streaming) = v.get("stream").and_then(|s| s.as_bool()) {
        mapped.head.transport = if streaming { "sse" } else { "http" }.to_string();
    }
    let refs = crate::refs::extract_request_refs_value(provider, v);
    mapped.parent_response_ref = refs.parent_response_ref;
    mapped.session_ref = refs.session_ref;
    Some(mapped)
}

/// Anthropic Messages → contents
fn map_anthropic(v: &Value, blobs: &BlobsDir) -> Option<MappedRequest> {
    let mut ids = Vec::new();
    let mut head = LisHead {
        api: "anthropic-messages".into(),
        transport: "sse".into(),
        model: v.get("model").and_then(|m| m.as_str()).unwrap_or("").into(),
        params: Value::Object(Default::default()),
        extra: Value::Object(Default::default()),
    };

    // system → sy_
    if let Some(sys) = v.get("system") {
        if !sys.is_null() {
            let norm = strip_cache_control(sys);
            ids.push(make_content_id(TYPE_SYSTEM, &norm, blobs));
        }
    }

    // tools → tl_（整列表）
    if let Some(tools) = v.get("tools") {
        if tools.as_array().is_some_and(|a| !a.is_empty()) {
            let norm = strip_cache_control(tools);
            ids.push(make_content_id(TYPE_TOOLS, &norm, blobs));
        }
    }

    // messages → ur_ / tr_ / tc_ / rs_ / th_
    if let Some(msgs) = v.get("messages").and_then(|m| m.as_array()) {
        for msg in msgs {
            let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            let content = msg.get("content");
            match content {
                Some(Value::String(text)) => {
                    // 纯文本 → ur_ (user) 或 rs_ (assistant)
                    let prefix = if role == "assistant" {
                        TYPE_RESPONSE
                    } else {
                        TYPE_USER
                    };
                    ids.push(make_content_id(prefix, &Value::String(text.clone()), blobs));
                }
                Some(Value::Array(parts)) => {
                    for part in parts {
                        let pt = part.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        let prefix = match pt {
                            "thinking" | "redacted_thinking" => TYPE_THINKING,
                            "tool_use" => TYPE_TOOL_CALL,
                            "tool_result" => TYPE_TOOL_RESULT,
                            _ => {
                                if role == "assistant" {
                                    TYPE_RESPONSE
                                } else {
                                    TYPE_USER
                                }
                            }
                        };
                        let norm = normalize_anthropic_part(part);
                        ids.push(make_content_id(prefix, &norm, blobs));
                    }
                }
                _ => {}
            }
        }
    }

    // 其余顶层字段 → params / extra
    extract_head_fields(v, &mut head, &["system", "tools", "messages", "model"]);

    Some(build_mapped(ids, head))
}

/// 递归剥离 Anthropic 的瞬态 `cache_control` 提示字段（跨轮移动断点不应改变内容哈希）。
fn strip_cache_control(v: &Value) -> Value {
    match v {
        Value::Array(items) => Value::Array(items.iter().map(strip_cache_control).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, val) in map {
                if k == "cache_control" {
                    continue;
                }
                out.insert(k.clone(), val.clone());
            }
            Value::Object(out)
        }
        _ => v.clone(),
    }
}

/// Anthropic 内容块归一化：
/// - 剥离瞬态 `cache_control` 字段；
/// - 仅含 `{type: "text", text: "..."}` 的纯文本块解包为字符串，与 `content: "..."` 产出同一个 contentId。
fn normalize_anthropic_part(part: &Value) -> Value {
    let Some(map) = part.as_object() else {
        return part.clone();
    };
    let is_plain_text = map.get("type").and_then(Value::as_str) == Some("text")
        && map.get("text").is_some_and(Value::is_string)
        && map
            .keys()
            .all(|k| matches!(k.as_str(), "type" | "text" | "cache_control"));
    if is_plain_text {
        return map["text"].clone();
    }
    strip_cache_control(part)
}

/// OpenAI Responses → contents
fn map_responses(v: &Value, blobs: &BlobsDir) -> Option<MappedRequest> {
    let mut ids = Vec::new();
    let mut head = LisHead {
        api: "openai-responses".into(),
        transport: "sse".into(),
        model: v.get("model").and_then(|m| m.as_str()).unwrap_or("").into(),
        params: Value::Object(Default::default()),
        extra: Value::Object(Default::default()),
    };

    // instructions → sy_
    if let Some(instr) = v.get("instructions") {
        if instr.as_str().is_some_and(|s| !s.is_empty()) {
            ids.push(make_content_id(TYPE_SYSTEM, instr, blobs));
        }
    }

    // tools → tl_
    if let Some(tools) = v.get("tools") {
        if tools.as_array().is_some_and(|a| !a.is_empty()) {
            ids.push(make_content_id(TYPE_TOOLS, tools, blobs));
        }
    }

    // input → ur_ / tr_ / tc_ / rs_ / th_
    // 100 号：条目过 responses_norm 归一化——与服务端 `output[]` 同一把尺子，
    // 历史回显里带不带 `"id"`/`"status"` 等瞬态字段都算出同一个 contentId
    if let Some(input) = v.get("input") {
        match input {
            Value::String(text) => {
                ids.push(make_content_id(
                    TYPE_USER,
                    &Value::String(text.clone()),
                    blobs,
                ));
            }
            Value::Array(items) => {
                for item in items {
                    let (prefix, norm) = crate::responses_norm::normalize_responses_item(item);
                    ids.push(make_content_id(prefix, &norm, blobs));
                }
            }
            _ => {}
        }
    }

    extract_head_fields(v, &mut head, &["instructions", "tools", "input", "model"]);

    Some(build_mapped(ids, head))
}

/// OpenAI Chat Completions → contents
/// 68 号修正：Chat 无独立 system 字段（messages 混装）→ tools 是唯一独立
/// 顶层内容字段，排 **contents[0]**；messages 原序跟后（穿插 sy_ 原位保留）。
/// tools 按 function.name 排序——wire 上数组顺序每轮会变（#319/#320 实测），
/// 排序后同工具集永远同 contentId。
fn map_chat(v: &Value, blobs: &BlobsDir) -> Option<MappedRequest> {
    let mut ids = Vec::new();
    let mut head = LisHead {
        api: "openai-chat".into(),
        transport: "http".into(),
        model: v.get("model").and_then(|m| m.as_str()).unwrap_or("").into(),
        params: Value::Object(Default::default()),
        extra: Value::Object(Default::default()),
    };

    // tools → tl_（contents[0]，原样——乱序是框架的事实，忠实记录；
    // 挂载容忍靠 68 号前缀索引，不靠改写）
    if let Some(tools) = v.get("tools") {
        if tools.as_array().is_some_and(|a| !a.is_empty()) {
            ids.push(make_content_id(TYPE_TOOLS, tools, blobs));
        }
    }

    // messages → sy_（原位保留）/ ur_ / tr_ / tc_ / rs_
    if let Some(msgs) = v.get("messages").and_then(|m| m.as_array()) {
        for msg in msgs {
            let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            match role {
                "system" | "developer" => {
                    // system/developer 消息 → sy_（原位置——它们就是这个格式里的消息）
                    if let Some(content) = msg.get("content") {
                        ids.push(make_content_id(TYPE_SYSTEM, content, blobs));
                    }
                }
                "user" => {
                    if let Some(content) = msg.get("content") {
                        if content.is_string() {
                            ids.push(make_content_id(TYPE_USER, content, blobs));
                        } else if let Some(parts) = content.as_array() {
                            for part in parts {
                                ids.push(make_content_id(TYPE_USER, part, blobs));
                            }
                        }
                    }
                }
                "tool" => {
                    ids.push(make_content_id(TYPE_TOOL_RESULT, msg, blobs));
                }
                "assistant" => {
                    // 文本内容 → rs_；tool_calls → tc_
                    if let Some(content) = msg.get("content") {
                        if content.is_string() && !content.as_str().unwrap_or("").is_empty() {
                            ids.push(make_content_id(TYPE_RESPONSE, content, blobs));
                        }
                    }
                    if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
                        for tc in tcs {
                            ids.push(make_content_id(TYPE_TOOL_CALL, tc, blobs));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    extract_head_fields(v, &mut head, &["messages", "tools", "model"]);

    Some(build_mapped(ids, head))
}

/// Gemini generateContent → contents（含 agy 信封解包）
fn map_gemini(v: &Value, blobs: &BlobsDir) -> Option<MappedRequest> {
    // agy/cloudcode 信封：顶层有 request 字段
    let (inner, envelope) = if let Some(req) = v.get("request").filter(|r| r.is_object()) {
        (req, v.as_object())
    } else {
        (v, None)
    };

    let mut ids = Vec::new();
    let model = envelope
        .and_then(|e| e.get("model"))
        .or_else(|| v.get("model"))
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();

    let mut head = LisHead {
        api: "gemini-generate".into(),
        transport: "http".into(),
        model,
        params: Value::Object(Default::default()),
        extra: Value::Object(Default::default()),
    };

    // systemInstruction → sy_
    if let Some(si) = inner
        .get("systemInstruction")
        .or_else(|| inner.get("system_instruction"))
    {
        if si.is_object() || si.is_string() {
            ids.push(make_content_id(TYPE_SYSTEM, si, blobs));
        }
    }

    // tools → tl_
    if let Some(tools) = inner.get("tools") {
        if tools.as_array().is_some_and(|a| !a.is_empty()) {
            ids.push(make_content_id(TYPE_TOOLS, tools, blobs));
        }
    }

    // contents → ur_ / tr_ / tc_ / rs_ / th_
    if let Some(contents) = inner.get("contents").and_then(|c| c.as_array()) {
        for content in contents {
            let role = content
                .get("role")
                .and_then(|r| r.as_str())
                .unwrap_or("user");
            if let Some(parts) = content.get("parts").and_then(|p| p.as_array()) {
                for part in parts {
                    let prefix = if part.get("functionCall").is_some() {
                        TYPE_TOOL_CALL
                    } else if part.get("functionResponse").is_some() {
                        TYPE_TOOL_RESULT
                    } else if part
                        .get("thought")
                        .and_then(|t| t.as_bool())
                        .unwrap_or(false)
                    {
                        TYPE_THINKING
                    } else if role == "model" {
                        TYPE_RESPONSE
                    } else {
                        TYPE_USER
                    };
                    ids.push(make_content_id(prefix, part, blobs));
                }
            }
        }
    }

    // generationConfig → params
    if let Some(gc) = inner
        .get("generationConfig")
        .or_else(|| inner.get("generation_config"))
    {
        head.params = gc.clone();
    }

    // 信封外层字段 → extra（剔除已拆入 blobs/delta 的内层 request，避免每轮重复膨胀 sqlite）
    if let Some(obj) = envelope {
        let env_outer: serde_json::Map<String, Value> = obj
            .iter()
            .filter(|(k, _)| k.as_str() != "request")
            .map(|(k, val)| (k.clone(), val.clone()))
            .collect();
        if !env_outer.is_empty() {
            let mut extra = serde_json::Map::new();
            extra.insert("envelope".into(), Value::Object(env_outer));
            head.extra = Value::Object(extra);
        }
    }

    Some(build_mapped(ids, head))
}

/// 不可映射输入 → rw_ 单件
fn map_raw(v: &Value, blobs: &BlobsDir) -> Option<MappedRequest> {
    let id = make_content_id(TYPE_RAW, v, blobs);
    let head = LisHead::default();
    Some(build_mapped(vec![id], head))
}

// ――― 响应侧映射在 response_map.rs（路径不变）―――
pub use crate::response_map::{ResponseItem, map_response, map_response_in};

// ――― 辅助 ―――

/// 提取 head 字段（非映射的顶层键 → params / extra）
fn extract_head_fields(v: &Value, head: &mut LisHead, skip: &[&str]) {
    if let Some(obj) = v.as_object() {
        let mut params = serde_json::Map::new();
        let mut extra = serde_json::Map::new();
        let param_keys = [
            "temperature",
            "max_tokens",
            "top_p",
            "stop",
            "stream",
            "max_output_tokens",
            "reasoning",
            "store",
            "metadata",
            "generationConfig",
            "generation_config",
            "thinkingConfig",
        ];
        for (k, val) in obj {
            if skip.contains(&k.as_str()) {
                continue;
            }
            if param_keys.contains(&k.as_str()) {
                params.insert(k.clone(), val.clone());
            } else {
                extra.insert(k.clone(), val.clone());
            }
        }
        if !params.is_empty() {
            head.params = Value::Object(params);
        }
        if !extra.is_empty() && head.extra.as_object().map_or(true, |e| e.is_empty()) {
            head.extra = Value::Object(extra);
        }
    }
}

/// 构建 MappedRequest（算链值、挂载候选、去尾哈希）
fn build_mapped(ids: Vec<String>, head: LisHead) -> MappedRequest {
    let (chain_id, steps) = chain_values(&ids);
    // 挂载候选：从尾到头的 chain 值（去掉最后的非 th_ 项）
    let mut mount_candidates = steps.clone();
    mount_candidates.pop(); // 去掉自己的（那是新行）
    mount_candidates.reverse(); // 从最近到最远

    // K=2 去尾哈希：倒数第 2、第 3 步的链值
    let n = steps.len();
    let chain_m1 = if n >= 2 {
        steps[n - 2].clone()
    } else {
        String::new()
    };

    MappedRequest {
        content_ids: ids,
        chain_id,
        mount_candidates,
        chain_m1,
        head,
        // 协议级引用由 map_request_with_transport 统一补齐
        parent_response_ref: None,
        session_ref: None,
    }
}

// ――― 测试 ―――

#[cfg(test)]
#[path = "canonical_tests.rs"]
mod tests;
