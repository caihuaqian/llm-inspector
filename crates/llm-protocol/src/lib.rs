//! # llm-protocol
//!
//! LLM 协议层（13 号工单实现）。接口签名见 `docs/05-architecture-decision.md` §四：
//!
//! ```rust,ignore
//! pub trait LlmProtocol: Send {
//!     fn detect(flow: &HttpFlowMeta) -> DetectionScore;   // 支持自定义 endpoint
//!     fn parse_request(&mut self, req: &RequestMeta) -> Result<LlmRequest>;
//!     fn consume_response_event(&mut self, ev: &StreamEvent) -> Result<()>;
//!     fn finish(self) -> Result<LlmResponse>;             // 携带完整性
//! }
//! ```
//!
//! 记录粒度（A03）：HTTP 按请求/响应对；WS 按调用标识关联。
//! Unknown → 月度采样（A11，分类键 = 月份 + host + path）。
//! 实现注意项（research/04）：Responses `completed` 可能带空 output；`[DONE]` 哨兵；
//! `input_json_delta` 终止时不完整 JSON 保留原文；解析失败不阻止 Raw 保存（A05）。
