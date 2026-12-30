//! 协议级引用提取（100 号 §3.2(2)、§1.3）：请求侧的"上一轮响应 id"与外部会话
//! 标识，响应侧的响应标识。纯函数，只读 JSON，不写 blob。
//!
//! 这些引用在 LIS-Call/1 里是 wire 级线索：`session_ref` 落 `calls.session_ref`
//! 列（哪个对话）；`parent_response_ref` 不落列，只在写库那一刻用来按
//! `response_ref` 反查父行、填 `prev_id`。

use serde_json::Value;

/// 请求侧引用。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestRefs {
    /// 请求携带的"上一轮响应 ID"（如 OpenAI `previous_response_id`）
    pub parent_response_ref: Option<String>,
    /// 外部会话标识（落 `calls.session_ref`）
    pub session_ref: Option<String>,
}

/// 从请求 JSON 提取引用。`provider` 取 `Provider` 的 Debug 名
/// （`"OpenAiResponses"` / `"Gemini"` …）；非 JSON 对象返回全空。
pub fn extract_request_refs(provider: &str, body: &str) -> RequestRefs {
    match serde_json::from_str::<Value>(body) {
        Ok(v) if v.is_object() => extract_request_refs_value(provider, &v),
        _ => RequestRefs::default(),
    }
}

/// 同 [`extract_request_refs`]，请求已解析成 `Value`。
pub fn extract_request_refs_value(provider: &str, v: &Value) -> RequestRefs {
    if !v.is_object() {
        return RequestRefs::default();
    }
    match provider {
        "OpenAiResponses" => RequestRefs {
            parent_response_ref: non_empty_str(v.get("previous_response_id")),
            session_ref: conversation_ref(&v)
                .or_else(|| non_empty_str(v.pointer("/metadata/session_id")))
                // Codex 会话级缓存键——没有显式会话字段时的会话标识
                .or_else(|| non_empty_str(v.get("prompt_cache_key"))),
        },
        _ => {
            // Gemini（含 agy/cloudcode 信封：顶层 `request` 对象）及其他标准协议：
            // 信封层与内层各查一遍 trajectory_id / conversation_id
            let inner = v.get("request").filter(|r| r.is_object());
            let scopes = [
                Some(v),
                v.get("metadata").filter(|m| m.is_object()),
                v.get("labels").filter(|l| l.is_object()),
                inner,
                inner
                    .and_then(|r| r.get("metadata"))
                    .filter(|m| m.is_object()),
                inner
                    .and_then(|r| r.get("labels"))
                    .filter(|l| l.is_object()),
            ];
            let mut session_ref = None;
            for scope in scopes.into_iter().flatten() {
                session_ref = non_empty_str(scope.get("trajectory_id"))
                    .or_else(|| non_empty_str(scope.get("conversation_id")))
                    .or_else(|| non_empty_str(scope.get("session_id")));
                if session_ref.is_some() {
                    break;
                }
            }
            RequestRefs {
                parent_response_ref: None,
                session_ref,
            }
        }
    }
}

/// 从响应快照 JSON 提取响应标识：
/// - `lis-response/1`（方言统一格式）→ `response_ref`
/// - OpenAI Responses / Chat、Anthropic Messages → 顶层 `id`
/// - Gemini → 顶层 `responseId`
pub fn extract_response_ref(provider: &str, response_json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(response_json).ok()?;
    if v.get("format").and_then(|f| f.as_str()) == Some("lis-response/1") {
        return non_empty_str(v.get("response_ref"));
    }
    match provider {
        "OpenAiResponses" | "OpenAiChatCompletions" | "AnthropicMessages" => {
            non_empty_str(v.get("id"))
        }
        "Gemini" | "LlmGeneric" => non_empty_str(v.get("responseId")),
        _ => None,
    }
}

/// 传输形态（100 号 §3.2(1)）：响应是 `text/event-stream` → `"sse"`；否则看请求
/// 的 `stream` 字段 → `"sse"` / `"http"`；都判断不出返回 `None`（保持协议默认值）。
pub fn infer_transport(
    response_content_type: Option<&str>,
    request: Option<&Value>,
) -> Option<&'static str> {
    if response_content_type.is_some_and(|ct| ct.contains("text/event-stream")) {
        return Some("sse");
    }
    request
        .and_then(|v| v.get("stream"))
        .and_then(|s| s.as_bool())
        .map(|s| if s { "sse" } else { "http" })
}

fn conversation_ref(v: &Value) -> Option<String> {
    match v.get("conversation")? {
        Value::String(s) => non_empty_str(Some(&Value::String(s.clone()))),
        obj @ Value::Object(_) => non_empty_str(obj.get("id")),
        _ => None,
    }
}

fn non_empty_str(v: Option<&Value>) -> Option<String> {
    v.and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn responses_refs() {
        let body = json!({
            "model": "gpt-x", "previous_response_id": "resp_1",
            "conversation": "conv_9", "prompt_cache_key": "pc_7"
        });
        let r = extract_request_refs("OpenAiResponses", &body.to_string());
        assert_eq!(r.parent_response_ref.as_deref(), Some("resp_1"));
        assert_eq!(
            r.session_ref.as_deref(),
            Some("conv_9"),
            "conversation 优先"
        );

        let body = json!({"prompt_cache_key": "pc_7", "previous_response_id": ""});
        let r = extract_request_refs("OpenAiResponses", &body.to_string());
        assert_eq!(r.parent_response_ref, None, "空串不算");
        assert_eq!(r.session_ref.as_deref(), Some("pc_7"));

        let body = json!({"conversation": {"id": "conv_obj"}});
        assert_eq!(
            extract_request_refs("OpenAiResponses", &body.to_string())
                .session_ref
                .as_deref(),
            Some("conv_obj")
        );
    }

    #[test]
    fn gemini_envelope_session_ref() {
        let body =
            json!({"model": "m", "request": {"contents": [], "labels": {"trajectory_id": "t-1"}}});
        assert_eq!(
            extract_request_refs("Gemini", &body.to_string())
                .session_ref
                .as_deref(),
            Some("t-1")
        );
        let body = json!({"contents": [], "metadata": {"conversation_id": "c-2"}});
        assert_eq!(
            extract_request_refs("Gemini", &body.to_string())
                .session_ref
                .as_deref(),
            Some("c-2")
        );
        let plain = json!({"contents": []}).to_string();
        assert_eq!(
            extract_request_refs("Gemini", &plain),
            RequestRefs::default()
        );
    }

    #[test]
    fn non_json_and_non_object() {
        assert_eq!(
            extract_request_refs("OpenAiResponses", "not json"),
            RequestRefs::default()
        );
        assert_eq!(
            extract_request_refs("OpenAiResponses", "[1,2]"),
            RequestRefs::default()
        );
        assert_eq!(extract_response_ref("OpenAiResponses", "{bad"), None);
    }

    #[test]
    fn response_ref_by_provider() {
        assert_eq!(
            extract_response_ref("OpenAiResponses", r#"{"id":"resp_5"}"#).as_deref(),
            Some("resp_5")
        );
        assert_eq!(
            extract_response_ref("Gemini", r#"{"responseId":"g-1"}"#).as_deref(),
            Some("g-1")
        );
        assert_eq!(extract_response_ref("Gemini", r#"{"id":"ignored"}"#), None);
        // 方言统一格式不限 provider
        let lis = r#"{"format":"lis-response/1","response_ref":"r_abc","text":"hi"}"#;
        assert_eq!(
            extract_response_ref("WhateverDialect", lis).as_deref(),
            Some("r_abc")
        );
    }
}
