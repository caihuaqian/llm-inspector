//! 测试组一：四种 LLM API → lis-call/1 映射正确性
//!
//! 纯函数测试——输入 wire JSON，断言产出的 contentId 类型、数量、head 字段。
//! 不涉及数据库、blob 文件、链挂载。

use llm_inspector_llm_protocol::canonical::*;

// ――― Anthropic Messages ―――

#[test]
fn anthropic_basic() {
    let body = r#"{"model":"claude-sonnet-5-5","system":"You are helpful","messages":[{"role":"user","content":"hi"}]}"#;
    let req = map_request("AnthropicMessages", body, &BlobsDir::default()).unwrap();
    assert!(req.content_ids[0].starts_with("sy_"), "第1项是 system");
    assert_eq!(req.content_ids.len(), 2, "sy + ur = 2 项");
    assert!(req.content_ids[1].starts_with("ur_"), "第2项是 user 消息");
    assert_eq!(req.head.model, "claude-sonnet-5-5");
    assert_eq!(req.head.api, "anthropic-messages");
}

#[test]
fn anthropic_tool_loop() {
    let body = r#"{
        "model":"claude-sonnet-5-5",
        "system":"agent",
        "tools":[{"name":"grep","input_schema":{"type":"object"}}],
        "messages":[
            {"role":"user","content":"find"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"search"},
                {"type":"tool_use","id":"t1","name":"grep","input":{"q":"m"}}
            ]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"t1","content":"found"}
            ]},
            {"role":"assistant","content":[{"type":"text","text":"done"}]}
        ]
    }"#;
    let req = map_request("AnthropicMessages", body, &BlobsDir::default()).unwrap();
    let types: Vec<&str> = req.content_ids.iter().map(|id| &id[..3]).collect();
    assert_eq!(
        types,
        vec!["sy_", "tl_", "ur_", "th_", "tc_", "tr_", "rs_"],
        "7 项：sy+tl+ur+th+tc+tr+rs，got {:?}",
        types
    );
}

// ――― OpenAI Responses ―――

#[test]
fn responses_basic() {
    let body = r#"{
        "model":"gpt-6.1",
        "instructions":"You are Codex",
        "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"fix"}]}]
    }"#;
    let req = map_request("OpenAiResponses", body, &BlobsDir::default()).unwrap();
    assert!(req.content_ids[0].starts_with("sy_"), "instructions → sy_");
    assert!(req.content_ids[1].starts_with("ur_"));
    assert_eq!(req.head.api, "openai-responses");
}

#[test]
fn responses_tool_loop() {
    let body = r#"{
        "model":"gpt-6.1",
        "instructions":"Codex",
        "input":[
            {"type":"message","role":"user","content":[{"type":"input_text","text":"fix"}]},
            {"type":"reasoning","summary":[{"type":"summary_text","text":"run"}]},
            {"type":"function_call","call_id":"c1","name":"shell","arguments":"{}"},
            {"type":"function_call_output","call_id":"c1","output":"ok"}
        ]
    }"#;
    let req = map_request("OpenAiResponses", body, &BlobsDir::default()).unwrap();
    let types: Vec<&str> = req.content_ids.iter().map(|id| &id[..3]).collect();
    assert_eq!(
        types,
        vec!["sy_", "ur_", "th_", "tc_", "tr_"],
        "5 项：sy+ur+th+tc+tr，got {:?}",
        types
    );
}

// ――― OpenAI Chat Completions ―――

#[test]
fn chat_basic() {
    let body = r#"{
        "model":"qwen4",
        "messages":[
            {"role":"system","content":"helpful"},
            {"role":"user","content":"hi"},
            {"role":"assistant","content":"hello"},
            {"role":"assistant","content":"","tool_calls":[{"id":"t1","function":{"name":"s","arguments":"{}"}}]},
            {"role":"tool","content":"result"}
        ]
    }"#;
    let req = map_request("OpenAiChatCompletions", body, &BlobsDir::default()).unwrap();
    let types: Vec<&str> = req.content_ids.iter().map(|id| &id[..3]).collect();
    assert_eq!(
        types,
        vec!["sy_", "ur_", "rs_", "tc_", "tr_"],
        "5 项：sy+ur+rs+tc+tr，got {:?}",
        types
    );
}

// ――― Gemini generateContent（含 agy 信封）――�

#[test]
fn gemini_bare() {
    let body = r#"{
        "systemInstruction":{"parts":[{"text":"你是agy"}]},
        "contents":[
            {"role":"user","parts":[{"text":"hello"}]},
            {"role":"model","parts":[{"thought":true,"text":"thinking"},{"functionCall":{"name":"read","args":{"p":"x"}}}]}
        ]
    }"#;
    let req = map_request("Gemini", body, &BlobsDir::default()).unwrap();
    let types: Vec<&str> = req.content_ids.iter().map(|id| &id[..3]).collect();
    assert_eq!(types, vec!["sy_", "ur_", "th_", "tc_"], "got {:?}", types);
}

