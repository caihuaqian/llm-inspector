//! OpenAI Responses 条目归一化（100 号 §3.2(3)）。
//!
//! 同一逻辑条目在线上有两种形态：服务端返回的 `response.output[]` 带 `"id"`、
//! `"status"`、`"annotations"` 等瞬态字段；客户端把历史塞回请求 `input[]` 时
//! 通常不带。两侧必须过同一个归一化再算 `contentId`，"增量轮"与"全量轮"
//! 的链值才能对上（WS 断线重连不断链的关键）。
//!
//! 请求侧（[`crate::canonical::map_request`] 的 `input[]`）与父轮响应侧
//! （[`map_responses_output_ids`]）共用本模块。

use serde_json::{Value, json};

use crate::canonical::{
    BlobsDir, TYPE_RAW, TYPE_RESPONSE, TYPE_THINKING, TYPE_TOOL_CALL, TYPE_TOOL_RESULT, TYPE_USER,
    make_content_id,
};

/// 单个条目 → (内容类型前缀, 归一化后的条目)。
///
/// - `function_call` → `tc_`，只留 `type`/`call_id`/`name`/`arguments`
/// - 其它工具调用（`custom_tool_call`、`web_search_call` …）**不归一化**，原样入哈希（`rw_`）。
///   实录里 codex 的 `custom_tool_call` 服务端多一个 `metadata`，两侧因此是两个 id：重连后的
///   全量帧挂不到最后一轮增量上，退回去挂在更早的一行（多一个旁支，不丢内容）。
///   120 号裁定：观测者不替服务端判断哪些键是记账、哪些是内容，差异照实保留
/// - `message` 且 `role == "assistant"` → `rs_`，`content[]` 的文本部件规整为
///   `{"type":"output_text","text":…}`；剥离 `id`/`status`/`phase` 等
/// - `reasoning` → `th_`（不参与链哈希）、其余 `message` → `ur_`、
///   `function_call_output` → `tr_`、未知类型 → `rw_`：原样保留
pub fn normalize_responses_item(item: &Value) -> (&'static str, Value) {
    let it = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match it {
        "function_call" => (
            TYPE_TOOL_CALL,
            json!({
                "type": "function_call",
                "call_id": item.get("call_id").cloned().unwrap_or(Value::Null),
                "name": item.get("name").cloned().unwrap_or(Value::Null),
                "arguments": item.get("arguments").cloned().unwrap_or(Value::Null),
            }),
        ),
        "message" if item.get("role").and_then(|r| r.as_str()) == Some("assistant") => (
            TYPE_RESPONSE,
            json!({
                "type": "message",
                "role": "assistant",
                "content": normalize_assistant_content(item.get("content")),
            }),
        ),
        "message" => (TYPE_USER, item.clone()),
        "function_call_output" => (TYPE_TOOL_RESULT, item.clone()),
        "reasoning" => (TYPE_THINKING, item.clone()),
        _ => (TYPE_RAW, item.clone()),
    }
}

