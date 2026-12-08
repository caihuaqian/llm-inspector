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

use sha2::{Digest, Sha256};
use serde_json::Value;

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

/// 是否参与链哈希（th_ 跳过）
pub fn hash_participates(type_prefix: &str) -> bool {
    type_prefix != TYPE_THINKING
}

// ――― contentId 生成 ―――

/// canonical JSON 序列化（键排序、无空白——确定性输出）
fn canonical_json(v: &Value) -> String {
    let mut sorted = v.clone();
    sort_json_keys(&mut sorted);
    serde_json::to_string(&sorted).unwrap_or_default()
}

fn sort_json_keys(v: &mut Value) {
    match v {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().map(|(k, val)| (k.clone(), val.clone())).collect();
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

// ――― 链值计算 ―――

/// 链值：沿 contentId 序列累积哈希（th_ 跳过）
/// 返回 (chain_id, 各步的 c 值用于挂载点查)
pub fn chain_values(content_ids: &[String]) -> (String, Vec<String>) {
    let mut c: Option<[u8; 32]> = None;
    let mut steps = Vec::new();
    for id in content_ids {
        let prefix = &id[..3.min(id.len())]; // "sy_" 等 3 字符
        if !hash_participates(prefix) {
            continue;
        }
        let mut hasher = Sha256::new();
        if let Some(prev) = &c {
            hasher.update(prev);
        }
        hasher.update(id.as_bytes());
        c = Some(hasher.finalize().into());
        steps.push(format!("{}{}", TYPE_ARRAY, hex(&c.unwrap())));
    }
    let chain_id = steps.last().cloned().unwrap_or_else(|| {
        // 空序列（如只有 th_ 项）——定义为空哈希
        format!("{}{}", TYPE_ARRAY, hex(&Sha256::digest(b"")))
    });
    (chain_id, steps)
}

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

/// 将请求 JSON 映射为 MappedRequest
/// provider 决定走哪个映射函数；非 JSON / 未知 provider 返回 rw_ 单件
pub fn map_request(provider: &str, body: &str, blobs: &BlobsDir) -> Option<MappedRequest> {
    let v: Value = serde_json::from_str(body).ok()?;
    if !v.is_object() {
        return None;
    }
    match provider {
        "AnthropicMessages" => map_anthropic(&v, blobs),
        "OpenAiResponses" => map_responses(&v, blobs),
        "OpenAiChatCompletions" => map_chat(&v, blobs),
        "Gemini" | "LlmGeneric" => map_gemini(&v, blobs),
        _ => map_raw(&v, blobs),
    }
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
            ids.push(make_content_id(TYPE_SYSTEM, sys, blobs));
        }
    }

    // tools → tl_（整列表）
    if let Some(tools) = v.get("tools") {
        if tools.as_array().is_some_and(|a| !a.is_empty()) {
            ids.push(make_content_id(TYPE_TOOLS, tools, blobs));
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
                    let prefix = if role == "assistant" { TYPE_RESPONSE } else { TYPE_USER };
                    ids.push(make_content_id(prefix, &Value::String(text.clone()), blobs));
                }
                Some(Value::Array(parts)) => {
                    for part in parts {
                        let pt = part.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        let prefix = match pt {
                            "thinking" | "redacted_thinking" => TYPE_THINKING,
                            "tool_use" => TYPE_TOOL_CALL,
                            "tool_result" => TYPE_TOOL_RESULT,
                            _ => if role == "assistant" { TYPE_RESPONSE } else { TYPE_USER },
                        };
                        ids.push(make_content_id(prefix, part, blobs));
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
    if let Some(input) = v.get("input") {
        match input {
            Value::String(text) => {
                ids.push(make_content_id(TYPE_USER, &Value::String(text.clone()), blobs));
            }
            Value::Array(items) => {
                for item in items {
                    let it = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    let prefix = match it {
                        "message" => {
                            let role = item.get("role").and_then(|r| r.as_str()).unwrap_or("user");
                            if role == "assistant" { TYPE_RESPONSE } else { TYPE_USER }
                        }
                        "function_call" => TYPE_TOOL_CALL,
                        "function_call_output" => TYPE_TOOL_RESULT,
                        "reasoning" => TYPE_THINKING,
                        _ => TYPE_RAW,
                    };
                    ids.push(make_content_id(prefix, item, blobs));
                }
            }
            _ => {}
        }
    }

    extract_head_fields(v, &mut head, &["instructions", "tools", "input", "model"]);

    Some(build_mapped(ids, head))
}

/// OpenAI Chat Completions → contents
fn map_chat(v: &Value, blobs: &BlobsDir) -> Option<MappedRequest> {
    let mut ids = Vec::new();
    let mut head = LisHead {
        api: "openai-chat".into(),
        transport: "http".into(),
        model: v.get("model").and_then(|m| m.as_str()).unwrap_or("").into(),
        params: Value::Object(Default::default()),
        extra: Value::Object(Default::default()),
    };

    // messages 内的 system/developer → sy_（保留原位置属性）
    // Chat Completions 的 system 在 messages 里——按顺序处理
    if let Some(msgs) = v.get("messages").and_then(|m| m.as_array()) {
        for msg in msgs {
            let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            match role {
                "system" | "developer" => {
                    // system/developer 消息 → sy_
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

    // tools → tl_
    if let Some(tools) = v.get("tools") {
        if tools.as_array().is_some_and(|a| !a.is_empty()) {
            ids.push(make_content_id(TYPE_TOOLS, tools, blobs));
        }
    }

    extract_head_fields(v, &mut head, &["messages", "tools", "model"]);

    Some(build_mapped(ids, head))
}

/// Gemini generateContent → contents（含 agy 信封解包）
fn map_gemini(v: &Value, blobs: &BlobsDir) -> Option<MappedRequest> {
    // agy/cloudcode 信封：顶层有 request 字段
    let (inner, envelope) = if v.get("request").is_some_and(|r| r.is_object()) {
        (v.get("request").unwrap(), Some(v.clone()))
    } else {
        (v, None)
    };

    let mut ids = Vec::new();
    let model = envelope
        .as_ref()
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
    if let Some(si) = inner.get("systemInstruction").or_else(|| inner.get("system_instruction")) {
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
            let role = content.get("role").and_then(|r| r.as_str()).unwrap_or("user");
            if let Some(parts) = content.get("parts").and_then(|p| p.as_array()) {
                for part in parts {
                    let prefix = if part.get("functionCall").is_some() {
                        TYPE_TOOL_CALL
                    } else if part.get("functionResponse").is_some() {
                        TYPE_TOOL_RESULT
                    } else if part.get("thought").and_then(|t| t.as_bool()).unwrap_or(false) {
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
    if let Some(gc) = inner.get("generationConfig").or_else(|| inner.get("generation_config")) {
        head.params = gc.clone();
    }

    // 信封外层字段 → extra
    if let Some(env) = &envelope {
        if let Some(obj) = env.as_object() {
            let mut extra = serde_json::Map::new();
            extra.insert("envelope".into(), Value::Object(obj.clone()));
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

// ――― 辅助 ―――

/// 提取 head 字段（非映射的顶层键 → params / extra）
fn extract_head_fields(v: &Value, head: &mut LisHead, skip: &[&str]) {
    if let Some(obj) = v.as_object() {
        let mut params = serde_json::Map::new();
        let mut extra = serde_json::Map::new();
        let param_keys = [
            "temperature", "max_tokens", "top_p", "stop", "stream",
            "max_output_tokens", "reasoning", "store", "metadata",
            "generationConfig", "generation_config", "thinkingConfig",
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
    let chain_m1 = if n >= 2 { steps[n - 2].clone() } else { String::new() };

    MappedRequest {
        content_ids: ids,
        chain_id,
        mount_candidates,
        chain_m1,
        head,
    }
}

// ――― 测试 ―――

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn content_id_deterministic() {
        let v = json!({"text": "hello"});
        let id1 = make_content_id(TYPE_USER, &v, &BlobsDir::default());
        let id2 = make_content_id(TYPE_USER, &v, &BlobsDir::default());
        assert_eq!(id1, id2, "同内容同类型 → 同 ID");
        assert!(id1.starts_with("ur_"));
        assert_eq!(id1.len(), 67, "定长 67 字符");
    }

    #[test]
    fn type_participates_in_hash() {
        assert!(hash_participates(TYPE_USER));
        assert!(hash_participates(TYPE_SYSTEM));
        assert!(!hash_participates(TYPE_THINKING), "th_ 跳过");
    }

    #[test]
    fn chain_th_skip() {
        // 带 th_ 和不带 th_ 的序列 → 同一 chain_id
        let with_th = vec![
            "ur_abc".to_string(),
            "th_think".to_string(),
            "tc_call".to_string(),
        ];
        let without_th = vec![
            "ur_abc".to_string(),
            "tc_call".to_string(),
        ];
        let (id1, _) = chain_values(&with_th);
        let (id2, _) = chain_values(&without_th);
        assert_eq!(id1, id2, "th_ 跳过 → 带不带思维链同一链");
    }

    #[test]
    fn chain_incremental() {
        let ids = vec!["ur_a".to_string(), "tc_b".to_string(), "tr_c".to_string()];
        let (id_full, steps_full) = chain_values(&ids);
        let (id_prefix, _) = chain_values(&ids[..2]);
        assert_eq!(steps_full[1], id_prefix, "前缀链值 = 截断序列的链值");
        assert_ne!(id_full, id_prefix);
    }

    #[test]
    fn anthropic_mapping() {
        let body = json!({
            "model": "claude-sonnet-5-5",
            "system": "You are a coding agent",
            "tools": [{"name": "grep", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "find main"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "let me search"},
                    {"type": "tool_use", "id": "t1", "name": "grep", "input": {"q": "main"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "t1", "content": "src/main.rs"}
                ]}
            ]
        });
        let req = map_anthropic(&body, &BlobsDir::default()).unwrap();
        // sy_ + tl_ + ur_ + th_ + tc_ + tr_ = 6 items
        assert_eq!(req.content_ids.len(), 6);
        assert!(req.content_ids[0].starts_with("sy_"));
        assert!(req.content_ids[1].starts_with("tl_"));
        assert!(req.content_ids[2].starts_with("ur_"));
        assert!(req.content_ids[3].starts_with("th_"));
        assert!(req.content_ids[4].starts_with("tc_"));
        assert!(req.content_ids[5].starts_with("tr_"));
        assert_eq!(req.head.model, "claude-sonnet-5-5");
        // th_ 跳过 → 链值只算 5 个非 th_ 项
        // mount_candidates 应有 4 个（去掉自己的）
        assert_eq!(req.mount_candidates.len(), 4);
    }

    #[test]
    fn gemini_envelope() {
        let body = json!({
            "model": "gemini-4-carbon-medium",
            "project": "test",
            "request": {
                "systemInstruction": {"parts": [{"text": "你是 agy"}]},
                "contents": [
                    {"role": "user", "parts": [{"text": "hello"}]},
                    {"role": "model", "parts": [
                        {"thought": true, "text": "thinking..."},
                        {"functionCall": {"name": "read", "args": {"path": "x"}}}
                    ]}
                ]
            }
        });
        let req = map_gemini(&body, &BlobsDir::default()).unwrap();
        assert!(req.content_ids[0].starts_with("sy_"));
        assert!(req.content_ids[1].starts_with("ur_"));
        assert!(req.content_ids[2].starts_with("th_"));
        assert!(req.content_ids[3].starts_with("tc_"));
        assert_eq!(req.head.model, "gemini-4-carbon-medium");
        assert!(req.head.extra.get("envelope").is_some());
    }

    #[test]
    fn responses_mapping() {
        let body = json!({
            "model": "gpt-6.1-sol",
            "instructions": "You are Codex",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "fix test"}]},
                {"type": "reasoning", "summary": [{"type": "summary_text", "text": "run test"}]},
                {"type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok"}
            ]
        });
        let req = map_responses(&body, &BlobsDir::default()).unwrap();
        assert!(req.content_ids[0].starts_with("sy_"));
        assert!(req.content_ids[1].starts_with("ur_"));
        assert!(req.content_ids[2].starts_with("th_"));
        assert!(req.content_ids[3].starts_with("tc_"));
        assert!(req.content_ids[4].starts_with("tr_"));
    }

    #[test]
    fn chat_mapping() {
        let body = json!({
            "model": "qwen4-max",
            "messages": [
                {"role": "system", "content": "You are helpful"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "", "tool_calls": [
                    {"id": "t1", "function": {"name": "search", "arguments": "{\"q\":\"x\"}"}}
                ]},
                {"role": "tool", "content": "result"}
            ],
            "tools": [{"type": "function", "function": {"name": "search"}}]
        });
        let req = map_chat(&body, &BlobsDir::default()).unwrap();
        assert!(req.content_ids[0].starts_with("sy_"));
        assert!(req.content_ids[1].starts_with("ur_"));
        assert!(req.content_ids[2].starts_with("tc_"));
        assert!(req.content_ids[3].starts_with("tr_"));
    }
}

