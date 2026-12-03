//! SSE 字节流重组器（13 号）——Plan §14 五条要求的实现。
//!
//! 参照 refs/claude-tap `claude_tap/sse.py` 的 SSEReassembler（research/04），
//! Rust 重写：
//! - 任意 chunk 边界切割（缓冲按行分割）
//! - `\r\n` / `\n` 行尾；多行 `data:`
//! - 空行发射：显式 `event:` 头（Anthropic/Responses）或裸 `data:`（Chat Completions）
//! - `[DONE]` 哨兵跳过；非 JSON data 保留原始字符串
//! - 双输出：`events`（原始证据）+ 快照累积回调（协议特定，见各 provider）

use serde_json::Value;

/// 一条已解析的 SSE 事件。
#[derive(Debug, Clone)]
pub struct SseEvent {
    pub event: String,
    pub data: Value, // 非 JSON 时为 Value::String
}

#[derive(Debug)]
enum Pending {
    Empty,
    Header {
        event: String,
        data_lines: Vec<String>,
    },
    Bare {
        data_lines: Vec<String>,
    },
}

/// 无协议假设的字节→事件重组器。
pub struct SseParser {
    buf: Vec<u8>,
    pending: Pending,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    pub fn new() -> Self {
        SseParser {
            buf: Vec::new(),
            pending: Pending::Empty,
        }
    }

    /// 喂入任意切割的 chunk，产出 0..n 条完整事件。
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = &line[..line.len() - 1]; // 去 \n
            let line = if line.last() == Some(&b'\r') {
                &line[..line.len() - 1]
            } else {
                line
            };
            if let Some(ev) = self.feed_line(line) {
                out.push(ev);
            }
        }
        out
    }

    /// 流结束：冲刷残留（无尾空行的半成品事件按容忍语义丢弃——SSE 规范允许）。
    pub fn finish(&mut self) -> Vec<SseEvent> {
        self.buf.clear();
        match std::mem::replace(&mut self.pending, Pending::Empty) {
            Pending::Empty => Vec::new(),
            Pending::Header { event, data_lines } => vec![self.emit(event, data_lines)],
            Pending::Bare { data_lines } => vec![self.emit("message".into(), data_lines)],
        }
    }

    fn feed_line(&mut self, line: &[u8]) -> Option<SseEvent> {
        let line = String::from_utf8_lossy(line);
        let line = line.as_ref();
        if let Some(name) = line.strip_prefix("event:") {
            self.pending = Pending::Header {
                event: name.trim().to_string(),
                data_lines: Vec::new(),
            };
        } else if let Some(data) = line.strip_prefix("data:") {
            let data = data.strip_prefix(' ').unwrap_or(data);
            match &mut self.pending {
                Pending::Header { data_lines, .. } | Pending::Bare { data_lines } => {
                    data_lines.push(data.to_string());
                }
                Pending::Empty => {
                    self.pending = Pending::Bare {
                        data_lines: vec![data.to_string()],
                    };
                }
            }
        } else if line.is_empty() {
            // 空行：发射（若有内容）
            let pending = std::mem::replace(&mut self.pending, Pending::Empty);
            return match pending {
                Pending::Empty => None,
                Pending::Header { event, data_lines } => Some(self.emit(event, data_lines)),
                Pending::Bare { data_lines } => Some(self.emit("message".into(), data_lines)),
            };
        }
        // 注释行（:）与其他字段忽略
        None
    }

    fn emit(&self, event: String, data_lines: Vec<String>) -> SseEvent {
        let raw = data_lines.join("\n");
        // OpenAI Chat Completions 的流终止哨兵：协议信号非 payload，跳过记录为事件
        let data = if raw == "[DONE]" && event == "message" {
            Value::String("[DONE]".into())
        } else {
            serde_json::from_str(&raw).unwrap_or(Value::String(raw))
        };
        SseEvent { event, data }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn datas(events: &[SseEvent]) -> Vec<String> {
        events.iter().map(|e| e.data.to_string()).collect()
    }

    #[test]
    fn five_requirements_of_plan_14() {
        // 1) chunk 边界任意切割 2) 一行跨多 chunk 3) 多行 data
        let mut p = SseParser::new();
        let mut all = Vec::new();
        // "event: message_start\ndata: {\"a\":\n1}\n\nevent: x\ndata: y1\ndata: y2\n\n"
        // 故意在 JSON 中间与行中间切割
        all.extend(p.feed(b"event: message_sta"));
        all.extend(p.feed(b"rt\ndata: {\"a\":"));
        all.extend(p.feed(b"1}\n"));
        all.extend(p.feed(b"\n"));
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].event, "message_start");
        assert_eq!(all[0].data, serde_json::json!({"a": 1}));

        let mut all2 = Vec::new();
        all2.extend(p.feed(b"event: x\ndata: y1\r"));
        all2.extend(p.feed(b"\ndata: y2\r\n\r\n")); // 4) \r\n 混用
        assert_eq!(all2.len(), 1);
        assert_eq!(all2[0].data, Value::String("y1\ny2".into()));

        // 5) [DONE] 哨兵 + 裸 data（Chat Completions 形态）
        let mut p2 = SseParser::new();
        let evs = p2.feed(b"data: {\"choices\":[1]}\n\ndata: [DONE]\n\n");
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].event, "message");
        assert_eq!(evs[1].data, Value::String("[DONE]".into()));
    }

    #[test]
    fn non_json_preserved() {
        let mut p = SseParser::new();
        let evs = p.feed(b"event: weird\ndata: not-json\n\n");
        assert_eq!(datas(&evs), vec!["\"not-json\"".to_string()]);
    }
}
