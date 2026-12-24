//! Anthropic Messages 协议累积器（13 号）。
//!
//! 参照 refs/claude-tap `sse.py::_accumulate`（research/04 §1）Rust 重写：
//! message_start → content_block_{start,delta,stop}（index 定位；
//! `_partial_json` 终态 json.loads，失败保留原文）→ message_delta（顶层+usage 增量）。
//! 防御式：任何畸形事件不炸（记 parser_errors，A05：Raw 已在管道侧保存）。

use serde_json::{Value, json};

use crate::sse::SseEvent;
use llm_inspector_trace_model::Usage;

/// 一次 Anthropic 流式响应的重组结果。
#[derive(Debug, Default, Clone)]
pub struct AnthropicResponse {
    pub snapshot: Value,
    pub usage: Usage,
    pub parser_errors: u32,
}

#[derive(Debug, Default)]
pub struct AnthropicAccumulator {
    resp: AnthropicResponse,
}

impl AnthropicAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, ev: &SseEvent) {
        let result = self.try_feed(ev);
        if result.is_err() {
            self.resp.parser_errors += 1;
        }
    }

    /// 消化官方非流式（`stream: false`）完整 JSON `Message` 响应。
    pub fn feed_json(&mut self, data: &Value) {
        let Some(obj) = data.as_object() else {
            return;
        };
        if !(obj.contains_key("content")
            || obj.contains_key("stop_reason")
            || obj.contains_key("usage"))
        {
            return;
        }
        self.resp.snapshot = data.clone();
        self.absorb_usage(data);
    }

    fn try_feed(&mut self, ev: &SseEvent) -> Result<(), String> {
        let data = ev.data.as_object().ok_or("非对象 data")?;
        match ev.event.as_str() {
            "message_start" => {
                if let Some(m) = data.get("message") {
                    self.resp.snapshot = m.clone();
                    self.absorb_usage(m);
                }
            }
            "content_block_start" => {
                let idx = data.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let block = data.get("content_block").cloned().unwrap_or(json!({}));
                let content = self
                    .resp
                    .snapshot
                    .as_object_mut()
                    .ok_or("无 snapshot")?
                    .entry("content")
                    .or_insert_with(|| Value::Array(Vec::new()));
                let arr = content.as_array_mut().ok_or("content 非数组")?;
                while arr.len() <= idx {
                    arr.push(json!({}));
                }
                arr[idx] = block;
            }
            "content_block_delta" => {
                let idx = data.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = data.get("delta").cloned().unwrap_or(json!({}));
                let dtype = delta.get("type").and_then(Value::as_str).unwrap_or("");
                let arr = self
                    .resp
                    .snapshot
                    .get_mut("content")
                    .and_then(Value::as_array_mut)
                    .ok_or("无 content")?;
                let block = arr.get_mut(idx).ok_or("index 越界")?;
                let obj = block.as_object_mut().ok_or("block 非对象")?;
                match dtype {
                    "text_delta" => {
                        let t = delta.get("text").and_then(Value::as_str).unwrap_or("");
                        let cur = obj.get("text").and_then(Value::as_str).unwrap_or("");
                        obj.insert("text".into(), json!(cur.to_string() + t));
                    }
                    "thinking_delta" => {
                        let t = delta.get("thinking").and_then(Value::as_str).unwrap_or("");
                        let cur = obj.get("thinking").and_then(Value::as_str).unwrap_or("");
                        obj.insert("thinking".into(), json!(cur.to_string() + t));
                        if let Some(sig) = delta.get("signature") {
                            obj.insert("signature".into(), sig.clone());
                        }
                    }
                    "input_json_delta" => {
                        let t = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let cur = obj
                            .get("_partial_json")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        obj.insert("_partial_json".into(), json!(cur.to_string() + t));
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let idx = data.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let arr = self
                    .resp
                    .snapshot
                    .get_mut("content")
                    .and_then(Value::as_array_mut)
                    .ok_or("无 content")?;
                if let Some(block) = arr.get_mut(idx) {
                    if let Some(obj) = block.as_object_mut() {
                        if let Some(Value::String(p)) = obj.remove("_partial_json") {
                            // 失败保留原文（research/04 边界：partial JSON 终态不完整）
                            let parsed =
                                serde_json::from_str::<Value>(&p).unwrap_or(Value::String(p));
                            obj.insert("input".into(), parsed);
                        }
                    }
                }
            }
            "message_delta" => {
                if let Some(delta) = data.get("delta").and_then(Value::as_object) {
                    let snap = self.resp.snapshot.as_object_mut().ok_or("无 snapshot")?;
                    for (k, v) in delta {
                        snap.insert(k.clone(), v.clone());
                    }
                }
                if let Some(usage) = data.get("usage") {
                    self.absorb_usage(&json!({"usage": usage.clone()}));
                }
            }
            "message_stop" | "ping" | "error" => {}
            _ => {}
        }
        Ok(())
    }

    fn absorb_usage(&mut self, wrapper: &Value) {
        let Some(u) = wrapper.get("usage").and_then(Value::as_object) else {
            return;
        };
        let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        self.resp.usage.input_tokens = g("input_tokens");
        self.resp.usage.output_tokens = g("output_tokens");
        self.resp.usage.cache_read_input_tokens = g("cache_read_input_tokens");
        self.resp.usage.cache_creation_input_tokens = g("cache_creation_input_tokens");
        self.resp.usage.cache_read_in_input = false; // Anthropic 独立桶
    }

    pub fn finish(self) -> AnthropicResponse {
        self.resp
    }
}

/// 请求侧识别要点（Plan §16：system/messages/tools/tool_choice/thinking/metadata/usage/cache）。
pub fn parse_request(body: &Value) -> Value {
    // v1：整体保留为 request 语义（14 号抽取字段进 trace-model；不过度抽象）
    body.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseParser;

    fn run_sse(text: &str) -> AnthropicResponse {
        let mut parser = SseParser::new();
        let mut acc = AnthropicAccumulator::new();
        // 逐字节喂入以验证任意切割
        for b in text.bytes() {
            for ev in parser.feed(&[b]) {
                acc.feed(&ev);
            }
        }
        for ev in parser.finish() {
            acc.feed(&ev);
        }
        acc.finish()
    }

    #[test]
    fn full_stream_reconstruction() {
        let resp = run_sse(concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n\n",
            "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"你\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"好\"}}\n\n",
            "event: content_block_stop\ndata: {\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"bash\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"ls\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"index\":1}\n\n",
            "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":42}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ));
        let content = resp.snapshot["content"].as_array().unwrap();
        assert_eq!(content[0]["text"], "你好");
        assert_eq!(content[1]["input"], serde_json::json!({"cmd": "ls"}));
        assert_eq!(resp.snapshot["stop_reason"], "tool_use");
        assert_eq!(resp.usage.output_tokens, 42);
        assert_eq!(resp.parser_errors, 0);
    }

    #[test]
    fn thinking_with_signature() {
        let resp = run_sse(concat!(
            "event: message_start\ndata: {\"message\":{\"content\":[]}}\n\n",
            "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"深\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"思\",\"signature\":\"sig1\"}}\n\n",
            "event: message_stop\ndata: {}\n\n",
        ));
        let b = &resp.snapshot["content"][0];
        assert_eq!(b["thinking"], "深思");
        assert_eq!(b["signature"], "sig1");
    }

    #[test]
    fn malformed_does_not_panic() {
        let mut parser = SseParser::new();
        let mut acc = AnthropicAccumulator::new();
        for ev in parser.feed(b"event: message_delta\ndata: [broken\n\n") {
            acc.feed(&ev);
        }
        let resp = acc.finish();
        assert_eq!(resp.parser_errors, 1);
    }

    #[test]
    fn partial_json_failure_keeps_raw() {
        let resp = run_sse(concat!(
            "event: message_start\ndata: {\"message\":{\"content\":[]}}\n\n",
            "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"tool_use\"}}\n\n",
            "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{不完整\"}}\n\n",
            "event: content_block_stop\ndata: {\"index\":0}\n\n",
        ));
        assert_eq!(
            resp.snapshot["content"][0]["input"],
            serde_json::json!("{不完整")
        );
    }

    #[test]
    fn non_sse_json_message() {
        let mut acc = AnthropicAccumulator::new();
        acc.feed_json(&json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4",
            "content": [{"type": "text", "text": "hello"}],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 120,
                "output_tokens": 15,
                "cache_read_input_tokens": 80,
                "cache_creation_input_tokens": 20
            }
        }));
        let r = acc.finish();
        assert_eq!(r.parser_errors, 0);
        assert_eq!(r.snapshot["stop_reason"], "end_turn");
        assert_eq!(r.snapshot["content"][0]["text"], "hello");
        assert_eq!(r.usage.input_tokens, 120);
        assert_eq!(r.usage.output_tokens, 15);
        assert_eq!(r.usage.cache_read_input_tokens, 80);
        assert_eq!(r.usage.cache_creation_input_tokens, 20);
        assert!(!r.usage.cache_read_in_input);
    }
}
