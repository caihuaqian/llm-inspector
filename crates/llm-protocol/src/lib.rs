//! # llm-protocol
//!
//! LLM 协议层（13 号）。§16 的 `LlmProtocol` trait 落地 + 三协议实现：
//!
//! - [`sse`]：SSE 字节流重组（§14 五条要求；claude-tap SSEReassembler 的 Rust 转世）
//! - [`anthropic`]：Anthropic Messages 累积器
//! - [`openai`]：OpenAI Responses（含 Codex 空 output 实况）+ Chat Completions
//! - [`detect`]：provider 识别（host/path 特征 + 自定义 endpoint）
//!
//! Unknown 月度采样（A11）的入口在 detect；记录粒度（A03：HTTP 按请求对、
//! WS 按调用标识）由 14 号的存储层聚合。所有累积器防御式——畸形事件
//! 计入 parser_errors，绝不 panic（A05：Raw 已在管道侧保存）。

pub mod anthropic;
pub mod detect;
pub mod gemini;
pub mod openai;
pub mod canonical;
pub mod sse;

pub use anthropic::{AnthropicAccumulator, AnthropicResponse};
pub use detect::{Provider, detect_by_body, detect_provider};
pub use gemini::{GeminiAccumulator, GeminiResponse};
pub use openai::{ChatCompletionsAccumulator, OpenAiResponse, ResponsesAccumulator};
pub use canonical::{
    chain_values, hash_participates, make_content_id, map_request,
    LisCall, LisHead, LisMessage, MappedRequest,
    TYPE_ARRAY, TYPE_RAW, TYPE_RESPONSE, TYPE_SYSTEM, TYPE_THINKING, TYPE_TOOL_CALL,
    TYPE_TOOL_RESULT, TYPE_TOOLS, TYPE_USER,
};
pub use sse::{SseEvent, SseParser};
