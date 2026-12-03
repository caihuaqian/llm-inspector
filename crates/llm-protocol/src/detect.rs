//! Provider 识别（13 号）：host/path 特征 + 自定义 endpoint。
//!
//! 记录范围分档（A11）：识别为 LLM API → 全量；未识别非空 → Unknown 月度采样
//! （分类键 = 月份 + host + path，忽略 query/fragment）；非目标 → 零记录。
//! 采样的配额与存储由 14 号落地，本模块只负责分类判定。

/// 识别结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provider {
    AnthropicMessages,
    OpenAiResponses,
    OpenAiChatCompletions,
    /// 未识别：A11 月度采样的候选
    Unknown,
}

/// 自定义 endpoint 追加表（静态注册；15/16 号可暴露为配置）。
const EXTRA_ANTHROPIC: &[(&str, &str)] = &[];
const EXTRA_OPENAI: &[(&str, &str)] = &[];

fn host_matches(host: &str, patterns: &[(&str, &str)]) -> bool {
    patterns.iter().any(|(h, _)| host == *h)
}

/// 按 host + path 判定 provider。
///
/// - Anthropic Messages：`api.anthropic.com` `/v1/messages*`（Bedrock/Vertex 前缀
///   归 Unknown 采样——v1 不做 Arn/区域归一化，A11 第一版语义）
/// - OpenAI Responses：`api.openai.com` `/v1/responses*`、`chatgpt.com`
///   `/backend-api/codex/responses*`（Codex 实测路径）
/// - Chat Completions：`api.openai.com` `/v1/chat/completions*` 及兼容端点
pub fn detect_provider(host: &str, path: &str) -> Provider {
    let host = host.to_ascii_lowercase();
    let path = path.split('?').next().unwrap_or(path);
    let path = path.strip_suffix('/').unwrap_or(path);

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
    // 兼容网关常见形态：任意 host 的 /v1/chat/completions（OpenAI 兼容层）
    if path == "/v1/chat/completions" {
        return Provider::OpenAiChatCompletions;
    }
    if host_matches(&host, EXTRA_ANTHROPIC) && path.starts_with("/v1/messages") {
        return Provider::AnthropicMessages;
    }
    if host_matches(&host, EXTRA_OPENAI) && path.starts_with("/v1/responses") {
        return Provider::OpenAiResponses;
    }
    Provider::Unknown
}

/// A11 采样分类键：`YYYY-MM|host|path`（忽略 query/fragment）。
pub fn unknown_sample_key(now_ms: u64, host: &str, path: &str) -> String {
    // 无 chrono：用库-free 的月份近似（days/30）——14 号换 chrono 或 time 精确化
    let days = now_ms / 86_400_000;
    let month = days / 30;
    let path = path.split('?').next().unwrap_or(path);
    format!("{month}|{host}|{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_providers() {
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
        // OpenAI 兼容网关
        assert_eq!(
            detect_provider("gateway.internal", "/v1/chat/completions"),
            Provider::OpenAiChatCompletions
        );
    }

    #[test]
    fn unknown_and_a11_key() {
        assert_eq!(
            detect_provider("www.baidu.com", "/abc?x=1"),
            Provider::Unknown
        );
        // 同类去重：query 不同 → 同键（A11 验收场景 1）
        assert_eq!(
            unknown_sample_key(0, "b.com", "/abc?deb=efg"),
            unknown_sample_key(0, "b.com", "/abc?foo=123")
        );
        // 跨月采样：不同月份 → 不同键（A11 验收场景 2）
        assert_ne!(
            unknown_sample_key(0, "b.com", "/abc"),
            unknown_sample_key(45 * 86_400_000, "b.com", "/abc")
        );
    }
}
