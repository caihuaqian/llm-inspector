//! 协议仲裁（107 号）：一次请求到底是哪一家，按请求体的硬结构当场判，不靠写死的 URL。
//!
//! 107 号之前 `detect.rs` 里写死了一份官方端点清单（host + path → 协议），用户看不见
//! 也改不了。现在 URL 只用来在 `routes.json` 里查路由，协议由这里定：
//!
//! 1. **门槛**：请求体得像个 LLM 请求——六个指纹键之一（旧版 completions 的 `prompt`
//!    只在路径以 `/v1/completions` 结尾时算数）。不像就一票否决，不是 LLM 流量
//! 2. **硬结构**：`contents` / `input` / `messages`，加上 `tools`、`content` 部件、
//!    顶层 `system` 的形状
//! 3. **形状贫血的 `messages`**（只有 role/content）：请求头 → 路由倾向 → URL 后缀 →
//!    模型名，四级消歧
//!
//! 路由写了单一协议也拦不住硬结构纠偏：多态网关配错协议时，宁可换协议，也不能把
//! 顶层 `system` 这种整块内容悄悄丢掉。
//!
//! [`peek_response_protocol`] 是第二段的兜底：响应的头几个字节能认出协议时，
//! 与请求侧的判断不符就以响应为准。

use serde_json::{Map, Value};

use crate::Provider;

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// 不像 LLM 请求：一票否决，归入未知流量
    NotLlm,
    /// 像是 LLM 请求，但看不出是哪一家（只过了门槛、没有对话体）
    Generic,
    Provider(Provider),
}

/// 仲裁时用得上的请求侧线索
#[derive(Debug, Default, Clone, Copy)]
pub struct Hints<'a> {
    /// 路由显式写的单一协议
    pub tendency: Option<&'a Provider>,
    /// 路由给的候选名单：线索全都没有时取名单里的第一个（空 = 默认 Chat）
    pub candidates: &'a [Provider],
    /// 请求路径（已剥查询串）
    pub path: &'a str,
    /// 请求头里带了 `anthropic-version` 或 `anthropic-beta`
    pub anthropic_headers: bool,
}

/// QA-04 层⑤ 的六键请求体指纹（跨各家通用）
const FINGERPRINT_KEYS: &[&str] = &[
    "system",
    "messages",
    "instructions",
    "input",
    "contents",
    "system_instruction",
];

/// 请求体 → 协议
pub fn arbitrate_llm_provider(body: &[u8], hints: &Hints) -> Outcome {
    match serde_json::from_slice::<Value>(body) {
        Ok(v) => arbitrate_llm_value(&v, hints),
        Err(_) => Outcome::NotLlm,
    }
}

/// 同 [`arbitrate_llm_provider`]，请求已经解析成 `Value`（宿主只解析一次，映射时复用同一棵树）
pub fn arbitrate_llm_value(v: &Value, hints: &Hints) -> Outcome {
    let completions = hints
        .path
        .trim_end_matches('/')
        .ends_with("/v1/completions");
    let Some(obj) = fingerprinted_object(&v, completions) else {
        return Outcome::NotLlm;
    };
    classify(obj, hints)
}

/// 过了六键门槛的那一层对象：顶层，或一层 `{"request": {...}}` 信封的内层（agy 式网关）
fn fingerprinted_object(v: &Value, completions: bool) -> Option<&Map<String, Value>> {
    let obj = v.as_object()?;
    let has = |o: &Map<String, Value>| {
        FINGERPRINT_KEYS.iter().any(|k| o.contains_key(*k))
            || (completions && o.contains_key("prompt"))
    };
    match obj.get("request").and_then(Value::as_object) {
        Some(inner) if has(inner) => Some(inner),
        _ if has(obj) => Some(obj),
        _ => None,
    }
}

