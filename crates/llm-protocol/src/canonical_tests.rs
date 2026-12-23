use super::*;
use serde_json::json;

#[test]
fn content_id_deterministic() {
    let v = json!({"text": "hello"});
    let id1 = make_content_id(TYPE_USER, &v, &BlobsDir::default());
    let id2 = make_content_id(TYPE_USER, &v, &BlobsDir::default());
    assert_eq!(id1, id2, "同内容同类型 → 同 ID");
    assert!(id1.starts_with("ur_"));
    assert_eq!(id1.len(), 67, "定长 67 字符");
}

#[test]
fn type_participates_in_hash() {
    assert!(hash_participates(TYPE_USER));
    assert!(hash_participates(TYPE_SYSTEM));
    assert!(!hash_participates(TYPE_THINKING), "th_ 跳过");
}

#[test]
fn chain_th_skip() {
    // 带 th_ 和不带 th_ 的序列 → 同一 chain_id
    let with_th = vec![
        "ur_abc".to_string(),
        "th_think".to_string(),
        "tc_call".to_string(),
    ];
    let without_th = vec!["ur_abc".to_string(), "tc_call".to_string()];
    let (id1, _) = chain_values(&with_th);
    let (id2, _) = chain_values(&without_th);
    assert_eq!(id1, id2, "th_ 跳过 → 带不带思维链同一链");
}

#[test]
fn chain_incremental() {
    let ids = vec!["ur_a".to_string(), "tc_b".to_string(), "tr_c".to_string()];
    let (id_full, steps_full) = chain_values(&ids);
    let (id_prefix, _) = chain_values(&ids[..2]);
    assert_eq!(steps_full[1], id_prefix, "前缀链值 = 截断序列的链值");
    assert_ne!(id_full, id_prefix);
}

#[test]
fn anthropic_mapping() {
    let body = json!({
        "model": "claude-sonnet-5-5",
        "system": "You are a coding agent",
        "tools": [{"name": "grep", "input_schema": {"type": "object"}}],
        "messages": [
            {"role": "user", "content": "find main"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "let me search"},
                {"type": "tool_use", "id": "t1", "name": "grep", "input": {"q": "main"}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "src/main.rs"}
            ]}
        ]
    });
    let req = map_anthropic(&body, &BlobsDir::default()).unwrap();
    // sy_ + tl_ + ur_ + th_ + tc_ + tr_ = 6 items
    assert_eq!(req.content_ids.len(), 6);
    assert!(req.content_ids[0].starts_with("sy_"));
    assert!(req.content_ids[1].starts_with("tl_"));
    assert!(req.content_ids[2].starts_with("ur_"));
    assert!(req.content_ids[3].starts_with("th_"));
    assert!(req.content_ids[4].starts_with("tc_"));
    assert!(req.content_ids[5].starts_with("tr_"));
    assert_eq!(req.head.model, "claude-sonnet-5-5");
    // th_ 跳过 → 链值只算 5 个非 th_ 项
    // mount_candidates 应有 4 个（去掉自己的）
    assert_eq!(req.mount_candidates.len(), 4);
}

#[test]
fn anthropic_ignores_ephemeral_cache_control_and_unwraps_text_block() {
    let turn1 = json!({
        "model": "GLM-5.4",
        "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
        "tools": [{"name": "Read", "input_schema": {"type": "object"}, "cache_control": {"type": "ephemeral"}}],
        "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "# Environment\nhello", "cache_control": {"type": "ephemeral"}}
            ]}
        ]
    });
    let turn2 = json!({
        "model": "GLM-5.4",
        "system": [{"type": "text", "text": "sys"}],
        "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
        "messages": [
            {"role": "user", "content": "# Environment\nhello"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "a"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}
        ]
    });
    let r1 = map_anthropic(&turn1, &BlobsDir::default()).unwrap();
    let r2 = map_anthropic(&turn2, &BlobsDir::default()).unwrap();
    assert_eq!(r1.content_ids[0], r2.content_ids[0], "system 剥离 cache_control 后同 ID");
    assert_eq!(r1.content_ids[1], r2.content_ids[1], "tools 剥离 cache_control 后同 ID");
    assert_eq!(r1.content_ids[2], r2.content_ids[2], "text 块剥离 cache_control 并解包后与字符串同 ID");
    assert!(
        r2.mount_candidates.contains(&r1.chain_id),
        "第 2 轮必须精确命中第 1 轮的 chain_id，而不是回退到 chain_m1"
    );
}

#[test]
fn gemini_envelope() {
    let body = json!({
        "model": "gemini-4-carbon-medium",
        "project": "test",
        "request": {
            "systemInstruction": {"parts": [{"text": "你是 agy"}]},
            "contents": [
                {"role": "user", "parts": [{"text": "hello"}]},
                {"role": "model", "parts": [
                    {"thought": true, "text": "thinking..."},
                    {"functionCall": {"name": "read", "args": {"path": "x"}}}
                ]}
            ]
        }
    });
    let req = map_gemini(&body, &BlobsDir::default()).unwrap();
    assert!(req.content_ids[0].starts_with("sy_"));
    assert!(req.content_ids[1].starts_with("ur_"));
    assert!(req.content_ids[2].starts_with("th_"));
    assert!(req.content_ids[3].starts_with("tc_"));
    assert_eq!(req.head.model, "gemini-4-carbon-medium");
    let env = req.head.extra.get("envelope").expect("信封外层字段应保留");
    assert_eq!(env.get("project").and_then(|v| v.as_str()), Some("test"));
    assert!(
        env.get("request").is_none(),
        "extra.envelope 不应重复保存内层 request 正文"
    );
}

