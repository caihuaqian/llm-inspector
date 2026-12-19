//! 响应侧映射（64 号：读时实时算，不落库）。路径 `canonical::map_response` 不变
//! （`canonical` 再导出）——挪出来只是为了让 `canonical.rs` 回到行数红线附近。

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::canonical::{
    BlobsDir, TYPE_FILE, TYPE_RAW, TYPE_RESPONSE, TYPE_THINKING, TYPE_TOOL_CALL, TYPE_TOOL_RESULT,
    canonical_json,
};
use crate::chain::hex;

// ――― 响应侧映射（64 号：读时实时算，不落库） ―――

/// 64 号响应映射产物：类型 + 展示内容（临时 ID 仅作前端 key）
#[derive(Debug, Clone, serde::Serialize)]
pub struct ResponseItem {
    pub id: String,
    #[serde(rename = "type")]
    pub type_prefix: String,
    pub content: String,
}

/// 响应 snapshot → contentId 形态项（serve 读时调用）。
/// 输入是累积器 snapshot（response blob 原文）：
/// - Anthropic `content[]`（thinking/text/tool_use）
/// - OpenAI Responses `output[]`（reasoning/message/function_call）
/// - Chat `choices[].message`（content + tool_calls [+ reasoning_content]）
/// - Gemini `candidates[].content.parts[]`（thought/functionCall/text）
/// 不落 blob、不进链——纯粹为前端"本轮回答"分组展示。
pub fn map_response(provider: &str, body: &str) -> Vec<ResponseItem> {
    map_response_in(provider, body, &BlobsDir(None))
}

/// 同 [`map_response`]。给了 blob 目录时，`lis-response/1` 里只记了 id 的生成文件
/// （`files`，108 号）展开成 `gf_` 条目（内容 = blob 原文，id 就是 blob 名）；
/// 读不到 blob 时内容退化成一行提示，条目本身不丢。
pub fn map_response_in(provider: &str, body: &str, blobs: &BlobsDir) -> Vec<ResponseItem> {
    let v: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    // 100 号：方言统一响应格式 `lis-response/1`——认 `format` 字段，不限 provider
    // （思维链在前、正文在后，与其它协议的展示顺序一致）
    if v.get("format").and_then(|f| f.as_str()) == Some("lis-response/1") {
        let text_of = |k: &str| {
            v.get(k)
                .and_then(|t| t.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_string()))
        };
        let mut out = Vec::new();
        if let Some(t) = text_of("thinking") {
            out.push(resp_item(TYPE_THINKING, &t));
        }
        if let Some(t) = text_of("text") {
            out.push(resp_item(TYPE_RESPONSE, &t));
        }
        for id in v
            .get("files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let content = blobs
                .0
                .as_ref()
                .filter(|_| id.starts_with(TYPE_FILE))
                .and_then(|dir| std::fs::read_to_string(dir.join(id)).ok())
                .unwrap_or_else(|| format!("[blob 读取失败: {}]", &id[..id.len().min(20)]));
            out.push(ResponseItem {
                id: id.to_string(),
                type_prefix: TYPE_FILE.to_string(),
                content,
            });
        }
        return out;
    }
    match provider {
        "AnthropicMessages" => resp_anthropic(&v),
        "OpenAiResponses" => resp_responses(&v),
        "OpenAiChatCompletions" => resp_chat(&v),
        "Gemini" | "LlmGeneric" => resp_gemini(&v),
        _ => Vec::new(),
    }
}

/// 生成临时 ResponseItem（canonical 哈希做稳定 key，不写 blob）
fn resp_item(prefix: &str, content: &Value) -> ResponseItem {
    let canonical = canonical_json(content);
    let hash = Sha256::digest(canonical.as_bytes());
    ResponseItem {
        id: format!("{}{}", prefix, hex(&hash)),
        type_prefix: prefix.to_string(),
        content: canonical,
    }
}

