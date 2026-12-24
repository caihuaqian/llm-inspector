//! OpenAI 协议族累积器（13 号）：Responses API + Chat Completions。
//!
//! Responses（Codex 后端）要点（research/04 §1）：
//! - `response.created` → snapshot
//! - **`response.completed` 可能带空 output（Codex 实况）→ output item 必须逐个累积**
//! - `output_item.added/done` 按 output_index 放置（done 权威）
//! - `output_text.delta` / `function_call_arguments.delta` 累积
//! - 终态四事件（completed/incomplete/done/failed）同构合并
//!
//! Chat Completions：裸 data 帧 + choices[].delta。

use serde_json::{Value, json};

use crate::sse::SseEvent;
use llm_inspector_trace_model::Usage;

#[derive(Debug, Default, Clone)]
pub struct OpenAiResponse {
    pub snapshot: Value,
    pub usage: Usage,
    pub parser_errors: u32,
}

#[derive(Debug, Default)]
pub struct ResponsesAccumulator {
    resp: OpenAiResponse,
}

/// Responses 流的终态事件：收到即这一轮结束（HTTP SSE 与 WebSocket 文本帧通用）。
/// `error` 是连接级错误事件，同样终结当时在途的那一轮。
pub fn is_responses_terminal_event(ev_type: &str) -> bool {
    matches!(
        ev_type,
        "response.completed"
            | "response.done"
            | "response.incomplete"
            | "response.failed"
            | "response.cancelled"
            | "error"
    )
}