fn classify(obj: &Map<String, Value>, hints: &Hints) -> Outcome {
    use Provider as P;
    // 跨族硬结构：这三样是各家独有的顶层对话体
    if obj.contains_key("contents") {
        return Outcome::Provider(P::Gemini);
    }
    if obj.contains_key("input") && !obj.contains_key("messages") {
        return Outcome::Provider(P::OpenAiResponses);
    }
    if obj.contains_key("messages") {
        // 标准 OpenAI Chat / Anthropic Messages 的 messages 必为数组，且非空时元素含顶层字符串 role；
        // 私有网页格式（如 ChatGPT Web 的 {author:{role}, content:{content_type,parts}}）没有顶层 role，
        // 不得误判为 OpenAiChatCompletions 污染 calls 表产生悬空 Pending 行。
        if !has_standard_messages(obj) {
            return match hints.tendency {
                Some(p) => Outcome::Provider(p.clone()),
                None => Outcome::Generic,
            };
        }
        if let Some(p) = messages_owner_by_structure(obj) {
            return Outcome::Provider(p);
        }
        // 形状贫血：模型只有 messages 的请求，四级消歧
        if hints.anthropic_headers {
            return Outcome::Provider(P::AnthropicMessages);
        }
        if let Some(p) = hints.tendency {
            return Outcome::Provider(p.clone());
        }
        let path = hints.path.trim_end_matches('/');
        if path.ends_with("/v1/messages") {
            return Outcome::Provider(P::AnthropicMessages);
        }
        if path.ends_with("/v1/chat/completions") {
            return Outcome::Provider(P::OpenAiChatCompletions);
        }
        let claude = obj
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|m| m.starts_with("claude"));
        let owner = if claude && obj.contains_key("max_tokens") {
            P::AnthropicMessages
        } else {
            // 路由给了候选名单就取第一个；没给就用通用语——各家兼容系都是这个形状
            hints
                .candidates
                .first()
                .cloned()
                .unwrap_or(P::OpenAiChatCompletions)
        };
        return Outcome::Provider(owner);
    }
    // 旧版 completions（只有 prompt）
    if obj.contains_key("prompt") {
        return Outcome::Provider(P::OpenAiChatCompletions);
    }
    // 过了门槛但没有对话体（只有 system / instructions）：路由说是什么就是什么，
    // 没有路由就记成"不认识的 LLM 请求"
    match hints.tendency {
        Some(p) => Outcome::Provider(p.clone()),
        None => Outcome::Generic,
    }
}

/// 标准 LLM `messages` 结构校验：必须是数组，且非空时至少一条消息含顶层字符串 `role`。
fn has_standard_messages(obj: &Map<String, Value>) -> bool {
    let Some(msgs) = obj.get("messages").and_then(Value::as_array) else {
        return false;
    };
    msgs.is_empty()
        || msgs
            .iter()
            .any(|m| m.get("role").and_then(Value::as_str).is_some())
}

/// `messages` 的主人是不是能靠硬结构判出来。返回 None = 形状贫血（只有 role/content）。
/// 判别器按硬度排序——顶层 system / tools 元素形状 / 消息内容部件类型。
fn messages_owner_by_structure(obj: &Map<String, Value>) -> Option<Provider> {
    use Provider as P;
    // 顶层 system 字段是 Anthropic 独有（Chat 的 system 是 messages 里的一个角色）
    if obj.contains_key("system") {
        return Some(P::AnthropicMessages);
    }
    // tools 元素形状：Chat = {"type":"function","function":{…}}；Anthropic = {"name":…,"input_schema":…}
    if let Some(first) = obj
        .get("tools")
        .and_then(Value::as_array)
        .and_then(|t| t.first())
    {
        if first.get("function").is_some() {
            return Some(P::OpenAiChatCompletions);
        }
        if first.get("input_schema").is_some() {
            return Some(P::AnthropicMessages);
        }
    }
    if obj.contains_key("max_completion_tokens") {
        return Some(P::OpenAiChatCompletions);
    }
    let Some(msgs) = obj.get("messages").and_then(Value::as_array) else {
        return Some(P::OpenAiChatCompletions);
    };
    for msg in msgs {
        if msg.get("role").and_then(Value::as_str) == Some("tool")
            || msg.get("tool_calls").is_some()
        {
            return Some(P::OpenAiChatCompletions);
        }
        if let Some(parts) = msg.get("content").and_then(Value::as_array) {
            for part in parts {
                // tool_use / tool_result / thinking 是 Anthropic 的部件类型
                if matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("tool_use" | "tool_result" | "thinking")
                ) {
                    return Some(P::AnthropicMessages);
                }
            }
        }
    }
    None
}

