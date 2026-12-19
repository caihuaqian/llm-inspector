//! 识别结果类型与采样分类键。
//!
//! 107 号之前这里还有一份写死的官方端点清单（host + path → 协议）。那份清单已经搬进
//! `~/.llm-inspector/routes.json` 的默认规则，用户看得见、改得动；协议按请求体形状
//! 当场判，见 [`crate::arbitrate`]。本文件只剩数据类型，不留任何 URL 分支。

/// 识别结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provider {
    AnthropicMessages,
    OpenAiResponses,
    OpenAiChatCompletions,
    /// Gemini generateContent（含 cloudcode 冒号端点与 body 形状分中）
    Gemini,
    /// 69 号：body 六键命中但四家形状都不认领——"不认识的 LLM 请求"。
    /// 落 generic_calls 薄行 + 采样取证，不进 calls、不参与用量统计
    LlmGeneric,
    /// 未识别：A11 月度采样的候选
    Unknown,
}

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