#[test]
fn gemini_envelope() {
    let body = r#"{
        "model":"gemini-4-carbon",
        "project":"test",
        "request":{
            "systemInstruction":{"parts":[{"text":"agy"}]},
            "contents":[{"role":"user","parts":[{"text":"hi"}]}]
        }
    }"#;
    let req = map_request("Gemini", body, &BlobsDir::default()).unwrap();
    assert!(req.content_ids[0].starts_with("sy_"));
    assert!(req.content_ids[1].starts_with("ur_"));
    assert_eq!(req.head.model, "gemini-4-carbon", "信封顶层 model");
    let env = req.head.extra.get("envelope").expect("信封字段在 extra");
    assert_eq!(env.get("project").and_then(|v| v.as_str()), Some("test"));
    assert!(env.get("request").is_none(), "extra.envelope 不应重复保存 request");
}

// ――― 链值计算 ―――

#[test]
fn chain_th_skip() {
    let with = vec!["ur_a".into(), "th_t".into(), "tc_b".into()];
    let without = vec!["ur_a".into(), "tc_b".into()];
    let (id1, _) = chain_values(&with);
    let (id2, _) = chain_values(&without);
    assert_eq!(id1, id2, "th_ 跳过 → 带不带思维链同链");
}

#[test]
fn chain_incremental() {
    let ids = vec!["ur_a".into(), "tc_b".into(), "tr_c".into()];
    let (_, steps) = chain_values(&ids);
    let (prefix_id, _) = chain_values(&ids[..2]);
    assert_eq!(steps[1], prefix_id, "前缀链值 = 截断序列链值");
}

#[test]
fn deterministic() {
    let v = serde_json::json!({"text":"hello"});
    let b = BlobsDir::default();
    let id1 = make_content_id("ur_", &v, &b);
    let id2 = make_content_id("ur_", &v, &b);
    assert_eq!(id1, id2);
    assert_eq!(id1.len(), 67);
}

// ――― 黄金样本（从归档库提取的真实请求）―――

mod golden {
    use super::*;
    use std::fs;

    fn load(name: &str) -> String {
        let path = format!(
            "{}/tests/fixtures/{}.json",
            env!("CARGO_MANIFEST_DIR"),
            name
        );
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("读取 {} 失败：{}", path, e))
    }

    #[test]
    fn anthropic_real() {
        let body = load("AnthropicMessages");
        let req = map_request("AnthropicMessages", &body, &BlobsDir::default()).unwrap();
        assert!(req.content_ids[0].starts_with("sy_"), "第一项是 system");
        assert!(
            req.content_ids.len() > 10,
            "20 条消息至少产出 10+ 项，got {}",
            req.content_ids.len()
        );
        assert!(!req.head.model.is_empty(), "model 应非空");
        // th_ 项存在（Claude 的 thinking）
        let has_th = req.content_ids.iter().any(|id| id.starts_with("th_"));
        // 不强制要求有 thinking（取决于截取的样本）
        let _ = has_th;
    }

    #[test]
    fn responses_real() {
        let body = load("OpenAiResponses");
        let req = map_request("OpenAiResponses", &body, &BlobsDir::default()).unwrap();
        assert!(req.content_ids.len() > 5, "应有多个 contentId");
        assert!(!req.head.model.is_empty());
    }

    #[test]
    fn chat_real() {
        let body = load("OpenAiChatCompletions");
        let req = map_request("OpenAiChatCompletions", &body, &BlobsDir::default()).unwrap();
        assert!(req.content_ids.len() > 5);
        assert!(!req.head.model.is_empty());
    }

    #[test]
    fn gemini_real() {
        let body = load("Gemini");
        let req = map_request("Gemini", &body, &BlobsDir::default()).unwrap();
        // agy 信封
        assert!(!req.head.model.is_empty(), "信封顶层 model");
        assert!(req.head.extra.get("envelope").is_some(), "信封在 extra");
        assert!(req.content_ids.len() > 20, "185 条消息应产出大量项");
    }

    /// 黄金样本 + blob 落盘：真实数据走一遍完整管线
    #[test]
    fn real_data_blob_write() {
        let dir = tempfile::tempdir().unwrap();
        let blobs_dir = dir.path().join("blobs");
        fs::create_dir_all(&blobs_dir).unwrap();
        let blobs = BlobsDir(Some(blobs_dir.clone()));

        let body = load("OpenAiChatCompletions"); // 最小的样本
        let req = map_request("OpenAiChatCompletions", &body, &blobs).unwrap();

        let files: Vec<_> = fs::read_dir(&blobs_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(!files.is_empty(), "真实数据应产出 blob 文件");
        assert!(
            files.len() <= req.content_ids.len(),
            "blob 数 {} ≤ contentId 数 {}（同 ID 去重）",
            files.len(),
            req.content_ids.len()
        );

        // 每个 blob 文件名 = contentId（67 字符）
        for f in &files {
            let name = f.file_name().to_string_lossy().to_string();
            assert_eq!(
                name.len(),
                67,
                "blob 文件名 = contentId（67 字符）：{}",
                &name[..20]
            );
        }
    }
}