/// 从响应的头几个字节认出协议。认不出（或不是这四家）返回 None，调用方保持原判断。
///
/// 流式看第一个事件名，非流式看对象开头的标记。先去掉全部空白再比对，排版不影响。
/// 顺序有讲究：Responses 的事件里也会出现 `"type":"message"`，所以它排在 Anthropic 前面。
pub fn peek_response_protocol(resp: &[u8]) -> Option<Provider> {
    let head: Vec<u8> = resp
        .iter()
        .copied()
        .take(512)
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let head = String::from_utf8_lossy(&head);
    const MARKS: [(&str, Provider); 7] = [
        // Responses 的事件名与类型都以 response. 开头
        ("event:response.", Provider::OpenAiResponses),
        ("\"type\":\"response.", Provider::OpenAiResponses),
        ("\"object\":\"response\"", Provider::OpenAiResponses),
        // 不带收尾引号：流式是 chat.completion.chunk，非流式是 chat.completion
        (
            "\"object\":\"chat.completion",
            Provider::OpenAiChatCompletions,
        ),
        ("\"candidates\":", Provider::Gemini),
        ("event:message_start", Provider::AnthropicMessages),
        ("\"type\":\"message\"", Provider::AnthropicMessages),
    ];
    MARKS
        .iter()
        .find(|(mark, p)| {
            if *p == Provider::AnthropicMessages
                && *mark == "\"type\":\"message\""
                && head.contains("\"output\":[")
            {
                return false;
            }
            head.contains(mark)
        })
        .map(|(_, p)| p.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(body: impl AsRef<[u8]>, hints: &Hints) -> Provider {
        let body = body.as_ref();
        match arbitrate_llm_provider(body, hints) {
            Outcome::Provider(p) => p,
            other => panic!(
                "{} 应判出协议，得到 {other:?}",
                String::from_utf8_lossy(body)
            ),
        }
    }

    fn is_not_llm(body: impl AsRef<[u8]>) -> bool {
        matches!(
            arbitrate_llm_provider(body.as_ref(), &Hints::default()),
            Outcome::NotLlm
        )
    }

    #[test]
    fn non_llm_bodies_are_rejected() {
        assert!(is_not_llm("not json"));
        assert!(is_not_llm("[1,2,3]"));
        assert!(is_not_llm(r#"{"username":"admin","password":"x"}"#));
        assert!(is_not_llm(r#"{"items":[1,2,3],"total":10}"#));
        assert!(matches!(
            arbitrate_llm_provider(b"\x00\x01", &Hints::default()),
            Outcome::NotLlm
        ));
        assert!(matches!(
            arbitrate_llm_provider(b"", &Hints::default()),
            Outcome::NotLlm
        ));
        // 旧版 completions 的 prompt 只在它自己的路径上算数
        assert!(is_not_llm(r#"{"model":"m","prompt":"hi"}"#));
        let completions = Hints {
            path: "/v1/completions",
            ..Default::default()
        };
        assert!(matches!(
            arbitrate_llm_provider(br#"{"model":"m","prompt":"hi"}"#, &completions),
            Outcome::Provider(Provider::OpenAiChatCompletions)
        ));
    }

    /// 同一个网关 URL 上混发四家协议：硬结构首猜即中，不靠 URL
    #[test]
    fn four_families_on_one_gateway_url() {
        let hints = Hints {
            path: "/api/v1/anything",
            ..Default::default()
        };
        assert_eq!(
            provider(
                br#"{"model":"g","contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
                &hints
            ),
            Provider::Gemini
        );
        assert_eq!(provider(br#"{"model":"o","instructions":"be brief","input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]}]}"#, &hints), Provider::OpenAiResponses);
        assert_eq!(provider(br#"{"model":"claude","max_tokens":16,"system":"be brief","messages":[{"role":"user","content":"hi"}]}"#, &hints), Provider::AnthropicMessages);
        assert_eq!(provider(br#"{"model":"c","messages":[{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"f"}}]}"#, &hints), Provider::OpenAiChatCompletions);
        assert_eq!(
            provider(
                br#"{"model":"c","messages":[],"max_completion_tokens":8}"#,
                &hints
            ),
            Provider::OpenAiChatCompletions
        );
        assert_eq!(
            provider(
                br#"{"model":"c","messages":[{"role":"tool","tool_call_id":"1","content":"r"}]}"#,
                &hints
            ),
            Provider::OpenAiChatCompletions
        );
        assert_eq!(
            provider(
                br#"{"model":"c","messages":[{"role":"assistant","tool_calls":[]}]}"#,
                &hints
            ),
            Provider::OpenAiChatCompletions
        );
        assert_eq!(provider(br#"{"model":"c","messages":[{"role":"user","content":[{"type":"tool_result","content":"r"}]}]}"#, &hints), Provider::AnthropicMessages);
        assert_eq!(provider(br#"{"model":"c","messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]}"#, &Hints { tendency: Some(&Provider::OpenAiChatCompletions), ..hints }), Provider::OpenAiChatCompletions);
    }

    /// 只有路径这一条线索
    fn at(path: &str) -> Hints<'_> {
        Hints {
            path,
            ..Default::default()
        }
    }

    /// 候选名单：线索全无时取名单第一个；硬结构仍然优先于名单
    #[test]
    fn candidates_guide_the_default_only() {
        const SIMPLE: &[u8] = br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;
        let list = [Provider::Gemini, Provider::AnthropicMessages];
        let hints = Hints {
            candidates: &list,
            path: "/gateway/anything",
            ..Default::default()
        };
        assert_eq!(provider(SIMPLE, &hints), Provider::Gemini);
        // 硬结构说了算，不受名单限制
        assert_eq!(
            provider(br#"{"model":"o","input":"hi"}"#, &hints),
            Provider::OpenAiResponses
        );
        // 已解析好的 Value 与字节入口结论一致
        let v: Value = serde_json::from_slice(SIMPLE).unwrap();
        assert_eq!(
            crate::arbitrate::arbitrate_llm_value(&v, &hints),
            Outcome::Provider(Provider::Gemini)
        );
    }

    /// 形状贫血的 messages：请求头 → 路由倾向 → URL 后缀 → 模型名
    #[test]
    fn simple_messages_four_level_disambiguation() {
        const BODY: &str = r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;
        // ① 请求头说是 Anthropic
        let h = Hints {
            anthropic_headers: true,
            path: "/api/v1/chat/completions",
            ..Default::default()
        };
        assert_eq!(provider(BODY.as_bytes(), &h), Provider::AnthropicMessages);
        // ② 显式单协议路由
        let h = Hints {
            tendency: Some(&Provider::AnthropicMessages),
            path: "/api/v1/chat/completions",
            ..Default::default()
        };
        assert_eq!(provider(BODY.as_bytes(), &h), Provider::AnthropicMessages);
        // ③ URL 后缀
        assert_eq!(
            provider(BODY.as_bytes(), &at("/api/anthropic/v1/messages")),
            Provider::AnthropicMessages
        );
        assert_eq!(
            provider(BODY.as_bytes(), &at("/compatible-mode/v1/chat/completions")),
            Provider::OpenAiChatCompletions
        );
        // ④ 模型名
        assert_eq!(
            provider(
                r#"{"model":"claude-x","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#,
                &at("/api/paas/v4/chat")
            ),
            Provider::AnthropicMessages
        );
        assert_eq!(
            provider(
                r#"{"model":"claude-x","messages":[{"role":"user","content":"hi"}]}"#,
                &at("/x/y")
            ),
            Provider::OpenAiChatCompletions,
            "没有 max_tokens 不算 Anthropic"
        );
        assert_eq!(
            provider(BODY.as_bytes(), &at("/api/coding/paas/v4/chat/completions")),
            Provider::OpenAiChatCompletions
        );
        // 实录：Work Buddy 的 model 是 auto，tools 元素带 function → 硬结构直接判 Chat
        let workbuddy = r#"{"model":"auto","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true},"tools":[{"type":"function","function":{"name":"read_file"}}]}"#;
        assert_eq!(
            provider(workbuddy, &at("/v2/chat/completions")),
            Provider::OpenAiChatCompletions
        );
    }

    /// 单协议路由遇跨族硬结构：以真实结构纠偏，顶层 system 不被悄悄丢掉
    #[test]
    fn hard_structure_overrides_explicit_route() {
        let wrong = Hints {
            tendency: Some(&Provider::OpenAiChatCompletions),
            path: "/gateway/v1/chat/completions",
            ..Default::default()
        };
        assert_eq!(
            provider(
                br#"{"model":"claude","max_tokens":8,"system":"be brief","messages":[]}"#,
                &wrong
            ),
            Provider::AnthropicMessages
        );
        let wrong = Hints {
            tendency: Some(&Provider::OpenAiChatCompletions),
            path: "/gateway/v1/chat",
            ..Default::default()
        };
        assert_eq!(
            provider(br#"{"model":"o","input":"hi"}"#, &wrong),
            Provider::OpenAiResponses
        );
        assert_eq!(
            provider(br#"{"model":"g","contents":[]}"#, &wrong),
            Provider::Gemini
        );
    }

    #[test]
    fn body_without_conversation_follows_the_route() {
        let only_system = br#"{"model":"m","system":"you are helpful"}"#;
        assert!(matches!(
            arbitrate_llm_provider(only_system, &Hints::default()),
            Outcome::Generic
        ));
        let hinted = Hints {
            tendency: Some(&Provider::AnthropicMessages),
            ..Default::default()
        };
        assert_eq!(provider(only_system, &hinted), Provider::AnthropicMessages);
    }

    /// 一层 {"request": {...}} 信封：在内层判
    #[test]
    fn gateway_envelope() {
        let hints = Hints::default();
        assert_eq!(provider(br#"{"request":{"model":"g","contents":[{"role":"user","parts":[]}],"labels":{"trajectory_id":"t"}}}"#, &hints), Provider::Gemini);
        assert_eq!(provider(br#"{"request":{"model":"c","messages":[{"role":"user","content":"hi"}]},"source":"x"}"#, &hints), Provider::OpenAiChatCompletions);
        assert!(
            is_not_llm(br#"{"request":{"query":"select 1"}}"#),
            "内外都没指纹键"
        );
        assert_eq!(
            provider(
                br#"{"messages":[{"role":"user","content":"hi"}],"request":{"foo":1}}"#,
                &hints
            ),
            Provider::OpenAiChatCompletions,
            "外层有指纹键用外层"
        );
    }

    /// 响应头几个字节能认出协议：流式与非流式、带不带空白排版
    #[test]
    fn response_head_reveals_protocol() {
        let peek = |s: &str| peek_response_protocol(s.as_bytes());
        assert_eq!(
            peek(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"",
            ),
            Some(Provider::AnthropicMessages)
        );
        assert_eq!(
            peek("{\n  \"id\": \"msg_01\",\n  \"type\": \"message\",\n  \"role\": \"assistant\""),
            Some(Provider::AnthropicMessages)
        );
        assert_eq!(
            peek(
                "event: response.created\ndata: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"resp_1\""
            ),
            Some(Provider::OpenAiResponses)
        );
        assert_eq!(
            peek(
                "{\"id\":\"resp_1\",\"object\":\"response\",\"created_at\":1,\"status\":\"completed\""
            ),
            Some(Provider::OpenAiResponses)
        );
        assert_eq!(
            peek(
                "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"delta\":{\"content\":\"你\"}}]}"
            ),
            Some(Provider::OpenAiChatCompletions)
        );
        assert_eq!(
            peek(
                "{\n \"id\": \"chatcmpl-1\",\n \"object\": \"chat.completion\",\n \"choices\": []"
            ),
            Some(Provider::OpenAiChatCompletions)
        );
        assert_eq!(
            peek("data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"你好\"}]}}]}"),
            Some(Provider::Gemini)
        );
        assert_eq!(
            peek("{\"candidates\": [ {\"content\": {\"parts\": ["),
            Some(Provider::Gemini)
        );
        // Responses 的流里后面也有 "type":"message"——开头的标记说了算
        assert_eq!(
            peek(
                "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"message\"}}"
            ),
            Some(Provider::OpenAiResponses)
        );
        // 只要是 response.* 事件就能认出来，不限于第一个事件
        assert_eq!(
            peek("data: {\"type\":\"response.output_text.delta\",\"delta\":\"x\"}"),
            Some(Provider::OpenAiResponses)
        );
        assert_eq!(peek(""), None);
        assert_eq!(peek("<html>oops</html>"), None);
    }
}
