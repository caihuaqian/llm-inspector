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
pub mod arbitrate;
pub mod canonical;
pub mod chain;
pub mod detect;
pub mod gemini;
pub mod openai;
pub mod refs;
pub mod response_map;
pub mod responses_norm;
pub mod sse;

pub use anthropic::{AnthropicAccumulator, AnthropicResponse};
pub use arbitrate::{
    Hints, Outcome, arbitrate_llm_provider, arbitrate_llm_value, peek_response_protocol,
};
pub use canonical::{
    LisCall, LisHead, LisMessage, MappedRequest, TYPE_ARRAY, TYPE_RAW, TYPE_RESPONSE, TYPE_SYSTEM,
    TYPE_THINKING, TYPE_TOOL_CALL, TYPE_TOOL_RESULT, TYPE_TOOLS, TYPE_USER, hash_participates,
    make_content_id, map_request, map_request_value_with_transport, map_request_with_transport,
};
pub use chain::{chain_values, chain_values_with_seed, decode_chain_digest};
pub use detect::{Provider, unknown_sample_key};
pub use gemini::{GeminiAccumulator, GeminiResponse};
pub use openai::{
    ChatCompletionsAccumulator, OpenAiResponse, ResponsesAccumulator, is_responses_terminal_event,
};
pub use refs::{RequestRefs, extract_request_refs, extract_response_ref};
pub use responses_norm::{map_responses_output_ids, normalize_responses_item};
pub use sse::{SseEvent, SseParser};
