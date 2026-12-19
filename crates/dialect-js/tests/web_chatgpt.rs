use std::time::{Duration, Instant};

use llm_inspector_dialect_js::v4::{JsEvent, V4Engine};
use serde_json::Value;

const SRC: &str = include_str!("../../../dialects/web-chatgpt.js");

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

fn assert_no_emit(eng: &V4Engine, wait_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    while Instant::now() < deadline {
        if let Some(c) = eng.try_recv_emit() {
            panic!("unexpected emit: {}", c.json);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn decodes_v1_delta_sse_text_thoughts_and_skips_tool() {
    let eng = V4Engine::start(SRC).unwrap();
    let req_body = serde_json::json!({
        "action": "next",
        "model": "gpt-6.3-astra-wm",
        "conversation_id": "conv-123",
        "parent_message_id": "msg-parent",
        "messages": [{
            "id": "msg-user-1",
            "author": { "role": "user" },
            "content": { "content_type": "text", "parts": ["previous_response_id 怎么用？"] },
            "metadata": {}
        }]
    })
    .to_string();

    eng.dispatch(
        "f1",
        JsEvent::Request {
            ts: 1000,
            flow: 1,
            method: "POST".into(),
            url: "https://chatgpt.com/backend-api/f/conversation".into(),
            body: req_body,
        },
    );

    let sse = concat!(
        "event: delta_encoding\ndata: \"v1\"\n\n",
        "data: {\"type\":\"input_message\",\"conversation_id\":\"conv-123\"}\n\n",
        "event: delta\ndata: {\"p\":\"\",\"o\":\"add\",\"v\":{\"message\":{\"id\":\"th-1\",\"author\":{\"role\":\"assistant\"},\"content\":{\"content_type\":\"thoughts\",\"thoughts\":[{\"summary\":\"检查官方规范\"}]},\"recipient\":\"all\"}}}\n\n",
        "event: delta\ndata: {\"v\":{\"message\":{\"id\":\"as-1\",\"author\":{\"role\":\"assistant\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"\"]},\"recipient\":\"all\"}}}\n\n",
        "event: delta\ndata: {\"p\":\"/message/content/parts/0\",\"o\":\"append\",\"v\":\"先查一下\"}\n\n",
        "event: delta\ndata: {\"v\":\"定义。\"}\n\n",
        "event: delta\ndata: {\"p\":\"\",\"o\":\"add\",\"v\":{\"message\":{\"id\":\"call-1\",\"author\":{\"role\":\"assistant\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"search query\"]},\"recipient\":\"web.run\"}}}\n\n",
        "event: delta\ndata: {\"p\":\"\",\"o\":\"add\",\"v\":{\"message\":{\"id\":\"tool-1\",\"author\":{\"role\":\"tool\",\"name\":\"web.run\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"tool output\"]},\"recipient\":\"all\"}}}\n\n",
        "event: delta\ndata: {\"p\":\"\",\"o\":\"patch\",\"v\":[{\"p\":\"/message/content/thoughts/0/summary\",\"o\":\"replace\",\"v\":\"已检索规范\"},{\"p\":\"\",\"o\":\"add\",\"v\":{\"message\":{\"id\":\"as-2\",\"author\":{\"role\":\"assistant\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"结论：\"]},\"recipient\":\"all\"}}}]}\n\n",
        "event: delta\ndata: {\"p\":\"/message/content/parts/0\",\"o\":\"append\",\"v\":\"首轮可省略。\"}\n\n",
        "data: {\"type\":\"message_stream_complete\",\"conversation_id\":\"conv-123\"}\n\n",
        "data: [DONE]\n\n"
    );

    // 故意按半截字符串切分，测跨 chunk SSE 拼接与粘性 p/o
    let mid = sse.len() / 2;
    let mid_char = (mid..sse.len()).find(|&i| sse.is_char_boundary(i)).unwrap();
    eng.dispatch(
        "f1",
        JsEvent::ResponseChunk {
            ts: 1500,
            flow: 1,
            chunk: sse[..mid_char].into(),
        },
    );
    eng.dispatch(
        "f1",
        JsEvent::ResponseChunk {
            ts: 2000,
            flow: 1,
            chunk: sse[mid_char..].into(),
        },
    );

    let emits = drain_emits(&eng, 2);
    assert_eq!(emits.len(), 2);
    let start = &emits[0];
    let end = &emits[1];

    assert_eq!(start["type"], "call_start");
    assert_eq!(start["model"], "gpt-6.3-astra-wm");
    assert_eq!(start["sessionRef"], "conv-123");
    assert_eq!(start["parentResponseRef"], "msg-parent");
    assert_eq!(start["prompts"][0], "previous_response_id 怎么用？");

    assert_eq!(end["type"], "call_end");
    assert_eq!(end["callId"], start["callId"]);
    assert_eq!(end["responseRef"], "as-2");
    assert_eq!(end["stopReason"], "done");
    assert_eq!(end["text"], "先查一下定义。\n\n结论：首轮可省略。");
    assert_eq!(end["thinking"], "检查官方规范\n已检索规范");
    assert_no_emit(&eng, 150);
}

#[test]
fn extracts_markdown_attachment_and_image_prompts() {
    let eng = V4Engine::start(SRC).unwrap();
    let req_body = serde_json::json!({
        "model": "gpt-6.3-astra-wm",
        "conversation_id": "conv-att",
        "messages": [{
            "id": "u-att",
            "author": { "role": "user" },
            "content": {
                "content_type": "multimodal_text",
                "parts": [
                    { "content_type": "image_asset_pointer", "asset_pointer": "file-service://img1", "width": 800, "height": 600, "size_bytes": 2048 },
                    "请总结文档和截图"
                ]
            },
            "metadata": {
                "attachments": [
                    { "id": "file-1", "name": "notes.md", "mimeType": "text/markdown", "size": 4096 }
                ]
            }
        }]
    })
    .to_string();

    eng.dispatch(
        "f2",
        JsEvent::Request {
            ts: 3000,
            flow: 2,
            method: "POST".into(),
            url: "https://chatgpt.com/backend-api/f/conversation".into(),
            body: req_body,
        },
    );
    eng.dispatch(
        "f2",
        JsEvent::ResponseChunk {
            ts: 3100,
            flow: 2,
            chunk: "event: delta\ndata: {\"p\":\"\",\"o\":\"add\",\"v\":{\"message\":{\"id\":\"a-1\",\"author\":{\"role\":\"assistant\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"好的！\"]},\"recipient\":\"all\"}}}\n\nevent: delta\ndata: {\"p\":\"/message/content/parts/0\",\"o\":\"truncate\",\"v\":2}\n\n".into(),
        },
    );
    eng.dispatch("f2", JsEvent::SessionEnd { ts: 4000 });

    let emits = drain_emits(&eng, 2);
    assert_eq!(emits.len(), 2);
    let prompts = emits[0]["prompts"].as_array().unwrap();
    assert_eq!(prompts[0], "[图片: 800x600, 2.0KB]");
    assert_eq!(prompts[1], "请总结文档和截图");
    assert_eq!(prompts[2], "[附件: notes.md (text/markdown, 4.0KB)]");
    assert_eq!(emits[1]["text"], "好的");
    assert_eq!(emits[1]["stopReason"], "interrupted");
}

#[test]
fn ignores_prepare_endpoint() {
    let eng = V4Engine::start(SRC).unwrap();
    eng.dispatch(
        "f3",
        JsEvent::Request {
            ts: 1000,
            flow: 3,
            method: "POST".into(),
            url: "https://chatgpt.com/backend-api/f/conversation/prepare".into(),
            body: "{\"action\":\"next\"}".into(),
        },
    );
    assert_no_emit(&eng, 150);
}

#[test]
fn does_not_close_during_30s_tool_pause() {
    let eng = V4Engine::start(SRC).unwrap();
    eng.dispatch(
        "f4",
        JsEvent::Request {
            ts: 1000,
            flow: 4,
            method: "POST".into(),
            url: "https://chatgpt.com/backend-api/f/conversation".into(),
            body: r#"{"model":"gpt-6.3-astra-wm","conversation_id":"c-pause","messages":[{"author":{"role":"user"},"content":{"content_type":"text","parts":["画一张图"]}}]}"#.into(),
        },
    );
    eng.dispatch(
        "f4",
        JsEvent::ResponseChunk {
            ts: 2000,
            flow: 4,
            chunk: "event: delta\ndata: {\"p\":\"\",\"o\":\"add\",\"v\":{\"message\":{\"id\":\"m-pre\",\"author\":{\"role\":\"assistant\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"我会先检索。\"]},\"recipient\":\"all\"}}}\n\n".into(),
        },
    );
    // 先取走 call_start；30s 静默期 Tick 后不得提前 emit call_end
    let started = drain_emits(&eng, 1);
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["type"], "call_start");
    eng.dispatch("f4", JsEvent::Tick { ts: 32000 });
    assert_no_emit(&eng, 150);

    eng.dispatch(
        "f4",
        JsEvent::ResponseChunk {
            ts: 33000,
            flow: 4,
            chunk: "event: delta\ndata: {\"p\":\"\",\"o\":\"add\",\"v\":{\"message\":{\"id\":\"m-fin\",\"author\":{\"role\":\"assistant\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"最终答复。\"]},\"recipient\":\"all\"}}}\n\ndata: {\"type\":\"message_stream_complete\"}\n\n".into(),
        },
    );
    let ended = drain_emits(&eng, 1);
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0]["type"], "call_end");
    assert_eq!(ended[0]["callId"], started[0]["callId"]);
    assert_eq!(ended[0]["responseRef"], "m-fin");
    assert_eq!(ended[0]["stopReason"], "done");
    assert_eq!(ended[0]["text"], "我会先检索。\n\n最终答复。");
}