/// assistant message 的 `content` → 规整后的部件数组。
/// 字符串形态的 content 视为一个 `output_text` 部件；非文本部件原样保留。
fn normalize_assistant_content(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(s)) => vec![json!({"type": "output_text", "text": s})],
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|part| match part.get("type").and_then(|t| t.as_str()) {
                Some("output_text") | Some("text") => json!({
                    "type": "output_text",
                    "text": part.get("text").cloned().unwrap_or(Value::Null),
                }),
                _ => part.clone(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// 从 OpenAI Responses 响应快照的 `output[]` 提取归一化 contentId（供父轮 →
/// 子轮推进链值）。非 JSON 或没有 `output[]` 时返回空。
pub fn map_responses_output_ids(response_json: &str, blobs: &BlobsDir) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(response_json) else {
        return Vec::new();
    };
    v.get("output")
        .and_then(|o| o.as_array())
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let (prefix, norm) = normalize_responses_item(item);
                    make_content_id(prefix, &norm, blobs)
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 服务端形态（带瞬态字段）与客户端回显形态归一化后逐比特相同。
    #[test]
    fn server_form_equals_client_echo_form() {
        let server = json!({
            "type": "function_call", "id": "fc_1", "call_id": "call_1",
            "name": "shell", "arguments": "{}", "status": "completed"
        });
        let echo = json!({
            "type": "function_call", "call_id": "call_1", "name": "shell", "arguments": "{}"
        });
        let (p1, n1) = normalize_responses_item(&server);
        let (p2, n2) = normalize_responses_item(&echo);
        assert_eq!((p1, n1), (p2, n2));
        assert_eq!(p1, TYPE_TOOL_CALL);

        let server_msg = json!({
            "type": "message", "id": "msg_1", "status": "completed", "role": "assistant",
            "phase": "final_answer", "content": [
                {"type": "output_text", "text": "done", "annotations": [], "logprobs": []}
            ]
        });
        let echo_msg = json!({
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "done"}]
        });
        let (p1, n1) = normalize_responses_item(&server_msg);
        let (p2, n2) = normalize_responses_item(&echo_msg);
        assert_eq!((p1, n1), (p2, n2));
        assert_eq!(p1, TYPE_RESPONSE);
    }

    /// 120 号裁定 C：工具调用条目不归一化。实录里 codex 的 custom_tool_call 服务端多一个
    /// metadata，其余键两边一样——两侧就是两个 id，各自原样保留，不去凑成同一个
    #[test]
    fn custom_tool_call_keeps_both_forms() {
        let server = json!({
            "type": "custom_tool_call", "call_id": "call_ce07", "name": "exec", "input": "ls",
            "id": "ctc_1", "status": "completed", "metadata": {"turn_id": "t"},
            "internal_chat_message_metadata_passthrough": {"k": 1}
        });
        let echo = json!({
            "type": "custom_tool_call", "call_id": "call_ce07", "name": "exec", "input": "ls",
            "id": "ctc_1", "status": "completed",
            "internal_chat_message_metadata_passthrough": {"k": 1}
        });
        let (p1, n1) = normalize_responses_item(&server);
        let (p2, n2) = normalize_responses_item(&echo);
        assert_eq!((p1, n1.clone()), (TYPE_RAW, server.clone()), "服务端形态原样保留");
        assert_eq!((p2, n2.clone()), (TYPE_RAW, echo.clone()), "客户端形态原样保留");
        let blobs = BlobsDir(None);
        assert_ne!(
            make_content_id(p1, &n1, &blobs),
            make_content_id(p2, &n2, &blobs),
            "差一个 metadata 就是两个 id"
        );
    }

    /// 本来就干净的条目：归一化不改变内容（存量 contentId 保持稳定）。
    #[test]
    fn clean_items_unchanged() {
        let clean = json!({
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": "hi"}]
        });
        let (_, n) = normalize_responses_item(&clean);
        assert_eq!(n, clean);
        let user = json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "q"}]});
        assert_eq!(normalize_responses_item(&user), (TYPE_USER, user.clone()));
        let out = json!({"type": "function_call_output", "call_id": "call_1", "output": "ok"});
        assert_eq!(normalize_responses_item(&out), (TYPE_TOOL_RESULT, out));
        let rs = json!({"type": "reasoning", "summary": [], "encrypted_content": "x"});
        assert_eq!(normalize_responses_item(&rs), (TYPE_THINKING, rs));
    }

    /// contentId 层面：两种形态算出同一个 id；字符串 content 也规整成部件。
    #[test]
    fn same_content_id_across_forms() {
        let blobs = BlobsDir(None);
        let server = json!({"type": "message", "id": "msg_1", "status": "completed", "role": "assistant",
                            "content": [{"type": "output_text", "text": "done", "annotations": []}]});
        let echo = json!({"type": "message", "role": "assistant", "content": "done"});
        let (p1, n1) = normalize_responses_item(&server);
        let (p2, n2) = normalize_responses_item(&echo);
        assert_eq!(
            make_content_id(p1, &n1, &blobs),
            make_content_id(p2, &n2, &blobs)
        );
    }

    #[test]
    fn output_ids_follow_output_array() {
        let blobs = BlobsDir(None);
        let snap = json!({"id": "resp_1", "output": [
            {"type": "reasoning", "id": "rs_1", "summary": []},
            {"type": "message", "id": "msg_1", "status": "completed", "role": "assistant",
             "content": [{"type": "output_text", "text": "ok"}]},
            {"type": "function_call", "id": "fc_1", "status": "completed", "call_id": "c1",
             "name": "shell", "arguments": "{}"}
        ]});
        let ids = map_responses_output_ids(&snap.to_string(), &blobs);
        assert_eq!(ids.len(), 3);
        assert_eq!(&ids[0][..3], TYPE_THINKING);
        assert_eq!(&ids[1][..3], TYPE_RESPONSE);
        assert_eq!(&ids[2][..3], TYPE_TOOL_CALL);
        assert!(map_responses_output_ids("not json", &blobs).is_empty());
        assert!(map_responses_output_ids(r#"{"id":"resp_1"}"#, &blobs).is_empty());
    }
}