#[test]
fn responses_mapping() {
    let body = json!({
        "model": "gpt-6.1-sol",
        "instructions": "You are Codex",
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "fix test"}]},
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "run test"}]},
            {"type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "c1", "output": "ok"}
        ]
    });
    let req = map_responses(&body, &BlobsDir::default()).unwrap();
    assert!(req.content_ids[0].starts_with("sy_"));
    assert!(req.content_ids[1].starts_with("ur_"));
    assert!(req.content_ids[2].starts_with("th_"));
    assert!(req.content_ids[3].starts_with("tc_"));
    assert!(req.content_ids[4].starts_with("tr_"));
}

#[test]
fn chat_mapping() {
    let body = json!({
        "model": "qwen4-max",
        "messages": [
            {"role": "system", "content": "You are helpful"},
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "", "tool_calls": [
                {"id": "t1", "function": {"name": "search", "arguments": "{\"q\":\"x\"}"}}
            ]},
            {"role": "tool", "content": "result"}
        ],
        "tools": [{"type": "function", "function": {"name": "search"}}]
    });
    let req = map_chat(&body, &BlobsDir::default()).unwrap();
    // 68 号：无独立 system 字段 → tl_ 排 contents[0]，messages 原序跟后
    assert!(req.content_ids[0].starts_with("tl_"), "tools 最前");
    assert!(req.content_ids[1].starts_with("sy_"), "穿插 sy_ 原位保留");
    assert!(req.content_ids[2].starts_with("ur_"));
    assert!(req.content_ids[3].starts_with("tc_"));
    assert!(req.content_ids[4].starts_with("tr_"));
}

#[test]
fn chat_tools_order_faithful() {
    // 用户裁定（68 号）：乱序是框架的锅——LIS 如实记录，不同序 = 不同 contentId
    let tools_a = json!([
        {"type": "function", "function": {"name": "call_agent", "parameters": {}}},
        {"type": "function", "function": {"name": "read_file", "parameters": {}}},
    ]);
    let tools_b = json!([
        {"type": "function", "function": {"name": "read_file", "parameters": {}}},
        {"type": "function", "function": {"name": "call_agent", "parameters": {}}},
    ]);
    let mk = |tools: serde_json::Value| {
        map_chat(
            &json!({"model": "m", "messages": [{"role": "user", "content": "hi"}], "tools": tools}),
            &BlobsDir::default(),
        )
        .unwrap()
    };
    assert_ne!(
        mk(tools_a).content_ids[0],
        mk(tools_b).content_ids[0],
        "顺序不同 → 不同 ID（忠实）；挂载容忍靠前缀索引，不靠改写"
    );
}

// ――― 64 号：响应映射 ―――

#[test]
fn resp_anthropic_mapping() {
    let snap = json!({
        "model": "claude-sonnet-5-5",
        "content": [
            {"type": "thinking", "thinking": "let me grep", "signature": "sig-noise"},
            {"type": "text", "text": "found it"},
            {"type": "tool_use", "id": "t1", "name": "grep", "input": {"q": "main"}}
        ],
        "stop_reason": "tool_use"
    });
    let items = map_response("AnthropicMessages", &snap.to_string());
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].type_prefix, TYPE_THINKING);
    assert_eq!(
        items[0].content, "\"let me grep\"",
        "thinking 取正文不带 signature"
    );
    assert_eq!(items[1].type_prefix, TYPE_RESPONSE);
    assert_eq!(items[2].type_prefix, TYPE_TOOL_CALL);
}

#[test]
fn resp_gemini_mapping() {
    let snap = json!({
        "candidates": [{
            "content": {"parts": [
                {"thought": true, "text": "need to read first"},
                {"text": "README has 33 lines"},
                {"functionCall": {"name": "read_file", "args": {"path": "README.md"}}}
            ]},
            "finishReason": "STOP"
        }]
    });
    let items = map_response("Gemini", &snap.to_string());
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].type_prefix, TYPE_THINKING);
    assert_eq!(items[1].type_prefix, TYPE_RESPONSE);
    assert_eq!(items[2].type_prefix, TYPE_TOOL_CALL);
    assert_eq!(items[1].content, "\"README has 33 lines\"");
}

#[test]
fn resp_responses_mapping() {
    let snap = json!({
        "output": [
            {"type": "reasoning", "summary": [{"type": "summary_text", "text": "run the test"}]},
            {"type": "message", "role": "assistant",
             "content": [{"type": "output_text", "text": "3 passed"}]},
            {"type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{}"}
        ]
    });
    let items = map_response("OpenAiResponses", &snap.to_string());
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].type_prefix, TYPE_THINKING);
    assert_eq!(items[1].type_prefix, TYPE_RESPONSE);
    assert_eq!(items[2].type_prefix, TYPE_TOOL_CALL);
}

#[test]
fn resp_chat_mapping() {
    let snap = json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "reasoning_content": "think first",
                "content": "here you go",
                "tool_calls": [
                    {"id": "t1", "function": {"name": "search", "arguments": "{\"q\":\"x\"}"}}
                ]
            },
            "finish_reason": "tool_calls"
        }]
    });
    let items = map_response("OpenAiChatCompletions", &snap.to_string());
    assert_eq!(items.len(), 3);
    assert_eq!(
        items[0].type_prefix, TYPE_THINKING,
        "reasoning_content → th_"
    );
    assert_eq!(items[1].type_prefix, TYPE_RESPONSE);
    assert_eq!(items[2].type_prefix, TYPE_TOOL_CALL);
}

#[test]
fn resp_bad_input_empty() {
    assert!(map_response("AnthropicMessages", "not json").is_empty());
    assert!(map_response("Unknown", "{}").is_empty());
}
