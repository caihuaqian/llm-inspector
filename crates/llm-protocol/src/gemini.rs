//! Gemini 协议累积器（13 号补齐——用户真机 agy 触发）。
//!
//! 参照 refs/claude-tap `sse.py::Gemini`（:389-495）Rust 重写。
//! Gemini 流式响应是裸 JSON 对象流（非 SSE event 格式）：
//! - 每个 chunk 有 `candidates[0].content.parts[].text`
//! - 最终 chunk 有 `usageMetadata`
//! - thinking 部分带 `thought: true` 标记

use serde_json::{Value, json};

use crate::sse::SseEvent;
use llm_inspector_trace_model::Usage;

#[derive(Debug, Default, Clone)]
pub struct GeminiResponse {
    pub snapshot: Value,
    pub usage: Usage,
    pub parser_errors: u32,
}

#[derive(Debug, Default)]
pub struct GeminiAccumulator {
    resp: GeminiResponse,
}

impl GeminiAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, ev: &SseEvent) {
        if self.try_feed(ev).is_err() {
            self.resp.parser_errors += 1;
        }
    }

    /// 消化官方非流式（`:generateContent`）完整 JSON 响应（含 CloudCode `response` 信封）。
    pub fn feed_json(&mut self, data: &Value) {
        if Self::gemini_payload(data).is_none() {
            return;
        }
        let ev = SseEvent {
            event: "message".into(),
            data: data.clone(),
        };
        self.feed(&ev);
    }

    fn try_feed(&mut self, ev: &SseEvent) -> Result<(), String> {
        // Gemini 用裸 data: 帧（event="message"），payload 可能直接是 Gemini chunk
        // 或嵌套在 response 字段里
        let payload = Self::gemini_payload(&ev.data).ok_or("非 Gemini chunk")?;

        // 初始化 snapshot
        if !self.resp.snapshot.is_object() {
            self.resp.snapshot = json!({"candidates": []});
        }

        // 顶层字段（除 candidates/usageMetadata 外直接覆盖）
        if let Some(obj) = payload.as_object() {
            let snap = self.resp.snapshot.as_object_mut().unwrap();
            for (k, v) in obj {
                if k != "candidates" && k != "usageMetadata" {
                    snap.insert(k.clone(), v.clone());
                }
            }
        }

        // candidates 合并
        if let Some(candidates) = payload.get("candidates").and_then(Value::as_array) {
            for (pos, candidate) in candidates.iter().enumerate() {
                self.merge_candidate(pos, candidate)?;
            }
        }

        // usage
        if let Some(usage) = payload.get("usageMetadata") {
            self.absorb_usage(usage);
            let snap = self.resp.snapshot.as_object_mut().unwrap();
            snap.insert("usageMetadata".into(), usage.clone());
        }

        // 重建 content 快照（简化版——从 candidates 提取 parts）
        self.rebuild_content();

        Ok(())
    }

    /// 探测是否为 Gemini chunk（`candidates` 或 `usageMetadata` key 存在）。
    fn gemini_payload(data: &Value) -> Option<&Value> {
        if Self::is_gemini_chunk(data) {
            return Some(data);
        }
        if let Some(resp) = data.get("response") {
            if Self::is_gemini_chunk(resp) {
                return Some(resp);
            }
            // 尾帧容忍（2026-12-05 agy 实测）：cloudcode 流末有
            // {"response":{},"traceId":…,"metadata":{safetySignals}} 收尾帧——
            // 合法协议尾部，视为空 chunk（不计 parser_errors）
            if resp.as_object().is_some_and(|o| o.is_empty()) {
                return Some(resp);
            }
        }
        None
    }

    fn is_gemini_chunk(data: &Value) -> bool {
        data.get("candidates").is_some() || data.get("usageMetadata").is_some()
    }

    fn merge_candidate(&mut self, pos: usize, candidate: &Value) -> Result<(), String> {
        let idx = candidate
            .get("index")
            .and_then(Value::as_u64)
            .unwrap_or(pos as u64) as usize;

        let snap = self.resp.snapshot.as_object_mut().unwrap();
        let candidates = snap
            .get_mut("candidates")
            .and_then(Value::as_array_mut)
            .ok_or("candidates 非数组")?;

        while candidates.len() <= idx {
            candidates.push(json!({}));
        }

        let target = candidates
            .get_mut(idx)
            .ok_or("index 越界")?
            .as_object_mut()
            .ok_or("candidate 非对象")?;

        if let Some(content) = candidate.get("content") {
            // content 特殊处理：合并 parts
            let tc = target.entry("content").or_insert(json!({"parts": []}));
            if let Some(parts_in) = content.get("parts").and_then(Value::as_array) {
                let parts_out = tc
                    .as_object_mut()
                    .ok_or("content 非对象")?
                    .entry("parts")
                    .or_insert(json!([]))
                    .as_array_mut()
                    .ok_or("parts 非数组")?;
                for part in parts_in {
                    Self::append_part(parts_out, part);
                }
            }
            // content 的其他字段覆盖
            if let Some(content_obj) = content.as_object() {
                let tco = tc.as_object_mut().unwrap();
                for (k, v) in content_obj {
                    if k != "parts" {
                        tco.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        // candidate 层的其他字段（finishReason/index/safetyRatings…）一律覆盖
        // （2026-12-05 agy 实测修：content 分支曾把 finishReason 扔掉——
        //   末帧 {content, finishReason:"STOP"} 走 content 分支导致 stop 丢失）
        if let Some(cand_obj) = candidate.as_object() {
            for (k, v) in cand_obj {
                if k != "content" {
                    target.insert(k.clone(), v.clone());
                }
            }
        }
        Ok(())
    }

    /// 追加 part：连续的纯文本 part 合并（claude-tap `_append_gemini_part` 语义）。
    fn append_part(parts: &mut Vec<Value>, part: &Value) {
        let is_mergeable = |p: &Value| -> bool {
            p.get("text").is_some()
                && p.as_object()
                    .map(|o| o.keys().all(|k| k == "text" || k == "thought"))
                    .unwrap_or(false)
        };

        if is_mergeable(part) {
            if let Some(last) = parts.last_mut() {
                if is_mergeable(last) {
                    let same_thought = last.get("thought") == part.get("thought");
                    if same_thought {
                        let cur = last
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let add = part.get("text").and_then(Value::as_str).unwrap_or("");
                        if let Some(obj) = last.as_object_mut() {
                            obj.insert("text".into(), json!(cur + add));
                        }
                        return;
                    }
                }
            }
        }
        parts.push(part.clone());
    }

    fn absorb_usage(&mut self, usage: &Value) {
        let g = |k: &str, keys: &[&str]| -> u64 {
            for key in keys {
                if let Some(v) = usage.get(*key).and_then(Value::as_u64) {
                    if v > 0 {
                        return v;
                    }
                }
            }
            0
        };
        self.resp.usage.input_tokens =
            g("", &["promptTokenCount", "input_tokens", "prompt_tokens"]);
        self.resp.usage.output_tokens = g(
            "",
            &["candidatesTokenCount", "output_tokens", "completion_tokens"],
        ) + g("", &["thoughtsTokenCount"]); // Gemini reasoning tokens 计入 output（usage.py 矩阵）
        self.resp.usage.cache_read_input_tokens =
            g("", &["cachedContentTokenCount", "cached_tokens"]);
        self.resp.usage.cache_read_in_input = self.resp.usage.cache_read_input_tokens > 0;
    }

    fn rebuild_content(&mut self) {
        let parts: Vec<Value> = self
            .resp
            .snapshot
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
            .and_then(|c| c.get("content"))
            .and_then(|c| c.get("parts"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let text: String = parts
            .iter()
            .filter(|p| p.get("thought") != Some(&json!(true)))
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect();

        let thinking: String = parts
            .iter()
            .filter(|p| p.get("thought") == Some(&json!(true)))
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect();

        let snap = self.resp.snapshot.as_object_mut().unwrap();
        if !text.is_empty() {
            snap.insert("_text".into(), json!(text));
        }
        if !thinking.is_empty() {
            snap.insert("_thinking".into(), json!(thinking));
        }
    }

    pub fn finish(self) -> GeminiResponse {
        self.resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseParser;

    fn run_sse(text: &str) -> GeminiResponse {
        let mut parser = SseParser::new();
        let mut acc = GeminiAccumulator::new();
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
    fn gemini_stream_reconstruction() {
        let resp = run_sse(concat!(
            r#"data: {"candidates":[{"content":{"parts":[{"text":"你"}],"role":"model"},"index":0,"finishReason":null}]}"#,
            "\n\n",
            r#"data: {"candidates":[{"content":{"parts":[{"text":"好"}],"role":"model"},"index":0}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":2,"thoughtsTokenCount":3}}"#,
            "\n\n",
        ));
        let text = resp
            .snapshot
            .get("_text")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert_eq!(text, "你好");
        assert_eq!(resp.usage.input_tokens, 10);
        assert_eq!(resp.usage.output_tokens, 5); // 2 + 3 thoughts
        assert_eq!(resp.parser_errors, 0);
    }

    #[test]
    fn gemini_thinking_and_text_separated() {
        let sse = format!(
            "data: {}\n\ndata: {}\n\n",
            r#"{"candidates":[{"content":{"parts":[{"text":"思考中","thought":true}]},"index":0}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"答案"}]}}]}"#
        );
        let resp = run_sse(&sse);
        assert_eq!(
            resp.snapshot.get("_thinking").and_then(Value::as_str),
            Some("思考中")
        );
        assert_eq!(
            resp.snapshot.get("_text").and_then(Value::as_str),
            Some("答案")
        );
    }

    #[test]
    fn gemini_non_gemini_data_ignored() {
        let resp = run_sse("data: {\"choices\":[1]}\n\n");
        assert_eq!(resp.parser_errors, 1); // 非 Gemini chunk → 计错误
    }
}

#[cfg(test)]
mod agy_cloudcode_tests {
    use super::*;

    /// 2026-12-05 agy 实测帧序列（嵌套 response 包装 + 尾帧元数据 +
    /// finishReason 与 content 同帧）——修复前：finishReason 丢失 + 尾帧计错。
    #[test]
    fn cloudcode_nested_frames_full_lifecycle() {
        let mut acc = GeminiAccumulator::new();
        let frames = [
            r#"data: {"response": {"candidates": [{"content": {"role": "model","parts": [{"text": "你好"}]},"index": 0}],"usageMetadata": {"promptTokenCount": 10}}}"#,
            r#"data: {"response": {"candidates": [{"content": {"role": "model","parts": [{"text": "世界"}]},"index": 0,"finishReason": "STOP"}],"usageMetadata": {"candidatesTokenCount": 2}}}"#,
            r#"data: {"response": {},"traceId": "abc","metadata": {"safetySignals": {}}}"#,
        ];
        for f in frames {
            let e = crate::sse::SseEvent {
                event: String::new(),
                data: serde_json::from_str(&f[6..])
                    .unwrap_or(serde_json::Value::String(f[6..].to_string())),
            };
            acc.feed(&e);
        }
        let r = acc.finish();
        assert_eq!(r.parser_errors, 0, "尾帧（空 response+traceId）不计错");
        let stop = r.snapshot["candidates"][0]["finishReason"].as_str();
        assert_eq!(stop, Some("STOP"), "finishReason 不再被 content 分支丢弃");
        assert!(r.snapshot["_text"].as_str().unwrap_or("").contains("你好"));
    }

    #[test]
    fn non_sse_generate_content_bare_and_envelope() {
        let mut bare = GeminiAccumulator::new();
        bare.feed_json(&json!({
            "candidates": [{
                "index": 0,
                "content": {"role": "model", "parts": [{"text": "search result"}]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 120,
                "candidatesTokenCount": 35,
                "thoughtsTokenCount": 10,
                "cachedContentTokenCount": 40
            }
        }));
        let rb = bare.finish();
        assert_eq!(rb.parser_errors, 0);
        assert_eq!(rb.snapshot["candidates"][0]["finishReason"], "STOP");
        assert_eq!(rb.snapshot["_text"], "search result");
        assert_eq!(rb.usage.input_tokens, 120);
        assert_eq!(rb.usage.output_tokens, 45);
        assert_eq!(rb.usage.cache_read_input_tokens, 40);
        assert!(rb.usage.cache_read_in_input);

        let mut env = GeminiAccumulator::new();
        env.feed_json(&json!({
            "response": {
                "candidates": [{
                    "index": 0,
                    "content": {"role": "model", "parts": [{"text": "grounded"}]},
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 88,
                    "candidatesTokenCount": 22
                }
            }
        }));
        let re = env.finish();
        assert_eq!(re.parser_errors, 0);
        assert_eq!(re.snapshot["candidates"][0]["finishReason"], "STOP");
        assert_eq!(re.snapshot["_text"], "grounded");
        assert_eq!(re.usage.input_tokens, 88);
        assert_eq!(re.usage.output_tokens, 22);
    }
}