impl ResponsesAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, ev: &SseEvent) {
        if self.try_feed(ev).is_err() {
            self.resp.parser_errors += 1;
        }
    }

    /// 消化官方非流式（`stream: false`）完整 JSON `Response` 响应。
    pub fn feed_json(&mut self, data: &Value) {
        let Some(obj) = data.as_object() else {
            return;
        };
        if !(obj.contains_key("output") || obj.contains_key("status") || obj.contains_key("usage")) {
            return;
        }
        self.resp.snapshot = data.clone();
        self.absorb(data);
    }

    fn try_feed(&mut self, ev: &SseEvent) -> Result<(), String> {
        let data = ev.data.as_object().ok_or("非对象 data")?;
        match ev.event.as_str() {
            "response.created" | "response.in_progress" => {
                if let Some(r) = data.get("response") {
                    let usage = self.resp.usage; // created 的 usage 通常为 0，保留既有
                    self.resp.snapshot = r.clone();
                    self.resp.usage = usage;
                    self.absorb(r);
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                let Some(item) = data.get("item") else {
                    return Ok(());
                };
                let out = self.ensure_output()?;
                let idx = data
                    .get("output_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(out.len() as u64) as usize;
                while out.len() <= idx {
                    out.push(json!({}));
                }
                out[idx] = item.clone(); // done 权威，added 占位同置
            }
            "response.output_text.delta" => {
                let delta = data.get("delta").and_then(Value::as_str).unwrap_or("");
                let idx = self.item_idx(data, "text");
                let text = self.item_field_mut(idx, "text")?;
                let cur = text.as_str().unwrap_or("").to_string();
                *text = json!(cur + delta);
            }
            "response.function_call_arguments.delta" => {
                let delta = data.get("delta").and_then(Value::as_str).unwrap_or("");
                let idx = self.item_idx(data, "function_call");
                let field = self.item_field_mut(idx, "arguments")?;
                let cur = field.as_str().unwrap_or("").to_string();
                *field = json!(cur + delta);
            }
            "response.completed"
            | "response.done"
            | "response.incomplete"
            | "response.failed"
            | "response.cancelled" => {
                if let Some(r) = data.get("response") {
                    let items = self
                        .resp
                        .snapshot
                        .get("output")
                        .cloned()
                        .unwrap_or(Value::Array(Vec::new()));
                    self.resp.snapshot = r.clone();
                    // Codex 实况：终态可能空 output——保留累积结果
                    let snap = self.resp.snapshot.as_object_mut().ok_or("非对象")?;
                    if r.get("output")
                        .and_then(Value::as_array)
                        .is_some_and(|a| a.is_empty())
                        && items.as_array().is_some_and(|a| !a.is_empty())
                    {
                        snap.insert("output".into(), items);
                    }
                    self.absorb(r);
                }
            }
            // 连接级错误（WebSocket 上是顶层 `error` 事件）与单个响应的错误同样留档。
            // 它可能先于 response.created 到：快照还空着就先立一个对象
            "response.error" | "error" => {
                if !self.resp.snapshot.is_object() {
                    self.resp.snapshot = json!({});
                }
                if let Some(s) = self.resp.snapshot.as_object_mut() {
                    s.insert("_error".into(), ev.data.clone());
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn item_idx(&self, data: &serde_json::Map<String, Value>, _kind: &str) -> usize {
        data.get("output_index")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize
    }

    fn item_field_mut(&mut self, idx: usize, field: &str) -> Result<&mut Value, String> {
        let out = self.ensure_output()?;
        while out.len() <= idx {
            out.push(json!({}));
        }
        let item = out.get_mut(idx).ok_or("越界")?;
        let obj = item.as_object_mut().ok_or("item 非对象")?;
        Ok(obj.entry(field.to_string()).or_insert(json!("")))
    }

    fn ensure_output(&mut self) -> Result<&mut Vec<Value>, String> {
        if !self.resp.snapshot.is_object() {
            self.resp.snapshot = json!({"output": []});
        }
        let snap = self.resp.snapshot.as_object_mut().unwrap();
        if !snap.get("output").map(Value::is_array).unwrap_or(false) {
            snap.insert("output".into(), json!([]));
        }
        let out = snap.get_mut("output").unwrap();
        out.as_array_mut().ok_or("output 非数组".to_string())
    }

    fn absorb(&mut self, r: &Value) {
        let Some(u) = r.get("usage").and_then(Value::as_object) else {
            return;
        };
        let g = |keys: &[&str]| -> u64 {
            for k in keys {
                if let Some(v) = u.get(*k).and_then(Value::as_u64) {
                    if v > 0 {
                        return v;
                    }
                }
            }
            0
        };
        self.resp.usage.input_tokens = g(&["input_tokens", "prompt_tokens"]);
        self.resp.usage.output_tokens = g(&["output_tokens", "completion_tokens"]);
        // OpenAI 口径：cached 嵌在 prompt 里（research/04 usage 矩阵）。
        // 真实 wire 是嵌套的：usage.input_tokens_details.cached_tokens（#321 实测）；
        // 顶层 cached_tokens 只是兼容旧形状（手编夹具曾用扁平形状——测了个不存在的世界）
        let nested = u
            .get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cached = g(&["cached_tokens"]).max(nested);
        self.resp.usage.cache_read_input_tokens = cached;
        self.resp.usage.cache_read_in_input = cached > 0;
    }

    pub fn finish(self) -> OpenAiResponse {
        self.resp
    }
}

// ---------- Chat Completions ----------

#[derive(Debug, Default)]
pub struct ChatCompletionsAccumulator {
    resp: OpenAiResponse,
}

impl ChatCompletionsAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, ev: &SseEvent) {
        if ev.event != "message" {
            return;
        }
        if ev.data == Value::String("[DONE]".into()) {
            return;
        }
        let Some(obj) = ev.data.as_object() else {
            self.resp.parser_errors += 1;
            return;
        };
        let snap = match self.resp.snapshot.as_object_mut() {
            Some(s) => s,
            None => {
                self.resp.snapshot = json!({"choices": []});
                self.resp.snapshot.as_object_mut().unwrap()
            }
        };
        if let Some(choices) = obj.get("choices").and_then(Value::as_array) {
            let dst = snap
                .entry("choices")
                .or_insert(json!([]))
                .as_array_mut()
                .unwrap();
            for (i, ch) in choices.iter().enumerate() {
                while dst.len() <= i {
                    dst.push(json!({"message": {}}));
                }
                if let Some(delta) = ch.get("delta") {
                    let d = dst[i]
                        .as_object_mut()
                        .unwrap()
                        .entry("message")
                        .or_insert(json!({}))
                        .as_object_mut()
                        .unwrap();
                    for (k, v) in delta.as_object().into_iter().flatten() {
                        if k == "content" || k == "reasoning_content" || k == "reasoning" {
                            let cur = d.get(k).and_then(Value::as_str).unwrap_or("");
                            let add = v.as_str().unwrap_or("");
                            d.insert(k.clone(), json!(cur.to_string() + add));
                        } else if k == "tool_calls" {
                            // 按 index 合并：arguments 拼接，name/id 保留首个非空
                            let calls_in = v.as_array().cloned().unwrap_or_default();
                            let calls_out = d
                                .entry("tool_calls")
                                .or_insert(json!([]))
                                .as_array_mut()
                                .unwrap();
                            for c in calls_in {
                                let idx =
                                    c.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                                while calls_out.len() <= idx {
                                    calls_out.push(json!({}));
                                }
                                let target = calls_out[idx].as_object_mut().unwrap();
                                if let Some(id) = c.get("id") {
                                    if !id.is_null() {
                                        target.insert("id".into(), id.clone());
                                    }
                                }
                                if let Some(f) = c.get("function").and_then(Value::as_object) {
                                    let tf = target
                                        .entry("function")
                                        .or_insert(json!({}))
                                        .as_object_mut()
                                        .unwrap();
                                    for (fk, fv) in f {
                                        if fk == "arguments" {
                                            let cur = tf
                                                .get("arguments")
                                                .and_then(Value::as_str)
                                                .unwrap_or("");
                                            let add = fv.as_str().unwrap_or("");
                                            tf.insert(
                                                "arguments".into(),
                                                json!(cur.to_string() + add),
                                            );
                                        } else {
                                            tf.insert(fk.clone(), fv.clone());
                                        }
                                    }
                                }
                            }
                        } else {
                            d.insert(k.clone(), v.clone());
                        }
                    }
                }
                if let Some(fin) = ch.get("finish_reason") {
                    if !fin.is_null() {
                        dst[i]
                            .as_object_mut()
                            .unwrap()
                            .insert("finish_reason".into(), fin.clone());
                    }
                }
            }
        }
        // 顶层字段（id/model/created/usage 等）原样保留——快照即完整响应形状
        for k in [
            "id",
            "model",
            "created",
            "service_tier",
            "system_fingerprint",
        ] {
            if let Some(v) = obj.get(k) {
                snap.insert(k.to_string(), v.clone());
            }
        }
        if let Some(u) = obj.get("usage") {
            snap.insert("usage".to_string(), u.clone());
        }
        self.absorb_usage(obj);
    }

    /// 消化官方非流式（`stream: false`）完整 JSON `ChatCompletion` 响应。
    pub fn feed_json(&mut self, data: &Value) {
        let Some(obj) = data.as_object() else {
            return;
        };
        if !(obj.contains_key("choices") || obj.contains_key("usage")) {
            return;
        }
        self.resp.snapshot = data.clone();
        self.absorb_usage(obj);
    }

    fn absorb_usage(&mut self, obj: &serde_json::Map<String, Value>) {
        if let Some(u) = obj.get("usage") {
            let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            self.resp.usage.input_tokens = g("prompt_tokens");
            self.resp.usage.output_tokens = g("completion_tokens");
            let cached = u
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.resp.usage.cache_read_input_tokens = cached;
            self.resp.usage.cache_read_in_input = cached > 0;
        }
    }

    pub fn finish(self) -> OpenAiResponse {
        self.resp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseParser;

    fn run(text: &str, responses: bool) -> OpenAiResponse {
        let mut parser = SseParser::new();
        let mut r = ResponsesAccumulator::new();
        let mut c = ChatCompletionsAccumulator::new();
        for b in text.bytes() {
            for ev in parser.feed(&[b]) {
                if responses {
                    r.feed(&ev);
                } else {
                    c.feed(&ev);
                }
            }
        }
        for ev in parser.finish() {
            if responses {
                r.feed(&ev);
            } else {
                c.feed(&ev);
            }
        }
        if responses { r.finish() } else { c.finish() }
    }

    #[test]
    fn codex_empty_completed_quirk() {
        // Codex 实况：终态带空 output——累积必须保住 items（research/04 第一注意项）
        let resp = run(
            concat!(
                "event: response.created\ndata: {\"response\":{\"id\":\"r1\",\"output\":[]}}\n\n",
                "event: response.output_item.added\ndata: {\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\"}}\n\n",
                "event: response.output_text.delta\ndata: {\"output_index\":0,\"delta\":\"答案是\"}\n\n",
                "event: response.output_text.delta\ndata: {\"output_index\":0,\"delta\":\"42\"}\n\n",
                "event: response.function_call_arguments.delta\ndata: {\"output_index\":1,\"delta\":\"{\\\"a\\\":1}\"}\n\n",
                "event: response.completed\ndata: {\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":100,\"output_tokens\":7,\"cached_tokens\":90}}}\n\n",
            ),
            true,
        );
        let out = resp.snapshot["output"].as_array().unwrap();
        assert_eq!(out[0]["text"], "答案是42");
        assert_eq!(out[1]["arguments"], "{\"a\":1}");
        assert_eq!(resp.usage.input_tokens, 100);
        assert_eq!(resp.usage.cache_read_input_tokens, 90);
        assert!(resp.usage.cache_read_in_input, "OpenAI 嵌入口径");
    }

    /// 100 号 C：WS 上用终态事件名判断一轮是否结束——取消与连接级错误也算
    #[test]
    fn responses_terminal_events() {
        for t in [
            "response.completed",
            "response.done",
            "response.incomplete",
            "response.failed",
            "response.cancelled",
            "error",
        ] {
            assert!(is_responses_terminal_event(t), "{t} 是终态");
        }
        for t in [
            "response.created",
            "response.in_progress",
            "response.output_item.added",
            "response.output_text.delta",
            "response.output_item.done",
            "",
        ] {
            assert!(!is_responses_terminal_event(t), "{t} 不是终态");
        }
    }

    /// `response.cancelled` 与顶层 `error`：内容照常并入快照，不算解析错误
    #[test]
    fn responses_cancelled_and_connection_error() {
        let mut r = ResponsesAccumulator::new();
        let feed = |r: &mut ResponsesAccumulator, name: &str, data: &str| {
            r.feed(&SseEvent {
                event: name.into(),
                data: serde_json::from_str(data).unwrap(),
            });
        };
        feed(
            &mut r,
            "response.created",
            r#"{"response":{"id":"resp_9","status":"in_progress","output":[]}}"#,
        );
        feed(
            &mut r,
            "response.cancelled",
            r#"{"response":{"id":"resp_9","status":"cancelled","output":[]}}"#,
        );
        let out = r.finish();
        assert_eq!(out.snapshot["status"], "cancelled");
        assert_eq!(out.parser_errors, 0);

        let mut r = ResponsesAccumulator::new();
        feed(
            &mut r,
            "error",
            r#"{"error":{"code":"server_error","message":"boom"},"status":"failed"}"#,
        );
        let out = r.finish();
        assert_eq!(out.snapshot["_error"]["error"]["code"], "server_error");
        assert_eq!(out.parser_errors, 0);
    }

    #[test]
    fn chat_completions_delta_merge() {
        let resp = run(
            concat!(
                "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"你\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"好\"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\n",
                "data: [DONE]\n\n",
            ),
            false,
        );
        assert_eq!(resp.snapshot["choices"][0]["message"]["content"], "你好");
        assert_eq!(resp.snapshot["choices"][0]["finish_reason"], "stop");
        assert_eq!(resp.usage.input_tokens, 10);
    }

    #[test]
    fn responses_nested_cached_tokens() {
        // #321 实测形状：cached 在 usage.input_tokens_details.cached_tokens（非顶层）
        let resp = run(
            concat!(
                "event: response.completed\ndata: ",
                "{\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[],",
                "\"usage\":{\"input_tokens\":239863,\"output_tokens\":11,",
                "\"input_tokens_details\":{\"cached_tokens\":11904,\"cache_write_tokens\":0},",
                "\"total_tokens\":239874}}}\n\n",
            ),
            true,
        );
        assert_eq!(resp.usage.input_tokens, 239863);
        assert_eq!(
            resp.usage.cache_read_input_tokens, 11904,
            "嵌套 cached_tokens 必须解析"
        );
        assert!(resp.usage.cache_read_in_input);
    }

    #[test]
    fn chat_nested_cached_tokens() {
        // Chat Completions 嵌套形状：prompt_tokens_details.cached_tokens
        let resp = run(
            concat!(
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],",
                "\"usage\":{\"prompt_tokens\":18142,\"completion_tokens\":206,",
                "\"prompt_tokens_details\":{\"cached_tokens\":16384,\"text_tokens\":18142}}}\n\n",
                "data: [DONE]\n\n",
            ),
            false,
        );
        assert_eq!(resp.usage.input_tokens, 18142);
        assert_eq!(
            resp.usage.cache_read_input_tokens, 16384,
            "Chat 嵌套 cached_tokens"
        );
        assert!(resp.usage.cache_read_in_input);
    }

    #[test]
    fn responses_non_sse_json() {
        let mut acc = ResponsesAccumulator::new();
        acc.feed_json(&json!({
            "id": "resp_1",
            "status": "completed",
            "model": "gpt-6.1-sol",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}],
            "usage": {
                "input_tokens": 200,
                "output_tokens": 30,
                "input_tokens_details": {"cached_tokens": 128}
            }
        }));
        let r = acc.finish();
        assert_eq!(r.parser_errors, 0);
        assert_eq!(r.snapshot["status"], "completed");
        assert_eq!(r.usage.input_tokens, 200);
        assert_eq!(r.usage.output_tokens, 30);
        assert_eq!(r.usage.cache_read_input_tokens, 128);
        assert!(r.usage.cache_read_in_input);
    }

    #[test]
    fn chat_non_sse_json() {
        let mut acc = ChatCompletionsAccumulator::new();
        acc.feed_json(&json!({
            "id": "chatcmpl-1",
            "model": "gpt-5",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "done"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 500,
                "completion_tokens": 42,
                "prompt_tokens_details": {"cached_tokens": 256}
            }
        }));
        let r = acc.finish();
        assert_eq!(r.parser_errors, 0);
        assert_eq!(r.snapshot["choices"][0]["finish_reason"], "stop");
        assert_eq!(r.snapshot["choices"][0]["message"]["content"], "done");
        assert_eq!(r.usage.input_tokens, 500);
        assert_eq!(r.usage.output_tokens, 42);
        assert_eq!(r.usage.cache_read_input_tokens, 256);
        assert!(r.usage.cache_read_in_input);
    }
}