fn resp_anthropic(v: &Value) -> Vec<ResponseItem> {
    let mut out = Vec::new();
    if let Some(parts) = v.get("content").and_then(|c| c.as_array()) {
        for part in parts {
            let pt = part.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match pt {
                // thinking 内容取正文（signature 是签名噪声，展示无益）
                "thinking" => {
                    let th = part.get("thinking").and_then(|t| t.as_str()).unwrap_or("");
                    if !th.is_empty() {
                        out.push(resp_item(TYPE_THINKING, &Value::String(th.into())));
                    }
                }
                "redacted_thinking" => out.push(resp_item(TYPE_THINKING, part)),
                "text" => {
                    let text = part.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    if !text.is_empty() {
                        out.push(resp_item(TYPE_RESPONSE, &Value::String(text.into())));
                    }
                }
                "tool_use" => out.push(resp_item(TYPE_TOOL_CALL, part)),
                _ => out.push(resp_item(TYPE_RAW, part)),
            }
        }
    }
    out
}

fn resp_responses(v: &Value) -> Vec<ResponseItem> {
    let mut out = Vec::new();
    if let Some(items) = v.get("output").and_then(|o| o.as_array()) {
        for item in items {
            let it = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match it {
                "reasoning" => {
                    // summary[].text 拼接；无 summary 则整件兜底
                    let text = item
                        .get("summary")
                        .and_then(|s| s.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|s| s.get("text").and_then(|t| t.as_str()))
                                .collect::<Vec<_>>()
                                .join("\n")
                        })
                        .unwrap_or_default();
                    if !text.is_empty() {
                        out.push(resp_item(TYPE_THINKING, &Value::String(text)));
                    } else {
                        out.push(resp_item(TYPE_THINKING, item));
                    }
                }
                "message" => {
                    // content[].text（output_text）拼接
                    let text = item
                        .get("content")
                        .and_then(|c| c.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                                .collect::<Vec<_>>()
                                .join("")
                        })
                        .unwrap_or_default();
                    if !text.is_empty() {
                        out.push(resp_item(TYPE_RESPONSE, &Value::String(text)));
                    }
                }
                "function_call" => out.push(resp_item(TYPE_TOOL_CALL, item)),
                _ => out.push(resp_item(TYPE_RAW, item)),
            }
        }
    }
    out
}

fn resp_chat(v: &Value) -> Vec<ResponseItem> {
    let mut out = Vec::new();
    // choices[0].message（first 是 choice 对象，还要钻一层 message）
    let msg = v
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
        .and_then(|choice| choice.get("message"));
    if let Some(msg) = msg {
        // 兼容系 thinking（deepseek/qwen 等放 reasoning_content / reasoning）
        if let Some(th) = msg
            .get("reasoning_content")
            .or_else(|| msg.get("reasoning"))
            .and_then(|r| r.as_str())
        {
            if !th.is_empty() {
                out.push(resp_item(TYPE_THINKING, &Value::String(th.to_string())));
            }
        }
        if let Some(text) = msg.get("content").and_then(|c| c.as_str()) {
            if !text.is_empty() {
                out.push(resp_item(TYPE_RESPONSE, &Value::String(text.to_string())));
            }
        }
        if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
            for tc in tcs {
                out.push(resp_item(TYPE_TOOL_CALL, tc));
            }
        }
    }
    out
}

fn resp_gemini(v: &Value) -> Vec<ResponseItem> {
    let mut out = Vec::new();
    if let Some(candidates) = v.get("candidates").and_then(|c| c.as_array()) {
        for cand in candidates {
            let parts = cand
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(|p| p.as_array());
            if let Some(parts) = parts {
                for part in parts {
                    if part.get("functionCall").is_some() {
                        out.push(resp_item(TYPE_TOOL_CALL, part));
                    } else if part.get("functionResponse").is_some() {
                        out.push(resp_item(TYPE_TOOL_RESULT, part));
                    } else if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                        if text.is_empty() {
                            continue; // 空 text part（流式拼装残留）不出项
                        }
                        let prefix = if part
                            .get("thought")
                            .and_then(|t| t.as_bool())
                            .unwrap_or(false)
                        {
                            TYPE_THINKING
                        } else {
                            TYPE_RESPONSE
                        };
                        out.push(resp_item(prefix, &Value::String(text.to_string())));
                    }
                }
            }
        }
    }
    out
}
