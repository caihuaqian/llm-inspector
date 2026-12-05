//! Provider 识别（13 号，2026-12-04 照抄 claude-tap 多层检测）。
//!
//! 三层递降（QA-04 六层漏斗的精简版，适配旁路架构——无权拒绝只分档）：
//!
//! - **层 1** 精确 host+path：已知大厂端点 → 直接定协议
//! - **层 2** 标准路径 on 任意 host：`/v1/messages`、`/v1/chat/completions`、
//!   `/v1/responses`、`/v1/completions` → 兼容网关/代理/自部署（vLLM/LiteLLM 等）
//! - **层 3** body 指纹（QA-04 层⑤）：路径不认识时查请求体——含六 key
//!   任意一个 → 是 LLM 调用（协议待响应侧事件形态确定，QA-04 层⑥）
//!
//! 层 3 命中但协议不明确 → 记录为 LlmGeneric（全量记录不丢证据），
//! SSE 累积器按事件形态自行分发（message_start→Anthropic 等）。
//!
//! 记录范围分档（A11）：识别为 LLM API → 全量；未识别非空 → Unknown 月度采样；
//! 非目标 → 零记录。

/// 识别结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provider {
    AnthropicMessages,
    OpenAiResponses,
    OpenAiChatCompletions,
    /// 层 3 body 指纹命中：是 LLM 调用但协议待定（响应侧事件形态裁决）
    LlmGeneric,
    /// 未识别：A11 月度采样的候选
    Unknown,
}

/// 按 host + path 判定 provider（层 1 + 层 2）。
///
/// 层 2 是 claude-tap `ALLOWED_PATH_PREFIXES` 的等价物：
/// 标准路径出现在**任意 host** 上即按对应协议处理（OpenAI/Anthropic 兼容
/// 网关的通用行为——vLLM、LiteLLM、one-api、OpenRouter 等全走这条路）。
pub fn detect_provider(host: &str, path: &str) -> Provider {
    let host = host.to_ascii_lowercase();
    let path = path.split('?').next().unwrap_or(path);
    let path = path.strip_suffix('/').unwrap_or(path);

    // 层 1：精确 host+path（已知大厂）
    if host == "api.anthropic.com" && path.starts_with("/v1/messages") {
        return Provider::AnthropicMessages;
    }
    if host == "api.openai.com" && path.starts_with("/v1/responses") {
        return Provider::OpenAiResponses;
    }
    if host == "chatgpt.com" && path.contains("/codex/responses") {
        return Provider::OpenAiResponses;
    }
    if host == "api.openai.com" && path.starts_with("/v1/chat/completions") {
        return Provider::OpenAiChatCompletions;
    }

    // 层 2：标准路径 on 任意 host + 任意前缀（兼容网关/代理/BigModel 等）
    // 用 contains 而非 starts_with——代理路径如 /api/anthropic/v1/messages 也命中
    if path.contains("/v1/messages") {
        return Provider::AnthropicMessages;
    }
    if path.contains("/v1/responses") {
        return Provider::OpenAiResponses;
    }
    if path.contains("/v1/chat/completions") || path.contains("/v1/completions") {
        return Provider::OpenAiChatCompletions;
    }
    if path.contains("/v1/complete") {
        return Provider::AnthropicMessages;
    }
    // Gemini 冒号风格（claude-tap 层② 的 :generateContent 处理）
    if path.starts_with("/v1beta/models") || path.starts_with("/v1alpha/models") {
        return Provider::LlmGeneric; // Gemini——v1 不实现累积器，层 4 事件裁决
    }
    // 冒号方法泛化（2026-12-05 agy 实测）：cloudcode 系走
    // /v1internal:generateContent——版本段各异，按方法名判定更稳
    // （generateContent 是 Gemini 语义动词，非 LLM 端点不会用）
    if path.contains(":generateContent") || path.contains(":streamGenerateContent") {
        return Provider::LlmGeneric;
    }

    Provider::Unknown
}

/// 层 3：body 指纹——请求体含六 key 任意一个即判为 LLM 调用（QA-04 层⑤）。
///
/// 六 key 是跨五家（Anthropic/OpenAI Responses/Chat Completions/Gemini/Bedrock）
/// 通用的"LLM 请求指纹"——非 LLM API 的 POST body 不会恰好有这些 key。
/// 还检查嵌套 `{"request": {...}}` 包装（适配网关格式，claude-tap :263-264）。
pub fn detect_by_body(body: &[u8]) -> Option<Provider> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    let obj = v.as_object()?;

    // 直接命中
    for key in BODY_FINGERPRINT_KEYS {
        if obj.contains_key(*key) {
            return Some(Provider::LlmGeneric);
        }
    }

    // 嵌套 {"request": {...}} 包装（某些网关）
    if let Some(inner) = obj.get("request").and_then(|r| r.as_object()) {
        for key in BODY_FINGERPRINT_KEYS {
            if inner.contains_key(*key) {
                return Some(Provider::LlmGeneric);
            }
        }
    }

    None
}

