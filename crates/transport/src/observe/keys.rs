//! 小而纯的归约函数：方言增量归并、会话关联键、内容预览。
//! 从 tracker.rs 挪出来只是为了让那个文件回到行数红线内（107 号）。

use serde_json::Value;
use serde_json::json;

/// 两个 DialectDelta 的 v0 归并（feed + finish 两段）：文本拼接、其余首见优先。
/// 36 号定罪修复（2026-12-05）：首次归并时 a 是 Null（dialect_pending 初值）
/// —— 旧版 `as_object_mut().unwrap()` 直接 panic，观察者 task 被 tokio 吞掉，
/// 两轮 gemini 复现均死于此（tracker.rs:513 / 旧 observe.rs:686）。
pub(crate) fn merge_delta(mut a: serde_json::Value, b: serde_json::Value) -> serde_json::Value {
    if !a.is_object() {
        a = serde_json::json!({});
    }
    // 文本：双方都有 → 拼接；仅 b 有 → 直接采用（旧版此处会静默丢弃 b 的文本）
    match (
        a.get("deltaText").and_then(|v| v.as_str()),
        b.get("deltaText").and_then(|v| v.as_str()),
    ) {
        (Some(x), Some(y)) => {
            a["deltaText"] = serde_json::Value::String(format!("{x}{y}"));
        }
        (None, Some(y)) => {
            a["deltaText"] = serde_json::Value::String(y.to_string());
        }
        _ => {}
    }
    if let (Some(am), Some(obj)) = (a.as_object_mut(), b.as_object()) {
        for (k, v) in obj {
            if k == "deltaText" {
                continue;
            }
            am.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    a
}

/// 会话关联键（33+ 号）：
/// - Responses：previous_response_id 链（有则直接用）
/// - 其余：sha256(首条用户消息文本)[:16]——同会话各轮共享消息前缀
pub(crate) fn conversation_key(request_json: Option<&str>) -> Option<String> {
    request_json
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
        .as_ref()
        .and_then(conversation_key_of)
}

/// 同 [`conversation_key`]，请求已解析成 `Value`。
pub(crate) fn conversation_key_of(v: &serde_json::Value) -> Option<String> {
    use sha2::{Digest, Sha256};
    if let Some(prev) = v.get("previous_response_id").and_then(|p| p.as_str()) {
        return Some(format!("resp:{prev}"));
    }
    let first_user_text = |msgs: &serde_json::Value| -> Option<String> {
        let arr = msgs.as_array()?;
        let mut first = arr.first()?.clone();
        // Responses 形态：input[].content[] 或 role:message
        if let Some(content) = first.get("content").and_then(|c| c.as_array()) {
            if content.len() == 1 {
                if let Some(inner) = content[0]
                    .get("input_text")
                    .or_else(|| content[0].get("text"))
                {
                    first =
                        serde_json::Value::String(inner.as_str().unwrap_or_default().to_string());
                }
            }
        }
        first
            .get("text")
            .or_else(|| first.get("input_text"))
            .or_else(|| first.get("parts"))
            .and_then(|t| {
                t.as_str().map(String::from).or_else(|| {
                    // parts: [{text}]
                    t.as_array()
                        .and_then(|a| a.first())
                        .and_then(|p| p.get("text"))
                        .and_then(|x| x.as_str())
                        .map(String::from)
                })
            })
    };
    let text = first_user_text(
        v.get("messages")
            .or(v.get("input"))
            .or(v.get("contents"))
            .or(v.get("parts"))
            .unwrap_or(&serde_json::Value::Null),
    )?;
    if text.trim().is_empty() {
        return None;
    }
    let cap: String = text.chars().take(1024).collect();
    Some(format!("h:{:016x}", {
        let mut h = Sha256::new();
        h.update(cap.as_bytes());
        let d = h.finalize();
        u64::from_be_bytes(d[..8].try_into().unwrap())
    }))
}

/// 提取内容预览（Anthropic content 数组 / Responses output 数组）。
pub(crate) fn content_text(v: &serde_json::Value) -> serde_json::Value {
    let Some(arr) = v.as_array() else {
        return v.clone();
    };
    let mut text = String::new();
    for item in arr {
        if let Some(t) = item.get("text").and_then(|t| t.as_str()) {
            text.push_str(t);
        }
    }
    if text.is_empty() {
        v.clone()
    } else {
        serde_json::json!(text)
    }
}
