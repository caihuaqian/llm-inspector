use std::time::{Duration, Instant};

use llm_inspector_dialect_js::v4::{JsEvent, V4Engine};
use serde_json::Value;

const SRC: &str = include_str!("../../../dialects/example-sse.js");

fn drain_emits(eng: &V4Engine, expected: usize) -> Vec<Value> {
    let mut out = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while out.len() < expected && Instant::now() < deadline {
        if let Some(c) = eng.try_recv_emit() {
            out.push(serde_json::from_str(&c.json).expect("emit must be valid JSON"));
        } else {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    out
}

#[test]
fn example_sse_template_streams_thinking_and_text_across_chunks() {
    let eng = V4Engine::start(SRC).unwrap();
    let req_body = serde_json::json!({
        "model": "demo-internal-1",
        "session_id": "sess-1",
        "parent_id": "msg-0",
        "prompt": "解释一下增量去重"
    })
    .to_string();

    eng.dispatch(
        "f1",
        JsEvent::Request {
            ts: 1000,
            flow: 1,
            req_seq: 1,
            method: "POST".into(),
            url: "https://chat.example.internal/api/chat/stream".into(),
            body: req_body,
        },
    );

    let sse = concat!(
        "data: {\"type\":\"thinking\",\"delta\":\"先核对归一化哈希。\"}\n\n",
        "data: {\"type\":\"text\",\"id\":\"msg-1\",\"delta\":\"多轮会话只存\"}\n\n",
        "data: {\"type\":\"text\",\"id\":\"msg-1\",\"delta\":\"新增的 delta。\"}\n\n",
        "data: [DONE]\n\n"
    );
    let mid = sse.len() / 2;
    let mid_char = (mid..sse.len()).find(|&i| sse.is_char_boundary(i)).unwrap();
    eng.dispatch(
        "f1",
        JsEvent::ResponseChunk {
            ts: 1200,
            flow: 1,
            req_seq: 1,
            chunk: sse[..mid_char].into(),
        },
    );
    eng.dispatch(
        "f1",
        JsEvent::ResponseChunk {
            ts: 1500,
            flow: 1,
            req_seq: 1,
            chunk: sse[mid_char..].into(),
        },
    );

    let emits = drain_emits(&eng, 2);
    assert_eq!(emits.len(), 2);
    assert_eq!(emits[0]["type"], "call_start");
    assert_eq!(emits[0]["model"], "demo-internal-1");
    assert_eq!(emits[0]["sessionRef"], "sess-1");
    assert_eq!(emits[0]["parentResponseRef"], "msg-0");
    assert_eq!(emits[0]["prompts"][0], "解释一下增量去重");

    assert_eq!(emits[1]["type"], "call_end");
    assert_eq!(emits[1]["callId"], emits[0]["callId"]);
    assert_eq!(emits[1]["responseRef"], "msg-1");
    assert_eq!(emits[1]["thinking"], "先核对归一化哈希。");
    assert_eq!(emits[1]["text"], "多轮会话只存新增的 delta。");
    assert_eq!(emits[1]["stopReason"], "done");
}