/// QA-04 层⑤ 的六 key body 指纹（跨五家通用）。
const BODY_FINGERPRINT_KEYS: &[&str] = &[
    "system",
    "messages",
    "instructions",
    "input",
    "contents",
    "system_instruction",
];

/// A11 采样分类键：`YYYY-MM|host|path`（忽略 query/fragment）。
pub fn unknown_sample_key(now_ms: u64, host: &str, path: &str) -> String {
    let days = now_ms / 86_400_000;
    let month = days / 30;
    let path = path.split('?').next().unwrap_or(path);
    format!("{month}|{host}|{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer1_known_hosts() {
        assert_eq!(
            detect_provider("api.anthropic.com", "/v1/messages?beta=true"),
            Provider::AnthropicMessages
        );
        assert_eq!(
            detect_provider("chatgpt.com", "/backend-api/codex/responses"),
            Provider::OpenAiResponses
        );
        assert_eq!(
            detect_provider("api.openai.com", "/v1/responses"),
            Provider::OpenAiResponses
        );
        assert_eq!(
            detect_provider("api.openai.com", "/v1/chat/completions"),
            Provider::OpenAiChatCompletions
        );
    }

    #[test]
    fn layer2_standard_path_on_any_host() {
        // 兼容网关/自部署——路径认识就行，host 无所谓
        assert_eq!(
            detect_provider("gateway.mycompany.com", "/v1/chat/completions"),
            Provider::OpenAiChatCompletions
        );
        assert_eq!(
            detect_provider("claude-proxy.internal", "/v1/messages"),
            Provider::AnthropicMessages
        );
        assert_eq!(
            detect_provider("localhost:8000", "/v1/chat/completions"),
            Provider::OpenAiChatCompletions
        );
        assert_eq!(
            detect_provider("vllm.corp", "/v1/completions"),
            Provider::OpenAiChatCompletions
        );
        assert_eq!(
            detect_provider("llm.internal", "/v1/responses"),
            Provider::OpenAiResponses
        );
        // Gemini 冒号风格
        assert_eq!(
            detect_provider("gemini-proxy.com", "/v1beta/models/gemini:generateContent"),
            Provider::LlmGeneric
        );
    }

    #[test]
    fn layer3_body_fingerprint() {
        // 标准 Anthropic 形态
        assert_eq!(
            detect_by_body(br#"{"model":"claude","system":"you are...","messages":[]}"#),
            Some(Provider::LlmGeneric)
        );
        // OpenAI Responses
        assert_eq!(
            detect_by_body(br#"{"model":"gpt","instructions":"...","input":[]}"#),
            Some(Provider::LlmGeneric)
        );
        // 嵌套网关包装
        assert_eq!(
            detect_by_body(br#"{"request":{"messages":[{"role":"user"}]}}"#),
            Some(Provider::LlmGeneric)
        );
        // 非 LLM body → None
        assert_eq!(
            detect_by_body(br#"{"username":"admin","password":"x"}"#),
            None
        );
        assert_eq!(detect_by_body(br#"{"items":[1,2,3],"total":10}"#), None);
        // 垃圾字节 → None
        assert_eq!(detect_by_body(b"\x00\x01"), None);
    }

    #[test]
    fn unknown_paths_fall_through() {
        assert_eq!(
            detect_provider("www.baidu.com", "/abc?x=1"),
            Provider::Unknown
        );
        assert_eq!(
            detect_provider("npm-registry.com", "/-/npm/some-package"),
            Provider::Unknown
        );
    }

    #[test]
    fn a11_key_semantics() {
        assert_eq!(
            unknown_sample_key(0, "b.com", "/abc?deb=efg"),
            unknown_sample_key(0, "b.com", "/abc?foo=123")
        );
        assert_ne!(
            unknown_sample_key(0, "b.com", "/abc"),
            unknown_sample_key(45 * 86_400_000, "b.com", "/abc")
        );
    }
}

#[cfg(test)]
mod cloudcode_tests {
    use super::*;

    /// 2026-12-05 agy 实测：cloudcode 端点 /v1internal:* 此前判 Unknown
    /// （samples 有样本但 calls 不入库）。
    #[test]
    fn cloudcode_colon_endpoints_detected() {
        assert_eq!(
            detect_provider("daily-cloudcode-pa.googleapis.com", "/v1internal:generateContent"),
            Provider::LlmGeneric
        );
        assert_eq!(
            detect_provider("daily-cloudcode-pa.googleapis.com", "/v1internal:streamGenerateContent?alt=sse"),
            Provider::LlmGeneric
        );
        // 非生成端点仍是 Unknown（fetchConfig 等外围）
        assert_eq!(
            detect_provider("aicode.googleapis.com", "/v1alpha:fetchConfig"),
            Provider::Unknown
        );
    }
}
