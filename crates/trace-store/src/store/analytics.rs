//! 145 号 L2 + 146 号 L3：会话拓扑批量薄行查询、选段 Blob 6 类字节解剖与缓存雪崩首变块定位。
//!
//! 设计原则：
//! - 100% 只读连接、索引点查（严禁三条件 `OR JOIN` 笛卡尔扫表；`COALESCE` 标量子查询短路命中 `idx_calls_chain` / `idx_calls_m1` / `chain_prefixes` PK / `idx_calls_session_ref`）；
//! - `analytics_nodes` 仅做内存字符串切分计数（`delta_counts` / `has_user_turn` / `first_sy_id`），**零磁盘 Blob 读取**；
//! - `slice_anatomy` 仅对去重后的 `blobs/<contentId>` 调 `std::fs::metadata`（Top-10 巨型块附 160 字符轻量预览），**零全量 JSON 反序列化**；
//! - `cache_diff` 按需对单次调用与其前驱（`prev_id` / `session_ref` / 同进程邻近前轮）做 `chain::materialize` 首变块比对，精确区分 `prefix_mutated`（如 `sy_` 动态时间戳、`tl_` 工具顺序变化）、`ttl_expired`（`>= 5min`）与 `model_switched`。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use rusqlite::OptionalExtension;

use super::chain;
use super::query::{CallFilter, Query, filter_parts};

/// 单轮 `delta` 字符串的 7 类内容块轻量计数（内存切分，零磁盘 IO）。
#[derive(Debug, Clone, Default, serde::Serialize, PartialEq, Eq)]
pub struct DeltaCounts {
    pub sy: u32,
    pub tl: u32,
    pub ur: u32,
    pub tc: u32,
    pub tr: u32,
    pub th: u32,
    pub rw: u32,
}

/// 批量拓扑薄行节点（`GET /api/analytics/nodes`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct TopologyNode {
    pub id: i64,
    pub flow_id: i64,
    pub source: Option<String>,
    pub ts_ms: i64,
    pub duration_ms: i64,
    pub pid: Option<i64>,
    pub process_name: Option<String>,
    pub provider: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read: i64,
    pub cache_write: i64,
    pub cache_read_in_input: bool,
    pub stop_reason: Option<String>,
    pub parser_errors: i64,
    pub completeness: String,
    /// 索引点查还原的父调用主键 `calls.id`
    pub prev_row_id: Option<i64>,
    /// 父节点命中依据：`"chain_id"` | `"chain_m1"` | `"prefix"` | `"session_ref"`
    pub prev_via: Option<String>,
    /// 原始行是否携带非空 `prev_id`（区分内容前缀续接 vs 断链跨 Epoch 会话引用）
    pub has_prev_id: bool,
    pub session_ref: Option<String>,
    pub response_ref: Option<String>,
    /// 该轮 `delta` 中首个 `sy_` 块 ID（用于无 `session_ref` 协议跨 Compacting 前后世代缝合）
    pub first_sy_id: Option<String>,
    /// 该轮 `delta` 是否包含新 `ur_` 用户提问
    pub has_user_turn: bool,
    /// 该轮去噪后的用户真实提问摘要（≤140 字，自动剥离 `<ADDITIONAL_METADATA>` / `<system-reminder>` 等框架包裹）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_preview: Option<String>,
    /// 该轮回显/增量中的工具调用名摘要（如 `"run_command, read_file"`）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_preview: Option<String>,
    pub delta_counts: DeltaCounts,
    /// 150 号极简无进程因果边：当本调用是一条新链的起点且命中前序调用输出锚点时，指向触发/前序 `calls.id`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub causal_parent_id: Option<i64>,
    /// 因果边类别：`"compact"` | `"spawn"` | `"return"`
    #[serde(skip_serializing_if = "Option::is_none")]
    pub causal_kind: Option<String>,
    // 146 号 L3 可空指标（存量历史行为 None）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_output_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abort_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conn_reused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire_req_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire_resp_bytes: Option<i64>,
}

/// 分析页筛选器用的进程聚合摘要（`GET /api/analytics/facets`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProcessFacet {
    pub process_name: String,
    pub calls: i64,
    pub min_id: i64,
    pub max_id: i64,
    pub last_ts_ms: i64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct AnalyticsFacets {
    pub min_id: i64,
    pub max_id: i64,
    pub total_calls: i64,
    pub processes: Vec<ProcessFacet>,
}

/// `POST /api/analytics/slice-anatomy` 请求载荷。
#[derive(Debug, Default, Clone, serde::Deserialize)]
pub struct SliceAnatomyReq {
    #[serde(default)]
    pub call_ids: Vec<i64>,
    pub from_id: Option<i64>,
    pub to_id: Option<i64>,
    #[serde(default)]
    pub filter: Option<CallFilter>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TypeByteStat {
    pub type_prefix: String,
    pub bytes: u64,
    pub count: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct HeavyBlob {
    pub content_id: String,
    pub type_prefix: String,
    pub bytes: u64,
    pub introduced_at_call_id: i64,
    pub preview: String,
}

/// 选段内新增 `Blob` 6/7 类体积构成与巨型块定位结果。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SliceAnatomy {
    pub call_count: usize,
    pub total_delta_bytes: u64,
    pub total_delta_blocks: usize,
    pub inherited_prefix_bytes: u64,
    pub inherited_prefix_blocks: usize,
    pub response_blobs_bytes: u64,
    pub by_type: Vec<TypeByteStat>,
    pub top_heavy_blobs: Vec<HeavyBlob>,
}

/// 非压缩型“缓存雪崩”首变块诊断结果（`GET /api/analytics/cache-diff/<call_id>`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct CacheDiff {
    pub call_id: i64,
    pub parent_call_id: Option<i64>,
    pub parent_via: Option<String>,
    /// `"prefix_mutated"` | `"ttl_expired"` | `"model_switched"` | `"cache_miss_unmutated"` | `"no_parent"`
    pub reason: String,
    pub first_diff_index: Option<usize>,
    pub shared_prefix_blocks: usize,
    pub parent_block_count: usize,
    pub current_block_count: usize,
    pub block_type: Option<String>,
    pub before_id: Option<String>,
    pub after_id: Option<String>,
    pub before_preview: Option<String>,
    pub after_preview: Option<String>,
    pub before_model: Option<String>,
    pub after_model: String,
    pub gap_ms: Option<i64>,
}

/// 单轮完整物化上下文或响应中的单个有序内容块摘要（`GET /api/analytics/call-sequence/<id>`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SequenceBlock {
    pub index: usize,
    pub content_id: String,
    pub block_type: String,
    /// `"request"` | `"response"`
    pub source: String,
    pub bytes: u64,
    pub label: String,
    pub preview: String,
}

#[derive(Debug, Clone, Default)]
struct NodeAuxMeta {
    delta_raw: Option<String>,
    response_blob_ref: Option<String>,
    first_human_ur_id: Option<String>,
    human_ur_count: usize,
    is_compact_marker: bool,
}

fn is_boilerplate_ur_text(s: &str) -> bool {
    let lead = s.trim_start();
    [
        "<permissions instructions>",
        "<environment_context>",
        "<collaboration_mode>",
        "# AGENTS.md instructions",
        "<INSTRUCTIONS>",
        "The following deferred tools are now available",
        "The following is a <SYSTEM_MESSAGE>",
        "<SYSTEM_MESSAGE>",
    ]
    .iter()
    .any(|pfx| lead.starts_with(pfx))
}

fn has_compact_summary_marker(raw: &str, extracted: &str) -> bool {
    let lead = raw.trim_start();
    if lead.starts_with("<delegate_result") || extracted.trim_start().starts_with("<delegate_result") {
        return false;
    }
    raw.contains("<CONTEXT_SUMMARY>")
        || extracted.contains("continued from a previous conversation")
        || extracted.contains("before the conversation was compacted")
        || raw[..raw.floor_char_boundary(4096.min(raw.len()))]
            .to_ascii_lowercase()
            .contains("<summary>")
}

fn parse_delta_summary(
    delta: Option<&str>,
    blobs_dir: &Path,
    preview_cache: &mut HashMap<String, Option<String>>,
    ur_meta_cache: &mut HashMap<String, (bool, bool, bool)>, // cid -> (exists, is_boilerplate, is_compact_marker)
) -> (
    DeltaCounts,
    bool,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    usize,
    bool,
) {
    let mut counts = DeltaCounts::default();
    let mut first_sy: Option<String> = None;
    let mut ur_ids: Vec<&str> = Vec::new();
    let mut tc_ids: Vec<&str> = Vec::new();
    if let Some(raw) = delta {
        for item in raw.split(',').filter(|s| !s.is_empty()) {
            let pfx = &item[..3.min(item.len())];
            match pfx {
                "sy_" => {
                    counts.sy += 1;
                    if first_sy.is_none() {
                        first_sy = Some(item.to_string());
                    }
                }
                "tl_" => counts.tl += 1,
                "ur_" => {
                    counts.ur += 1;
                    ur_ids.push(item);
                }
                "tc_" => {
                    counts.tc += 1;
                    if tc_ids.len() < 4 {
                        tc_ids.push(item);
                    }
                }
                "tr_" => counts.tr += 1,
                "th_" => counts.th += 1,
                _ => counts.rw += 1,
            }
        }
    }
    let user_preview = pick_clean_user_preview(&ur_ids, blobs_dir, preview_cache);
    let mut first_human_ur_id: Option<String> = None;
    let mut human_ur_count = 0usize;
    let mut is_compact_marker = false;
    let mut any_missing_blob = false;

    for &cid in &ur_ids {
        let (exists, is_boiler, is_cmp) = if let Some(&hit) = ur_meta_cache.get(cid) {
            hit
        } else {
            let p = blobs_dir.join(cid);
            let res = match std::fs::metadata(&p) {
                Ok(m) => {
                    let raw = if m.len() <= 64 * 1024 {
                        std::fs::read_to_string(&p).unwrap_or_default()
                    } else {
                        read_blob_preview(blobs_dir, cid, 8192)
                    };
                    let mut text = String::new();
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                        collect_json_text(&v, &mut text);
                    }
                    let eff = if text.is_empty() { raw.as_str() } else { text.as_str() };
                    let boiler = is_boilerplate_ur_text(eff);
                    let cmp = has_compact_summary_marker(&raw, eff);
                    (true, boiler, cmp)
                }
                Err(_) => (false, false, false),
            };
            ur_meta_cache.insert(cid.to_string(), res);
            res
        };
        if !exists {
            any_missing_blob = true;
        } else {
            if is_cmp {
                is_compact_marker = true;
            }
            if !is_boiler && !is_cmp {
                human_ur_count += 1;
                if first_human_ur_id.is_none() {
                    first_human_ur_id = Some(cid.to_string());
                }
            }
        }
    }

    let has_user_turn = if ur_ids.is_empty() {
        false
    } else if user_preview.is_some() {
        true
    } else {
        any_missing_blob
    };
    let tool_preview = extract_tool_names_preview(&tc_ids, blobs_dir, preview_cache);
    (
        counts,
        has_user_turn,
        first_sy,
        user_preview,
        tool_preview,
        first_human_ur_id,
        human_ur_count,
        is_compact_marker,
    )
}

fn collect_json_text(v: &serde_json::Value, out: &mut String) {
    match v {
        serde_json::Value::String(s) => {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(s);
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_json_text(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for key in ["text", "input_text", "content", "prompt", "query"] {
                if let Some(val) = map.get(key) {
                    collect_json_text(val, out);
                    return;
                }
            }
        }
        _ => {}
    }
}

fn extract_tag_inner<'a>(s: &'a str, open_tag: &str, close_tag: &str) -> Option<&'a str> {
    let start = s.find(open_tag)? + open_tag.len();
    let rest = &s[start..];
    let end = rest.find(close_tag).unwrap_or(rest.len());
    let inner = rest[..end].trim();
    (!inner.is_empty()).then_some(inner)
}

fn strip_xml_block(mut s: String, open_tag: &str, close_tag: &str) -> String {
    while let Some(start) = s.find(open_tag) {
        if let Some(rel_end) = s[start..].find(close_tag) {
            let end = start + rel_end + close_tag.len();
            s.replace_range(start..end, " ");
        } else {
            s.truncate(start);
            break;
        }
    }
    s
}

/// 从 `ur_` blob 中提取干净的人类提问预览（剥离框架时间戳/系统通知/环境噪音块）。
fn clean_single_ur_blob(blobs_dir: &Path, cid: &str) -> Option<String> {
    let path = blobs_dir.join(cid);
    let raw = match std::fs::metadata(&path) {
        Ok(m) if m.len() <= 256 * 1024 => std::fs::read_to_string(&path).unwrap_or_default(),
        Ok(_) => read_blob_preview(blobs_dir, cid, 32_768),
        Err(_) => return None,
    };
    if raw.is_empty() {
        return None;
    }
    let mut text = match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(v) => {
            let mut buf = String::new();
            collect_json_text(&v, &mut buf);
            if buf.is_empty() { raw } else { buf }
        }
        Err(_) => {
            // 超长截断未能完整解析 JSON 时，若包了一层 {"text":"..."} 前缀则剥掉
            raw.strip_prefix("{\"text\":\"")
                .unwrap_or(&raw)
                .replace("\\n", "\n")
        }
    };

    // 1) AGY 等显式 <USER_REQUEST> 标签：优先直取标签内真实用户原话
    if let Some(inner) = extract_tag_inner(&text, "<USER_REQUEST>", "</USER_REQUEST>") {
        let collapsed = inner.split_whitespace().collect::<Vec<_>>().join(" ");
        return Some(collapsed.chars().take(140).collect());
    }

    // 1.5) 纯后台任务/子智能体回调通知或宿主自动闲置回顾/摘要指令（无 <USER_REQUEST>）：不作为"用户提问"标题
    let lead = text.trim_start();
    if lead.starts_with("The following is a <SYSTEM_MESSAGE>")
        || lead.starts_with("<SYSTEM_MESSAGE>")
        || lead.starts_with("<CONTEXT_SUMMARY>")
        || lead.starts_with("CRITICAL: Respond with TEXT ONLY.")
        || lead.starts_with("The user stepped away and is coming back.")
        || lead.starts_with("Write a brief catch-up for a user returning")
        || lead.starts_with("Describe your most recent action in 3-5 words")
    {
        return Some(String::new());
    }

    // 2) 剥离常见框架自动注入元数据块
    for (o, c) in [
        ("<ADDITIONAL_METADATA>", "</ADDITIONAL_METADATA>"),
        ("<SYSTEM_MESSAGE>", "</SYSTEM_MESSAGE>"),
        ("<CONTEXT_SUMMARY>", "</CONTEXT_SUMMARY>"),
        ("<system-reminder>", "</system-reminder>"),
        ("<environment_context>", "</environment_context>"),
    ] {
        text = strip_xml_block(text, o, c);
    }

    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("The current local time is:")
        || trimmed.starts_with("The following is a <SYSTEM_MESSAGE>")
    {
        return Some(String::new());
    }
    let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(collapsed.chars().take(140).collect())
}

fn pick_clean_user_preview(
    ur_ids: &[&str],
    blobs_dir: &Path,
    cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    let mut best: Option<String> = None;
    for &cid in ur_ids {
        let cleaned = if let Some(hit) = cache.get(cid) {
            hit.clone()
        } else {
            let val = clean_single_ur_blob(blobs_dir, cid);
            cache.insert(cid.to_string(), val.clone());
            val
        };
        if let Some(s) = cleaned {
            if !s.is_empty() {
                best = Some(s); // 取本轮最后一个非噪音真实用户提问
            }
        }
    }
    best
}

fn extract_tool_names_preview(
    tc_ids: &[&str],
    blobs_dir: &Path,
    cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    if tc_ids.is_empty() {
        return None;
    }
    let mut names: Vec<String> = Vec::new();
    for &cid in tc_ids {
        let name = if let Some(hit) = cache.get(cid) {
            hit.clone()
        } else {
            let raw = read_blob_preview(blobs_dir, cid, 1024);
            let parsed = serde_json::from_str::<serde_json::Value>(&raw)
                .ok()
                .and_then(|v| {
                    v.pointer("/functionCall/name")
                        .or_else(|| v.get("name"))
                        .or_else(|| v.pointer("/function/name"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                });
            cache.insert(cid.to_string(), parsed.clone());
            parsed
        };
        if let Some(n) = name.filter(|s| !s.is_empty()) {
            if !names.contains(&n) {
                names.push(n);
            }
        }
    }
    (!names.is_empty()).then(|| names.join(", "))
}

fn parse_prev_encoded(encoded: Option<String>) -> (Option<i64>, Option<String>) {
    let Some(s) = encoded else {
        return (None, None);
    };
    let Some((id_str, via)) = s.split_once(':') else {
        return (None, None);
    };
    let Ok(id) = id_str.parse::<i64>() else {
        return (None, None);
    };
    (Some(id), Some(via.to_string()))
}

fn read_blob_preview(blobs_dir: &Path, cid: &str, max_chars: usize) -> String {
    let (_, s) = read_blob_capped(blobs_dir, cid, (max_chars * 4).clamp(16 * 1024, 256 * 1024));
    let clean = scrub_inline_base64(&s);
    clean.chars().take(max_chars).collect()
}

fn read_blob_capped(blobs_dir: &Path, cid: &str, max_bytes: usize) -> (u64, String) {
    let path = blobs_dir.join(cid);
    let total_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let Ok(mut f) = std::fs::File::open(&path) else {
        return (total_bytes, String::new());
    };
    use std::io::Read;
    let cap = (total_bytes as usize).min(max_bytes);
    if cap == 0 {
        return (0, String::new());
    }
    let mut buf = vec![0u8; cap];
    let mut filled = 0usize;
    while filled < cap {
        match f.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => break,
        }
    }
    let valid_end = match std::str::from_utf8(&buf[..filled]) {
        Ok(_) => filled,
        Err(e) => e.valid_up_to(),
    };
    (
        total_bytes,
        String::from_utf8_lossy(&buf[..valid_end]).into_owned(),
    )
}

/// 折叠 JSON 字符串中的长 Base64 `inlineData`（`"data":"..."`），防止多模态大块淹没预览与对比。
pub fn scrub_inline_base64(input: &str) -> String {
    if input.len() < 600 || !input.contains("\"data\"") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len().min(32 * 1024));
    let mut pos = 0usize;
    while let Some(rel) = input[pos..].find("\"data\"") {
        let key_start = pos + rel;
        out.push_str(&input[pos..key_start]);
        let mut cur = key_start + 6;
        while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
            cur += 1;
        }
        if cur < bytes.len() && bytes[cur] == b':' {
            cur += 1;
            while cur < bytes.len() && bytes[cur].is_ascii_whitespace() {
                cur += 1;
            }
            if cur < bytes.len() && bytes[cur] == b'"' {
                let val_start = cur + 1;
                let mut val_end = val_start;
                while val_end < bytes.len()
                    && (bytes[val_end].is_ascii_alphanumeric()
                        || matches!(bytes[val_end], b'+' | b'/' | b'=' | b'\r' | b'\n'))
                {
                    val_end += 1;
                }
                let b64_len = val_end - val_start;
                if b64_len >= 512 {
                    let approx_kib = (b64_len * 3 / 4) / 1024;
                    if val_end < bytes.len() && bytes[val_end] == b'"' {
                        out.push_str(&format!(
                            "\"data\":\"[base64 omitted: {b64_len} chars (~{approx_kib} KiB)]\""
                        ));
                        pos = val_end + 1;
                        continue;
                    } else if val_end == bytes.len() {
                        out.push_str(&format!(
                            "\"data\":\"[base64 truncated: >={b64_len} chars]\""
                        ));
                        return out;
                    }
                }
            }
        }
        out.push_str("\"data\"");
        pos = key_start + 6;
    }
    out.push_str(&input[pos..]);
    out
}

/// 生成围绕首处字符差异对齐的前后预览（避免两块前 2000 字完全相同时截断后看起来一模一样）。
fn diff_centered_previews(
    blobs_dir: &Path,
    before_id: &str,
    after_id: &str,
    window_chars: usize,
) -> (String, String) {
    const MAX_DIFF_READ: usize = 1024 * 1024; // 1 MiB 上限足够覆盖全部 sy_/tl_/ur_/tc_
    let (_, b_raw) = read_blob_capped(blobs_dir, before_id, MAX_DIFF_READ);
    let (_, a_raw) = read_blob_capped(blobs_dir, after_id, MAX_DIFF_READ);
    let b_clean = scrub_inline_base64(&b_raw);
    let a_clean = scrub_inline_base64(&a_raw);
    let b_chars: Vec<char> = b_clean.chars().collect();
    let a_chars: Vec<char> = a_clean.chars().collect();
    let common = b_chars
        .iter()
        .zip(a_chars.iter())
        .take_while(|(x, y)| x == y)
        .count();
    if common <= 360 {
        let bp: String = b_chars.into_iter().take(window_chars).collect();
        let ap: String = a_chars.into_iter().take(window_chars).collect();
        return (bp, ap);
    }
    let ctx_lead = 220usize;
    let start = common - ctx_lead;
    let header = format!("…[前序 {start} 字符完全一致]…\n");
    let bp: String = b_chars.into_iter().skip(start).take(window_chars).collect();
    let ap: String = a_chars.into_iter().skip(start).take(window_chars).collect();
    (format!("{header}{bp}"), format!("{header}{ap}"))
}

/// 提取单个内容块的语义标题与干净预览（用于双轮全序列对齐对比视图）。
pub fn summarize_sequence_block(
    index: usize,
    cid: &str,
    raw_capped: &str,
    bytes: u64,
    source: &str,
) -> SequenceBlock {
    let btype = cid.get(..3).unwrap_or("rw_").to_string();
    let scrubbed = scrub_inline_base64(raw_capped);
    let take_chars = |s: &str, n: usize| -> String {
        let mut out: String = s.chars().take(n).collect();
        if s.chars().count() > n {
            out.push('…');
        }
        out
    };

    let (label, preview) = match btype.as_str() {
        "tl_" => {
            if let Ok(serde_json::Value::Array(arr)) = serde_json::from_str::<serde_json::Value>(raw_capped) {
                let names: Vec<String> = arr
                    .iter()
                    .filter_map(|item| {
                        item.get("function")
                            .and_then(|f| f.get("name"))
                            .or_else(|| item.get("name"))
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
                    .collect();
                let lbl = format!("Tools ({} 个工具)", arr.len());
                let list_str = if !names.is_empty() {
                    format!("[工具清单] {}\n\n{}", names.join(", "), take_chars(&scrubbed, 700))
                } else {
                    take_chars(&scrubbed, 900)
                };
                (lbl, list_str)
            } else {
                ("Tools 定义".to_string(), take_chars(&scrubbed, 900))
            }
        }
        "sy_" => {
            let txt = extract_readable_text(&scrubbed);
            ("System 指令".to_string(), take_chars(&txt, 900))
        }
        "ur_" => {
            let txt = extract_readable_text(&scrubbed);
            if has_compact_summary_marker(raw_capped, &txt) {
                ("Context Summary (压缩摘要)".to_string(), take_chars(&txt, 900))
            } else if let Some(u_pos) = txt.find("<USER_REQUEST>") {
                let inner_s = u_pos + "<USER_REQUEST>".len();
                let inner = match txt[inner_s..].find("</USER_REQUEST>") {
                    Some(e) => txt[inner_s..inner_s + e].trim(),
                    None => txt[inner_s..].trim(),
                };
                ("用户提问 (USER_REQUEST)".to_string(), take_chars(inner, 900))
            } else if is_boilerplate_ur_text(&txt)
                || txt.trim_start().starts_with("Current runtime context.")
                || txt.trim_start().starts_with("<ADDITIONAL_METADATA>")
            {
                ("运行时上下文注入 (ur_)".to_string(), take_chars(txt.trim(), 900))
            } else {
                ("用户输入 (ur_)".to_string(), take_chars(txt.trim(), 900))
            }
        }
        "tc_" => {
            let (name, args_snip) = extract_tool_call_meta(raw_capped);
            let lbl = if !name.is_empty() {
                if args_snip.is_empty() {
                    format!("调用 {name}()")
                } else {
                    format!("调用 {name}({})", take_chars(&args_snip, 72))
                }
            } else {
                "工具调用 (tc_)".to_string()
            };
            (lbl, take_chars(&scrubbed, 900))
        }
        "tr_" => {
            let has_media = raw_capped.contains("\"inlineData\"");
            let name = extract_tool_resp_name(raw_capped);
            let lbl = match (!name.is_empty(), has_media) {
                (true, true) => format!("返回 {name} [含多模态数据]"),
                (true, false) => format!("返回 {name}"),
                (false, true) => "工具返回 [含多模态数据]".to_string(),
                (false, false) => "工具返回 (tr_)".to_string(),
            };
            (lbl, take_chars(&scrubbed, 900))
        }
        "th_" => {
            let txt = extract_readable_text(&scrubbed);
            (
                format!("思考链 ({} 字)", txt.chars().count()),
                take_chars(txt.trim(), 900),
            )
        }
        "rs_" => {
            let txt = extract_readable_text(&scrubbed);
            ("模型回复 (rs_)".to_string(), take_chars(txt.trim(), 1000))
        }
        _ => ("原始块 (rw_)".to_string(), take_chars(&scrubbed, 900)),
    };

    SequenceBlock {
        index,
        content_id: cid.to_string(),
        block_type: btype,
        source: source.to_string(),
        bytes,
        label,
        preview,
    }
}

fn extract_readable_text(raw: &str) -> String {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return raw.to_string();
    };
    match val {
        serde_json::Value::String(s) => s,
        serde_json::Value::Object(map) => {
            if let Some(s) = map.get("text").and_then(|v| v.as_str()) {
                return s.to_string();
            }
            if let Some(s) = map.get("input_text").and_then(|v| v.as_str()) {
                return s.to_string();
            }
            if let Some(s) = map.get("content").and_then(|v| v.as_str()) {
                return s.to_string();
            }
            if let Some(serde_json::Value::Array(parts)) = map.get("parts").or_else(|| map.get("content")) {
                let joined: Vec<&str> = parts
                    .iter()
                    .filter_map(|p| p.get("text").or_else(|| p.get("input_text")).and_then(|t| t.as_str()))
                    .collect();
                if !joined.is_empty() {
                    return joined.join("\n");
                }
            }
            raw.to_string()
        }
        _ => raw.to_string(),
    }
}

fn extract_tool_call_meta(raw: &str) -> (String, String) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (String::new(), String::new());
    };
    let fn_obj = v.get("functionCall").or_else(|| v.get("function")).unwrap_or(&v);
    let name = fn_obj
        .get("name")
        .or_else(|| v.get("name"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let args_val = fn_obj
        .get("args")
        .or_else(|| fn_obj.get("arguments"))
        .or_else(|| v.get("input"));
    let args_str = match args_val {
        Some(serde_json::Value::String(s)) => s.replace('\n', " "),
        Some(other) => other.to_string().replace('\n', " "),
        None => String::new(),
    };
    (name, args_str)
}

fn extract_tool_resp_name(raw: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return String::new();
    };
    v.get("functionResponse")
        .and_then(|fr| fr.get("name"))
        .or_else(|| v.get("name"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

pub(crate) const ANALYTICS_PARENT_EXPR: &str = r#"COALESCE(
    CASE WHEN c.prev_id IS NOT NULL AND c.prev_id != '' THEN COALESCE(
        (SELECT printf('%d:chain_id', p.id) FROM calls p
         WHERE p.chain_id = c.prev_id AND p.id != c.id AND p.ts_ms <= c.ts_ms
         ORDER BY p.ts_ms DESC, p.id DESC LIMIT 1),
        (SELECT printf('%d:chain_m1', p.id) FROM calls p
         WHERE p.chain_m1 = c.prev_id AND p.id != c.id AND p.ts_ms <= c.ts_ms
         ORDER BY p.ts_ms DESC, p.id DESC LIMIT 1),
        (SELECT printf('%d:prefix', cp.row_id) FROM chain_prefixes cp
         JOIN calls p ON p.id = cp.row_id
         WHERE cp.chain_value = c.prev_id AND cp.row_id != c.id AND p.ts_ms <= c.ts_ms
         LIMIT 1)
    ) END,
    CASE WHEN (c.prev_id IS NULL OR c.prev_id = '')
          AND c.session_ref IS NOT NULL AND c.session_ref != '' THEN
        (SELECT printf('%d:session_ref', p.id) FROM calls p
         WHERE p.session_ref = c.session_ref AND p.id < c.id
         ORDER BY p.id DESC LIMIT 1)
    END
)"#;

impl Query {
    /// 145 号 L2：批量获取会话拓扑薄行节点（默认 1000，上限 5000，按 `id DESC` 返回）。
    pub fn analytics_nodes(
        &self,
        limit: i64,
        before: Option<i64>,
        filter: &CallFilter,
    ) -> Result<Vec<TopologyNode>> {
        let clamped = limit.clamp(1, 5000);
        let (mut conds, mut params) = filter_parts(filter);
        conds.insert(0, "provider != 'Unknown'".into());
        if let Some(b) = before {
            conds.push("id < ?".into());
            params.push(Box::new(b));
        }
        params.push(Box::new(clamped));
        let sql = format!(
            "SELECT c.id, c.flow_id, c.source, c.ts_ms, c.duration_ms, c.pid, c.process_name,
                    c.provider, c.model, c.input_tokens, c.output_tokens, c.cache_read, c.cache_write,
                    c.cache_read_in_input, c.stop_reason, c.parser_errors, c.completeness,
                    c.prev_id, c.delta, c.session_ref, c.response_ref,
                    {ANALYTICS_PARENT_EXPR} AS prev_enc,
                    c.ttft_ms, c.first_output_ms, c.abort_source, c.conn_reused,
                    c.connect_ms, c.wire_req_bytes, c.wire_resp_bytes,
                    c.response_blob_ref
             FROM calls c
             WHERE {}
             ORDER BY c.id DESC
             LIMIT ?",
            conds.join(" AND ")
        );
        let blobs_dir = self.blobs_dir();
        let mut preview_cache: HashMap<String, Option<String>> = HashMap::new();
        let mut ur_meta_cache: HashMap<String, (bool, bool, bool)> = HashMap::new();
        let mut aux_by_id: HashMap<i64, NodeAuxMeta> = HashMap::new();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
            let id: i64 = r.get(0)?;
            let prev_id_raw: Option<String> = r.get(17)?;
            let delta_raw: Option<String> = r.get(18)?;
            let prev_enc: Option<String> = r.get(21)?;
            let response_blob_ref: Option<String> = r.get(29)?;
            let (prev_row_id, prev_via) = parse_prev_encoded(prev_enc);
            let (
                delta_counts,
                has_user_turn,
                first_sy_id,
                user_preview,
                tool_preview,
                first_human_ur_id,
                human_ur_count,
                is_compact_marker,
            ) = parse_delta_summary(
                delta_raw.as_deref(),
                &blobs_dir,
                &mut preview_cache,
                &mut ur_meta_cache,
            );
            aux_by_id.insert(
                id,
                NodeAuxMeta {
                    delta_raw,
                    response_blob_ref,
                    first_human_ur_id,
                    human_ur_count,
                    is_compact_marker,
                },
            );
            Ok(TopologyNode {
                id,
                flow_id: r.get(1)?,
                source: r.get(2)?,
                ts_ms: r.get(3)?,
                duration_ms: r.get(4)?,
                pid: r.get(5)?,
                process_name: r.get(6)?,
                provider: r.get(7)?,
                model: r.get(8)?,
                input_tokens: r.get(9)?,
                output_tokens: r.get(10)?,
                cache_read: r.get(11)?,
                cache_write: r.get(12)?,
                cache_read_in_input: r.get::<_, i64>(13)? != 0,
                stop_reason: r.get(14)?,
                parser_errors: r.get(15)?,
                completeness: r.get(16)?,
                prev_row_id,
                prev_via,
                has_prev_id: prev_id_raw.as_deref().is_some_and(|s| !s.is_empty()),
                session_ref: r.get(19)?,
                response_ref: r.get(20)?,
                first_sy_id,
                has_user_turn,
                user_preview,
                tool_preview,
                delta_counts,
                causal_parent_id: None,
                causal_kind: None,
                ttft_ms: r.get(22)?,
                first_output_ms: r.get(23)?,
                abort_source: r.get(24)?,
                conn_reused: r.get::<_, Option<i64>>(25)?.map(|v| v != 0),
                connect_ms: r.get(26)?,
                wire_req_bytes: r.get(27)?,
                wire_resp_bytes: r.get(28)?,
            })
        })?;
        let mut nodes: Vec<TopologyNode> = rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(anyhow::Error::from)?;

        // 150 号极简无进程三步法（全程严禁读取 pid / process_name）：
        // Step 1a: 剥离仅共享 sy_/tl_ 或框架固定引导块 (AGENTS.md / <permissions>) 的假前缀挂载
        self.detach_header_only_mounts(&mut nodes, &mut ur_meta_cache)?;
        // Step 1b: 冲突 session_ref 否决 + 动态 sy_ 刷新下按首条人类 ur_<sha256> 续链
        self.refine_step1_chains(&mut nodes, &aux_by_id)?;
        // Step 3: 跨链定长 24 字符唯一非路径输出锚点匹配（Compact / Subagent / Sidecar）
        resolve_causal_anchors(&mut nodes, &aux_by_id, &blobs_dir);
        Ok(nodes)
    }

    fn detach_header_only_mounts(
        &self,
        nodes: &mut [TopologyNode],
        ur_meta_cache: &mut HashMap<String, (bool, bool, bool)>,
    ) -> Result<()> {
        let blobs_dir = self.blobs_dir();
        let mut hash_cache: HashMap<String, (bool, Option<String>)> = HashMap::new();
        for node in nodes.iter_mut() {
            if !matches!(node.prev_via.as_deref(), Some("chain_m1" | "prefix")) {
                continue;
            }
            let curr_prev: Option<String> = self
                .conn
                .query_row("SELECT prev_id FROM calls WHERE id = ?1", [node.id], |r| {
                    r.get::<_, Option<String>>(0)
                })
                .optional()?
                .flatten()
                .filter(|s| !s.is_empty());
            let Some(prev_hash) = curr_prev else {
                continue;
            };
            let (header_only, root_sy) = if let Some(cached) = hash_cache.get(&prev_hash) {
                cached.clone()
            } else {
                let items = chain::materialize(&self.conn, &blobs_dir, &prev_hash).unwrap_or_default();
                let is_hdr = !items.is_empty()
                    && items.iter().all(|id| {
                        if id.starts_with("sy_") || id.starts_with("tl_") || id.starts_with("th_") {
                            return true;
                        }
                        if id.starts_with("ur_") {
                            let is_boiler = if let Some(&(_, b, _)) = ur_meta_cache.get(id) {
                                b
                            } else {
                                let raw = read_blob_preview(&blobs_dir, id, 4096);
                                let mut txt = String::new();
                                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                                    collect_json_text(&v, &mut txt);
                                }
                                let eff = if txt.is_empty() { raw.as_str() } else { txt.as_str() };
                                let b = !eff.is_empty() && is_boilerplate_ur_text(eff);
                                ur_meta_cache.insert(id.clone(), (!raw.is_empty(), b, false));
                                b
                            };
                            return is_boiler;
                        }
                        false
                    });
                let sy = items.iter().find(|id| id.starts_with("sy_")).cloned();
                hash_cache.insert(prev_hash.clone(), (is_hdr, sy.clone()));
                (is_hdr, sy)
            };
            if header_only {
                if node.first_sy_id.is_none() {
                    node.first_sy_id = root_sy;
                }
                if let Some(sref) = node.session_ref.as_deref().filter(|s| !s.is_empty()) {
                    let by_sess: Option<i64> = self
                        .conn
                        .query_row(
                            "SELECT id FROM calls WHERE session_ref = ?1 AND id < ?2 ORDER BY id DESC LIMIT 1",
                            rusqlite::params![sref, node.id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    node.prev_row_id = by_sess;
                    node.prev_via = by_sess.map(|_| "session_ref".to_string());
                } else {
                    node.prev_row_id = None;
                    node.prev_via = None;
                }
            }
        }
        Ok(())
    }

    /// 150 号 Step 1b（零进程耦合）：
    /// 1) 若父子双方均携带非空 `session_ref` 且不相等，一票否决 `prev_row_id`（防止同目录共享引导块误粘连）；
    /// 2) 若 `sy_` 每轮动态刷新导致 `prev_id` 未挂载（如 `AT框架`），但 `delta` 重发了 ≥2 条人类 `ur_`
    ///    且首条 `ur_<sha256>` 与同 `provider` 前序轮一致，按 `first_ur_id` 精确续链。
    fn refine_step1_chains(
        &self,
        nodes: &mut [TopologyNode],
        aux_by_id: &HashMap<i64, NodeAuxMeta>,
    ) -> Result<()> {
        let sref_by_id: HashMap<i64, String> = nodes
            .iter()
            .filter_map(|n| {
                let s = n.session_ref.as_deref()?.trim();
                (!s.is_empty()).then(|| (n.id, s.to_string()))
            })
            .collect();

        // 按时间升序遍历索引
        let mut order: Vec<usize> = (0..nodes.len()).collect();
        order.sort_by_key(|&idx| (nodes[idx].ts_ms, nodes[idx].id));

        let mut by_first_ur: HashMap<(String, String), i64> = HashMap::new();

        for idx in order {
            let cid = nodes[idx].id;
            let my_sref = sref_by_id.get(&cid).cloned();

            // 1) 冲突 session_ref 一票否决 prev_row_id
            if let (Some(pid_row), Some(sr)) = (nodes[idx].prev_row_id, my_sref.as_deref()) {
                let parent_sr = if let Some( cached_sr ) = sref_by_id.get(&pid_row) {
                    Some(cached_sr.clone())
                } else {
                    self.conn
                        .query_row(
                            "SELECT session_ref FROM calls WHERE id = ?1",
                            [pid_row],
                            |r| r.get::<_, Option<String>>(0),
                        )
                        .optional()?
                        .flatten()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                };
                if let Some(psr) = parent_sr {
                    if psr != sr {
                        let by_sess: Option<i64> = self
                            .conn
                            .query_row(
                                "SELECT id FROM calls WHERE session_ref = ?1 AND id < ?2 ORDER BY id DESC LIMIT 1",
                                rusqlite::params![sr, cid],
                                |r| r.get(0),
                            )
                            .optional()?;
                        nodes[idx].prev_row_id = by_sess;
                        nodes[idx].prev_via = by_sess.map(|_| "session_ref".to_string());
                    }
                }
            }

            // 2) sy_ 动态变化未挂载时，按首条人类 ur_<sha256> 精确续链
            if let Some(aux) = aux_by_id.get(&cid) {
                if let Some(u0) = aux.first_human_ur_id.as_ref() {
                    let key = (nodes[idx].provider.clone(), u0.clone());
                    if nodes[idx].prev_row_id.is_none() && my_sref.is_none() && aux.human_ur_count >= 2 {
                        if let Some(&prev_cid) = by_first_ur.get(&key) {
                            nodes[idx].prev_row_id = Some(prev_cid);
                            nodes[idx].prev_via = Some("first_ur_id".to_string());
                        }
                        by_first_ur.insert(key, cid);
                    } else if aux.human_ur_count == 1 && !by_first_ur.contains_key(&key) {
                        by_first_ur.insert(key, cid);
                    } else if nodes[idx].prev_row_id.is_some() {
                        by_first_ur.insert(key, cid);
                    }
                }
            }
        }
        Ok(())
    }

    /// 分析页进程与 ID 边界聚合（支撑进程选择器与 `#minId..#maxId` 范围提示）。
    pub fn analytics_facets(
        &self,
        from_ms: Option<i64>,
        to_ms: Option<i64>,
    ) -> Result<AnalyticsFacets> {
        let (min_id, max_id, total_calls): (i64, i64, i64) = self.conn.query_row(
            "SELECT COALESCE(MIN(id), 0), COALESCE(MAX(id), 0), COUNT(*)
             FROM calls
             WHERE provider != 'Unknown'
               AND (?1 IS NULL OR ts_ms >= ?1)
               AND (?2 IS NULL OR ts_ms < ?2)",
            rusqlite::params![from_ms, to_ms],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(process_name, ''), COUNT(*), MIN(id), MAX(id), MAX(ts_ms)
             FROM calls
             WHERE provider != 'Unknown'
               AND (?1 IS NULL OR ts_ms >= ?1)
               AND (?2 IS NULL OR ts_ms < ?2)
             GROUP BY 1
             ORDER BY COUNT(*) DESC, MAX(id) DESC
             LIMIT 100",
        )?;
        let rows = stmt.query_map(rusqlite::params![from_ms, to_ms], |r| {
            Ok(ProcessFacet {
                process_name: r.get(0)?,
                calls: r.get(1)?,
                min_id: r.get(2)?,
                max_id: r.get(3)?,
                last_ts_ms: r.get(4)?,
            })
        })?;
        Ok(AnalyticsFacets {
            min_id,
            max_id,
            total_calls,
            processes: rows.collect::<std::result::Result<Vec<_>, _>>()?,
        })
    }

    /// 145 号 L2：选段 `Blob` 构成解剖与 Top-10 巨型块定位（纯 `fs::metadata`，零全量 JSON 解析）。
    pub fn slice_anatomy(&self, req: &SliceAnatomyReq) -> Result<SliceAnatomy> {
        let blobs_dir = self.blobs_dir();
        let rows: Vec<(i64, Option<String>, Option<String>, Option<String>)> =
            if !req.call_ids.is_empty() {
                let mut ids = req.call_ids.clone();
                ids.sort_unstable();
                ids.dedup();
                if ids.len() > 5000 {
                    ids.truncate(5000);
                }
                let placeholders = vec!["?"; ids.len()].join(",");
                let sql = format!(
                    "SELECT id, prev_id, delta, response_blob_ref
                     FROM calls WHERE id IN ({placeholders}) ORDER BY id ASC"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let mapped = stmt.query_map(rusqlite::params_from_iter(ids.iter()), |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?;
                mapped.collect::<std::result::Result<Vec<_>, _>>()?
            } else {
                let mut f = req.filter.clone().unwrap_or_default();
                if req.from_id.is_some() {
                    f.from_id = req.from_id;
                }
                if req.to_id.is_some() {
                    f.to_id = req.to_id;
                }
                let (mut conds, mut params) = filter_parts(&f);
                conds.insert(0, "provider != 'Unknown'".into());
                params.push(Box::new(5000i64));
                let sql = format!(
                    "SELECT id, prev_id, delta, response_blob_ref
                     FROM calls WHERE {} ORDER BY id ASC LIMIT ?",
                    conds.join(" AND ")
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let mapped = stmt.query_map(rusqlite::params_from_iter(params.iter()), |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?;
                mapped.collect::<std::result::Result<Vec<_>, _>>()?
            };

        if rows.is_empty() {
            return Ok(SliceAnatomy::default());
        }

        let slice_id_set: HashSet<i64> = rows.iter().map(|r| r.0).collect();

        // 统计进入选段前从外部父链继承的前缀块（选段内某行的父行不在选段集合中）
        let mut inherited_cids: HashSet<String> = HashSet::new();
        for (call_id, prev_id, _, _) in &rows {
            if let Some(prev_hash) = prev_id.as_deref().filter(|s| !s.is_empty()) {
                let parent_in_slice = self
                    .chain_prev(*call_id)
                    .ok()
                    .flatten()
                    .is_some_and(|p| slice_id_set.contains(&p.row_id));
                if !parent_in_slice {
                    if let Ok(anc) = chain::materialize(&self.conn, &blobs_dir, prev_hash) {
                        inherited_cids.extend(anc);
                    }
                }
            }
        }

        let mut inherited_prefix_bytes = 0u64;
        for cid in &inherited_cids {
            inherited_prefix_bytes += std::fs::metadata(blobs_dir.join(cid))
                .map(|m| m.len())
                .unwrap_or(0);
        }

        // 统计选段内新增 delta 块（按引入顺序去重，排除已继承的祖先块）
        let mut seen_delta: HashSet<String> = HashSet::new();
        let mut seen_resp: HashSet<String> = HashSet::new();
        let mut response_blobs_bytes = 0u64;
        let mut by_type_map: HashMap<&'static str, (u64, usize)> = HashMap::new();
        let mut all_delta_blobs: Vec<(String, &'static str, u64, i64)> = Vec::new();

        for (call_id, _, delta, resp_ref) in &rows {
            if let Some(rref) = resp_ref.as_deref().filter(|s| !s.is_empty()) {
                if seen_resp.insert(rref.to_string()) {
                    response_blobs_bytes += std::fs::metadata(blobs_dir.join(rref))
                        .map(|m| m.len())
                        .unwrap_or(0);
                }
            }
            let Some(delta_str) = delta.as_deref() else {
                continue;
            };
            for cid in delta_str.split(',').filter(|s| !s.is_empty()) {
                if inherited_cids.contains(cid) || !seen_delta.insert(cid.to_string()) {
                    continue;
                }
                let pfx: &'static str = match &cid[..3.min(cid.len())] {
                    "sy_" => "sy_",
                    "tl_" => "tl_",
                    "ur_" => "ur_",
                    "tc_" => "tc_",
                    "tr_" => "tr_",
                    "th_" => "th_",
                    _ => "rw_",
                };
                let bytes = std::fs::metadata(blobs_dir.join(cid))
                    .map(|m| m.len())
                    .unwrap_or(0);
                let entry = by_type_map.entry(pfx).or_insert((0, 0));
                entry.0 += bytes;
                entry.1 += 1;
                all_delta_blobs.push((cid.to_string(), pfx, bytes, *call_id));
            }
        }

        let order = ["sy_", "tl_", "ur_", "tc_", "tr_", "th_", "rw_"];
        let mut total_delta_bytes = 0u64;
        let mut total_delta_blocks = 0usize;
        let by_type: Vec<TypeByteStat> = order
            .iter()
            .map(|&k| {
                let (bytes, count) = by_type_map.get(k).copied().unwrap_or((0, 0));
                total_delta_bytes += bytes;
                total_delta_blocks += count;
                TypeByteStat {
                    type_prefix: k.to_string(),
                    bytes,
                    count,
                }
            })
            .collect();

        all_delta_blobs.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.3.cmp(&b.3)));
        all_delta_blobs.truncate(10);
        let top_heavy_blobs: Vec<HeavyBlob> = all_delta_blobs
            .into_iter()
            .map(|(cid, pfx, bytes, call_id)| HeavyBlob {
                preview: read_blob_preview(&blobs_dir, &cid, 160),
                content_id: cid,
                type_prefix: pfx.to_string(),
                bytes,
                introduced_at_call_id: call_id,
            })
            .collect();

        Ok(SliceAnatomy {
            call_count: rows.len(),
            total_delta_bytes,
            total_delta_blocks,
            inherited_prefix_bytes,
            inherited_prefix_blocks: inherited_cids.len(),
            response_blobs_bytes,
            by_type,
            top_heavy_blobs,
        })
    }

    /// 145 号 L2：非压缩型“缓存雪崩”首变块定位（比对父调用与当前调用的完整有序 `contentId` 序列）。
    pub fn cache_diff(&self, call_id: i64) -> Result<Option<CacheDiff>> {
        self.cache_diff_against(call_id, None)
    }

    /// 支持显式指定对比基准 `against_id`（用于双轮并排对比 `#A vs #B` 时精确对齐左轮 `#A`）。
    pub fn cache_diff_against(
        &self,
        call_id: i64,
        against_id: Option<i64>,
    ) -> Result<Option<CacheDiff>> {
        let Some((curr_chain, curr_ts, curr_model, curr_pid, curr_proc, curr_sess)): Option<(
            String,
            i64,
            String,
            Option<i64>,
            Option<String>,
            Option<String>,
        )> = self
            .conn
            .query_row(
                "SELECT chain_id, ts_ms, model, pid, process_name, session_ref
                 FROM calls WHERE id = ?1",
                [call_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(None);
        };

        let blobs_dir = self.blobs_dir();
        let curr_items = chain::materialize(&self.conn, &blobs_dir, &curr_chain).unwrap_or_default();

        // 查找对比基准父调用：
        // 0) 若调用方显式传了 `against_id`（双轮对比左轮），直接以该轮为基准
        // 1) 链上精确/前缀父调用（`chain_prev`）
        // 2) 同 `session_ref` 的上一轮
        // 3) 相同首条人类提问 `first_ur_id` 或同进程 30 分钟内紧邻上一轮
        let parent_meta: Option<(i64, String, i64, i64, String, String)> = if let Some(aid) =
            against_id.filter(|&x| x > 0 && x != call_id)
        {
            self.conn
                .query_row(
                    "SELECT id, chain_id, ts_ms, duration_ms, model FROM calls WHERE id = ?1",
                    [aid],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            "compare".to_string(),
                        ))
                    },
                )
                .optional()?
        } else if let Some(cp) = self.chain_prev(call_id)?
        {
            self.conn
                .query_row(
                    "SELECT id, chain_id, ts_ms, duration_ms, model FROM calls WHERE id = ?1",
                    [cp.row_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            cp.via.clone(),
                        ))
                    },
                )
                .optional()?
        } else if let Some(sref) = curr_sess.as_deref().filter(|s| !s.is_empty()) {
            self.conn
                .query_row(
                    "SELECT id, chain_id, ts_ms, duration_ms, model
                     FROM calls WHERE session_ref = ?1 AND id < ?2
                     ORDER BY id DESC LIMIT 1",
                    rusqlite::params![sref, call_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            "session_ref".to_string(),
                        ))
                    },
                )
                .optional()?
        } else {
            // 优先按相同首条 ur_<sha256> 找前驱（跨 PID / 单进程多会话安全），找不到再回退邻近前轮
            let first_ur = curr_items.iter().find(|id| id.starts_with("ur_")).cloned();
            let by_ur = if let Some(u0) = first_ur {
                self.conn
                    .query_row(
                        "SELECT id, chain_id, ts_ms, duration_ms, model
                         FROM calls
                         WHERE id < ?1 AND provider != 'Unknown' AND instr(COALESCE(delta, ''), ?2) > 0
                         ORDER BY id DESC LIMIT 1",
                        rusqlite::params![call_id, u0],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                "first_ur_id".to_string(),
                            ))
                        },
                    )
                    .optional()?
            } else {
                None
            };
            match by_ur {
                Some(hit) => Some(hit),
                None => self
                    .conn
                    .query_row(
                        "SELECT id, chain_id, ts_ms, duration_ms, model
                         FROM calls
                         WHERE id < ?1
                           AND provider != 'Unknown'
                           AND ts_ms >= ?2
                           AND ((?3 IS NOT NULL AND pid = ?3)
                                OR (?3 IS NULL AND COALESCE(process_name, '') = COALESCE(?4, '')))
                         ORDER BY id DESC LIMIT 1",
                        rusqlite::params![call_id, curr_ts - 30 * 60 * 1000, curr_pid, curr_proc],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                "process_prev".to_string(),
                            ))
                        },
                    )
                    .optional()?,
            }
        };

        let Some((p_id, p_chain, p_ts, p_dur, p_model, p_via)) = parent_meta else {
            return Ok(Some(CacheDiff {
                call_id,
                parent_call_id: None,
                parent_via: None,
                reason: "no_parent".into(),
                first_diff_index: None,
                shared_prefix_blocks: 0,
                parent_block_count: 0,
                current_block_count: curr_items.len(),
                block_type: None,
                before_id: None,
                after_id: None,
                before_preview: None,
                after_preview: None,
                before_model: None,
                after_model: curr_model,
                gap_ms: None,
            }));
        };

        let parent_items = chain::materialize(&self.conn, &blobs_dir, &p_chain).unwrap_or_default();
        let parent_end_ms = p_ts.saturating_add(p_dur.max(0));
        let gap_ms = (curr_ts - parent_end_ms).max(0);

        let common_bound = parent_items.len().min(curr_items.len());
        let first_diff = (0..common_bound).find(|&i| parent_items[i] != curr_items[i]);
        let shared_prefix_blocks = first_diff.unwrap_or(common_bound);

        if !p_model.is_empty() && !curr_model.is_empty() && p_model != curr_model {
            return Ok(Some(CacheDiff {
                call_id,
                parent_call_id: Some(p_id),
                parent_via: Some(p_via),
                reason: "model_switched".into(),
                first_diff_index: first_diff,
                shared_prefix_blocks,
                parent_block_count: parent_items.len(),
                current_block_count: curr_items.len(),
                block_type: first_diff.map(|k| curr_items[k][..3.min(curr_items[k].len())].to_string()),
                before_id: first_diff.map(|k| parent_items[k].clone()),
                after_id: first_diff.map(|k| curr_items[k].clone()),
                before_preview: None,
                after_preview: None,
                before_model: Some(p_model),
                after_model: curr_model,
                gap_ms: Some(gap_ms),
            }));
        }

        if let Some(k) = first_diff {
            let b_id = parent_items[k].clone();
            let a_id = curr_items[k].clone();
            let btype = a_id[..3.min(a_id.len())].to_string();
            let (bp, ap) = diff_centered_previews(&blobs_dir, &b_id, &a_id, 2400);
            return Ok(Some(CacheDiff {
                call_id,
                parent_call_id: Some(p_id),
                parent_via: Some(p_via),
                reason: "prefix_mutated".into(),
                first_diff_index: Some(k),
                shared_prefix_blocks: k,
                parent_block_count: parent_items.len(),
                current_block_count: curr_items.len(),
                block_type: Some(btype),
                before_preview: Some(bp),
                after_preview: Some(ap),
                before_id: Some(b_id),
                after_id: Some(a_id),
                before_model: Some(p_model),
                after_model: curr_model,
                gap_ms: Some(gap_ms),
            }));
        }

        // 前缀完全未变：检查是否超过标准 5 分钟 Prompt Cache TTL
        let reason = if gap_ms >= 5 * 60 * 1000 {
            "ttl_expired"
        } else {
            "cache_miss_unmutated"
        };

        Ok(Some(CacheDiff {
            call_id,
            parent_call_id: Some(p_id),
            parent_via: Some(p_via),
            reason: reason.into(),
            first_diff_index: None,
            shared_prefix_blocks,
            parent_block_count: parent_items.len(),
            current_block_count: curr_items.len(),
            block_type: None,
            before_id: None,
            after_id: None,
            before_preview: None,
            after_preview: None,
            before_model: Some(p_model),
            after_model: curr_model,
            gap_ms: Some(gap_ms),
        }))
    }

    /// 物化单条调用从 `#0` 到末尾的完整请求块序列摘要（大块仅读头部 64 KiB + 文件大小，毫秒级返回）。
    pub fn materialize_request_blocks(&self, call_id: i64) -> Result<Option<Vec<SequenceBlock>>> {
        let Some((chain_id, delta_opt)): Option<(String, Option<String>)> = self
            .conn
            .query_row(
                "SELECT chain_id, delta FROM calls WHERE id = ?1",
                [call_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let blobs_dir = self.blobs_dir();
        let mut cids = chain::materialize(&self.conn, &blobs_dir, &chain_id).unwrap_or_default();
        if cids.is_empty() {
            if let Some(d) = delta_opt.as_deref() {
                cids = d
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
            }
        }
        let blocks = cids
            .into_iter()
            .enumerate()
            .map(|(idx, cid)| {
                // tl_ 可能在 20~60 KiB 范围，读 128 KiB 足以解析完整工具数组；多模态数 MB 大块仅读前 128 KiB
                let (bytes, raw_cap) = read_blob_capped(&blobs_dir, &cid, 128 * 1024);
                summarize_sequence_block(idx, &cid, &raw_cap, bytes, "request")
            })
            .collect();
        Ok(Some(blocks))
    }

    /// 安全按需读取单个内容寻址块 `blobs/<prefix>_<hex>`（防路径穿越）。
    pub fn read_content_blob(&self, cid: &str) -> Option<String> {
        let valid_prefix = matches!(
            cid.get(..3),
            Some("sy_" | "tl_" | "ur_" | "tc_" | "tr_" | "th_" | "rw_" | "rs_" | "gf_")
        );
        if !valid_prefix || cid.len() > 80 {
            return None;
        }
        let hex_part = &cid[3..];
        if hex_part.len() < 16 || !hex_part.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        std::fs::read_to_string(self.blobs_dir().join(cid)).ok()
    }
}

// ---------------------------------------------------------------------------
// 150 号 Step 3：零进程耦合的 24 字符定长唯一输出锚点因果匹配
// ---------------------------------------------------------------------------

const ANCHOR_CHARS: usize = 24;
const SPAWN_WINDOW_MS: i64 = 10 * 60 * 1000;
const RETURN_WINDOW_MS: i64 = 2 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnchorKind {
    Tc,
    Rs,
    UrQuote,
}

#[derive(Debug, Clone)]
enum AnchorSlot {
    Unique {
        chain_root: i64,
        call_id: i64,
        kind: AnchorKind,
        exact: [char; ANCHOR_CHARS],
    },
    Ambiguous,
}

#[derive(Debug, Clone, Default)]
struct CachedRespAnchors {
    tc_slices: Vec<[char; ANCHOR_CHARS]>,
    rs_slices: Vec<[char; ANCHOR_CHARS]>,
}

#[derive(Debug, Clone, Default)]
struct CachedInputText {
    norm_chars: Vec<char>,
    uuids: Vec<[u8; 36]>,
}

fn resp_anchor_cache() -> &'static Mutex<HashMap<(std::path::PathBuf, String), Arc<CachedRespAnchors>>> {
    static CACHE: OnceLock<Mutex<HashMap<(std::path::PathBuf, String), Arc<CachedRespAnchors>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn input_blob_cache() -> &'static Mutex<HashMap<(std::path::PathBuf, String), Arc<CachedInputText>>> {
    static CACHE: OnceLock<Mutex<HashMap<(std::path::PathBuf, String), Arc<CachedInputText>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn hash_char_window(win: &[char]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &c in win {
        h ^= c as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 剥离短 XML/HTML 标签并规整空白（保留自然语言与命令文本，最多取 `max_chars` 个字符）。
fn normalize_for_anchor(raw: &str, max_chars: usize) -> Vec<char> {
    let mut out: Vec<char> = Vec::with_capacity(raw.len().min(max_chars));
    let mut in_short_tag = false;
    let mut tag_buf: Vec<char> = Vec::new();
    let mut last_space = true;

    for ch in raw.chars() {
        if out.len() >= max_chars {
            break;
        }
        if in_short_tag {
            if ch == '>' {
                in_short_tag = false;
                tag_buf.clear();
                if !last_space {
                    out.push(' ');
                    last_space = true;
                }
            } else if tag_buf.len() >= 32 || ch.is_whitespace() && tag_buf.len() > 24 {
                // 非短标签，原样吐回
                in_short_tag = false;
                out.push('<');
                for &tc in &tag_buf {
                    if out.len() < max_chars {
                        out.push(tc);
                    }
                }
                tag_buf.clear();
                if out.len() < max_chars {
                    out.push(ch);
                }
                last_space = ch.is_whitespace();
            } else {
                tag_buf.push(ch);
            }
            continue;
        }
        if ch == '<' {
            in_short_tag = true;
            tag_buf.clear();
            continue;
        }
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    while out.last() == Some(&' ') {
        out.pop();
    }
    out
}

/// 排除纯文件路径切片（无内部空格且含 ≥2 个 `/`），避免两天后读同一文件夹被误关联。
fn is_bare_path_slice(win: &[char]) -> bool {
    let s: String = win.iter().collect();
    let t = s.trim_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`'));
    !t.contains(' ') && t.matches('/').count() >= 2
}

fn sample_anchor_slices(s: &str) -> Vec<[char; ANCHOR_CHARS]> {
    let chars = normalize_for_anchor(s, 4096);
    if chars.len() < ANCHOR_CHARS {
        return Vec::new();
    }
    let n = chars.len();
    let mut offsets = vec![0usize];
    if n >= ANCHOR_CHARS * 2 {
        offsets.push((n - ANCHOR_CHARS) / 2);
    }
    if n >= ANCHOR_CHARS * 3 {
        offsets.push(((n - ANCHOR_CHARS) * 3) / 4);
    }
    let mut res = Vec::with_capacity(offsets.len());
    for off in offsets {
        let slice = &chars[off..off + ANCHOR_CHARS];
        if !is_bare_path_slice(slice) {
            let mut arr = ['\0'; ANCHOR_CHARS];
            arr.copy_from_slice(slice);
            if !res.contains(&arr) {
                res.push(arr);
            }
        }
    }
    res
}

fn extract_ascii_uuids(s: &str) -> Vec<[u8; 36]> {
    let b = s.as_bytes();
    if b.len() < 36 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i + 36 <= b.len() {
        if b[i + 8] == b'-' && b[i + 13] == b'-' && b[i + 18] == b'-' && b[i + 23] == b'-' {
            let segs = [&b[i..i + 8], &b[i + 9..i + 13], &b[i + 14..i + 18], &b[i + 19..i + 23], &b[i + 24..i + 36]];
            if segs.iter().all(|seg| seg.iter().all(|c| c.is_ascii_hexdigit())) {
                let mut arr = [0u8; 36];
                for (k, &ch) in b[i..i + 36].iter().enumerate() {
                    arr[k] = ch.to_ascii_lowercase();
                }
                if !out.contains(&arr) {
                    out.push(arr);
                }
                i += 36;
                continue;
            }
        }
        i += 1;
    }
    out
}

const PATH_ONLY_TOOL_KEYS: &[&str] = &[
    "Path", "path", "file_path", "filePath", "TargetFile", "DirectoryPath", "Cwd", "cwd",
];

fn walk_response_json(v: &serde_json::Value, in_tool: bool, tc_out: &mut Vec<String>, rs_out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if in_tool && trimmed.starts_with('{') && trimmed.ends_with('}') {
                if let Ok(sub) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    walk_response_json(&sub, true, tc_out, rs_out);
                    return;
                }
            }
            if trimmed.chars().count() >= ANCHOR_CHARS {
                if in_tool {
                    tc_out.push(trimmed.to_string());
                } else {
                    rs_out.push(trimmed.to_string());
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                walk_response_json(item, in_tool, tc_out, rs_out);
            }
        }
        serde_json::Value::Object(map) => {
            let ty = map.get("type").and_then(serde_json::Value::as_str).unwrap_or("");
            if matches!(ty, "thinking" | "reasoning" | "redacted_thinking") {
                return;
            }
            if map.get("thought").and_then(serde_json::Value::as_bool) == Some(true) {
                return;
            }
            let is_tc = in_tool
                || matches!(ty, "tool_use" | "function_call" | "custom_tool_call")
                || map.contains_key("functionCall")
                || map.contains_key("tool_calls");
            for (k, val) in map {
                if matches!(
                    k.as_str(),
                    "signature" | "thoughtSignature" | "inlineData" | "b64_json" | "data" | "usage" | "usageMetadata"
                ) {
                    continue;
                }
                if is_tc && PATH_ONLY_TOOL_KEYS.contains(&k.as_str()) {
                    continue;
                }
                if matches!(k.as_str(), "functionCall" | "arguments" | "input") && (is_tc || k == "functionCall") {
                    walk_response_json(val, true, tc_out, rs_out);
                } else if matches!(
                    k.as_str(),
                    "text" | "content" | "parts" | "candidates" | "choices" | "message" | "output" | "messages"
                ) {
                    walk_response_json(val, is_tc, tc_out, rs_out);
                } else if is_tc {
                    walk_response_json(val, true, tc_out, rs_out);
                }
            }
        }
        _ => {}
    }
}

fn load_resp_anchors_cached(blobs_dir: &Path, rref: &str) -> Arc<CachedRespAnchors> {
    let key = (blobs_dir.to_path_buf(), rref.to_string());
    if let Ok(guard) = resp_anchor_cache().lock() {
        if let Some(hit) = guard.get(&key) {
            return Arc::clone(hit);
        }
    }
    let path = blobs_dir.join(rref);
    let raw = match std::fs::metadata(&path) {
        Ok(m) if m.len() <= 256 * 1024 => std::fs::read_to_string(&path).unwrap_or_default(),
        Ok(_) => read_blob_preview(blobs_dir, rref, 32_768),
        Err(_) => String::new(),
    };
    let mut parsed = CachedRespAnchors::default();
    if !raw.is_empty() {
        let mut tc_strs = Vec::new();
        let mut rs_strs = Vec::new();
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            walk_response_json(&v, false, &mut tc_strs, &mut rs_strs);
        } else {
            rs_strs.push(raw);
        }
        for s in &tc_strs {
            for sl in sample_anchor_slices(s) {
                if !parsed.tc_slices.contains(&sl) {
                    parsed.tc_slices.push(sl);
                }
            }
        }
        for s in &rs_strs {
            for sl in sample_anchor_slices(s) {
                if !parsed.rs_slices.contains(&sl) {
                    parsed.rs_slices.push(sl);
                }
            }
        }
    }
    let arc = Arc::new(parsed);
    if let Ok(mut guard) = resp_anchor_cache().lock() {
        if guard.len() > 16_384 {
            guard.clear();
        }
        guard.insert(key, Arc::clone(&arc));
    }
    arc
}

fn collect_non_binary_strings(v: &serde_json::Value, buf: &mut String) {
    match v {
        serde_json::Value::String(s) => {
            if buf.len() < 24_576 {
                if !buf.is_empty() {
                    buf.push(' ');
                }
                buf.push_str(s);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                if buf.len() >= 24_576 {
                    break;
                }
                collect_non_binary_strings(item, buf);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, val) in map {
                if matches!(k.as_str(), "data" | "inlineData" | "b64_json" | "signature" | "thoughtSignature") {
                    continue;
                }
                collect_non_binary_strings(val, buf);
            }
        }
        _ => {}
    }
}

fn load_input_blob_cached(blobs_dir: &Path, cid: &str) -> Arc<CachedInputText> {
    let key = (blobs_dir.to_path_buf(), cid.to_string());
    if let Ok(guard) = input_blob_cache().lock() {
        if let Some(hit) = guard.get(&key) {
            return Arc::clone(hit);
        }
    }
    let path = blobs_dir.join(cid);
    let raw = match std::fs::metadata(&path) {
        Ok(m) if m.len() <= 256 * 1024 => std::fs::read_to_string(&path).unwrap_or_default(),
        Ok(_) => read_blob_preview(blobs_dir, cid, 24_576),
        Err(_) => String::new(),
    };
    let mut parsed = CachedInputText::default();
    if !raw.is_empty() {
        let head = &raw[..raw.floor_char_boundary(32_768.min(raw.len()))];
        parsed.uuids = extract_ascii_uuids(head);
        let mut extracted = String::new();
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            collect_non_binary_strings(&v, &mut extracted);
        }
        let eff = if extracted.is_empty() { head } else { extracted.as_str() };
        parsed.norm_chars = normalize_for_anchor(eff, 4096);
    }
    let arc = Arc::new(parsed);
    if let Ok(mut guard) = input_blob_cache().lock() {
        if guard.len() > 16_384 {
            guard.clear();
        }
        guard.insert(key, Arc::clone(&arc));
    }
    arc
}

fn node_total_input(n: &TopologyNode) -> i64 {
    let cr = n.cache_read.max(0);
    let cw = n.cache_write.max(0);
    let raw = n.input_tokens.max(0);
    if n.cache_read_in_input {
        raw.max(cr)
    } else {
        raw + cr + cw
    }
}

fn node_has_tool(n: &TopologyNode) -> bool {
    let sr = n.stop_reason.as_deref().unwrap_or("");
    sr.eq_ignore_ascii_case("tool_use")
        || sr.eq_ignore_ascii_case("tool_calls")
        || sr.eq_ignore_ascii_case("function_call")
        || n.tool_preview.is_some()
        || n.delta_counts.tc > 0
        || n.delta_counts.tr > 0
}

fn resolve_causal_anchors(
    nodes: &mut [TopologyNode],
    aux_by_id: &HashMap<i64, NodeAuxMeta>,
    blobs_dir: &Path,
) {
    if nodes.len() <= 1 {
        return;
    }
    let idx_by_id: HashMap<i64, usize> = nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();

    // 1) 按 Step 1 已收敛的 prev_row_id ∪ session_ref 划分基础链（完全不读 pid / process_name）
    let mut uf_parent: Vec<usize> = (0..nodes.len()).collect();
    fn uf_find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    fn uf_union(p: &mut [usize], nodes: &[TopologyNode], a: usize, b: usize) {
        let ra = uf_find(p, a);
        let rb = uf_find(p, b);
        if ra != rb {
            if nodes[ra].id < nodes[rb].id {
                p[rb] = ra;
            } else {
                p[ra] = rb;
            }
        }
    }

    let mut asc_indices: Vec<usize> = (0..nodes.len()).collect();
    asc_indices.sort_by_key(|&i| (nodes[i].ts_ms, nodes[i].id));

    let mut by_sref: HashMap<&str, usize> = HashMap::new();
    for &i in &asc_indices {
        if let Some(pid_row) = nodes[i].prev_row_id {
            if let Some(&p_idx) = idx_by_id.get(&pid_row) {
                uf_union(&mut uf_parent, nodes, i, p_idx);
            }
        }
        if let Some(sr) = nodes[i].session_ref.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(&prev_idx) = by_sref.get(sr) {
                uf_union(&mut uf_parent, nodes, i, prev_idx);
            }
            by_sref.insert(sr, i);
        }
    }

    struct BaseChain {
        root_id: i64,
        members: Vec<usize>,
        start_ts: i64,
        end_ts: i64,
        start_input: i64,
        peak_input: i64,
        has_tool: bool,
        provider: String,
    }

    let mut chain_members: HashMap<i64, Vec<usize>> = HashMap::new();
    for &i in &asc_indices {
        let r_idx = uf_find(&mut uf_parent, i);
        chain_members.entry(nodes[r_idx].id).or_default().push(i);
    }
    if chain_members.len() <= 1 {
        return;
    }

    let mut chains: HashMap<i64, BaseChain> = HashMap::with_capacity(chain_members.len());
    let mut root_start_times: Vec<i64> = Vec::with_capacity(chain_members.len());
    let mut uuid_to_child_chain: HashMap<[u8; 36], i64> = HashMap::new();

    for (root_id, members) in chain_members {
        let first = &nodes[members[0]];
        let start_ts = first.ts_ms;
        let end_ts = members
            .iter()
            .map(|&m| nodes[m].ts_ms.saturating_add(nodes[m].duration_ms.max(0)))
            .max()
            .unwrap_or(start_ts);
        let start_input = node_total_input(first);
        let peak_input = members.iter().map(|&m| node_total_input(&nodes[m])).max().unwrap_or(0);
        let has_tool = members.iter().any(|&m| node_has_tool(&nodes[m]));
        if let Some(sr) = members
            .iter()
            .find_map(|&m| nodes[m].session_ref.as_deref().filter(|s| !s.is_empty()))
        {
            for u in extract_ascii_uuids(sr) {
                uuid_to_child_chain.insert(u, root_id);
            }
        }
        root_start_times.push(start_ts);
        chains.insert(
            root_id,
            BaseChain {
                root_id,
                members,
                start_ts,
                end_ts,
                start_input,
                peak_input,
                has_tool,
                provider: first.provider.clone(),
            },
        );
    }
    root_start_times.sort_unstable();

    // 2) 构建唯一锚点倒排表：
    //    - out_anchor_map 仅索引响应产出 (Tc / Rs)，避免子链首轮输入 ur_ 的 user_preview 与父链 Tc 撞键自毁！
    //    - ur_quote_map 单独索引用户提问 (UrQuote)，仅供 Compact 摘要回引与 1 轮起标题旁路查询。
    let mut out_anchor_map: HashMap<u64, AnchorSlot> = HashMap::new();
    let mut ur_quote_map: HashMap<u64, AnchorSlot> = HashMap::new();
    let insert_into = |map: &mut HashMap<u64, AnchorSlot>,
                       slice: [char; ANCHOR_CHARS],
                       chain_root: i64,
                       call_id: i64,
                       kind: AnchorKind| {
        let h = hash_char_window(&slice);
        match map.get(&h) {
            None => {
                map.insert(
                    h,
                    AnchorSlot::Unique {
                        chain_root,
                        call_id,
                        kind,
                        exact: slice,
                    },
                );
            }
            Some(AnchorSlot::Unique {
                chain_root: existing_root,
                ..
            }) if *existing_root != chain_root => {
                map.insert(h, AnchorSlot::Ambiguous);
            }
            _ => {}
        }
    };

    for ch in chains.values() {
        let mlen = ch.members.len();
        for (pos, &n_idx) in ch.members.iter().enumerate() {
            let node = &nodes[n_idx];
            if let Some(up) = node.user_preview.as_deref() {
                if !up.starts_with("Classify the following command") {
                    for sl in sample_anchor_slices(up) {
                        insert_into(&mut ur_quote_map, sl, ch.root_id, node.id, AnchorKind::UrQuote);
                    }
                }
            }
            let is_tail = pos + 2 >= mlen;
            let lo = root_start_times.partition_point(|&t| t < node.ts_ms - 1_000);
            let near_any_root = lo < root_start_times.len()
                && root_start_times[lo] <= node.ts_ms + SPAWN_WINDOW_MS;
            if !is_tail && !near_any_root {
                continue;
            }
            let Some(rref) = aux_by_id
                .get(&node.id)
                .and_then(|a| a.response_blob_ref.as_deref())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let parsed = load_resp_anchors_cached(blobs_dir, rref);
            if near_any_root {
                for &sl in &parsed.tc_slices {
                    insert_into(&mut out_anchor_map, sl, ch.root_id, node.id, AnchorKind::Tc);
                }
            }
            if is_tail {
                for &sl in &parsed.rs_slices {
                    insert_into(&mut out_anchor_map, sl, ch.root_id, node.id, AnchorKind::Rs);
                }
            }
        }
    }

    if out_anchor_map.is_empty() && ur_quote_map.is_empty() && uuid_to_child_chain.is_empty() {
        return;
    }

    // 3) 正向扫描每条链首轮新增 ur_（识别 Compact 续接、Subagent 派发、1 轮 Sidecar）
    let mut sorted_roots: Vec<i64> = chains.keys().copied().collect();
    sorted_roots.sort_by_key(|rid| (chains[rid].start_ts, *rid));

    let mut matched_chains: HashMap<i64, (i64, i64, &'static str)> = HashMap::new();

    for &rid in &sorted_roots {
        let ch = &chains[&rid];
        let first_idx = ch.members[0];
        let first_node = &nodes[first_idx];
        let Some(aux) = aux_by_id.get(&first_node.id) else {
            continue;
        };
        let Some(delta_str) = aux.delta_raw.as_deref() else {
            continue;
        };
        let mut ur_chars: Vec<char> = Vec::new();
        for cid in delta_str.split(',').filter(|s| s.starts_with("ur_")) {
            let loaded = load_input_blob_cached(blobs_dir, cid);
            if !loaded.norm_chars.is_empty() {
                if !ur_chars.is_empty() {
                    ur_chars.push(' ');
                }
                let rem = 4096usize.saturating_sub(ur_chars.len());
                ur_chars.extend_from_slice(&loaded.norm_chars[..loaded.norm_chars.len().min(rem)]);
                if ur_chars.len() >= 4096 {
                    break;
                }
            }
        }
        if ur_chars.len() < ANCHOR_CHARS {
            continue;
        }

        // 先查响应产出锚点 (Tc / Rs)，未命中再在需要时查历史提问引用锚点 (UrQuote)
        for win in ur_chars.windows(ANCHOR_CHARS) {
            let h = hash_char_window(win);
            if let Some(AnchorSlot::Unique {
                chain_root: prod_rid,
                call_id: prod_cid,
                kind,
                exact,
            }) = out_anchor_map.get(&h)
            {
                if *prod_rid != rid && exact == win {
                    let prod_node = &nodes[idx_by_id[prod_cid]];
                    if prod_node.ts_ms <= first_node.ts_ms + 1_000 {
                        let prod_ch = &chains[prod_rid];
                        let no_overlap = ch.start_ts >= prod_ch.end_ts - 2_000;
                        let same_prov = ch.provider == prod_ch.provider;
                        if *kind == AnchorKind::Rs
                            && no_overlap
                            && same_prov
                            && (aux.is_compact_marker
                                || (prod_ch.peak_input >= 25_000
                                    && prod_ch.members.len() == 1
                                    && !prod_ch.has_tool
                                    && ch.start_input < (prod_ch.peak_input * 3) / 4))
                        {
                            matched_chains.insert(rid, (*prod_rid, *prod_cid, "compact"));
                            break;
                        }
                        let dt = first_node.ts_ms - prod_node.ts_ms;
                        if *kind == AnchorKind::Tc && (-1_000..=SPAWN_WINDOW_MS).contains(&dt) {
                            matched_chains.insert(rid, (*prod_rid, *prod_cid, "spawn"));
                            break;
                        }
                    }
                }
            }

            if aux.is_compact_marker || (ch.members.len() == 1 && !ch.has_tool) {
                if let Some(AnchorSlot::Unique {
                    chain_root: prod_rid,
                    call_id: prod_cid,
                    kind: AnchorKind::UrQuote,
                    exact,
                }) = ur_quote_map.get(&h)
                {
                    if *prod_rid != rid && exact == win {
                        let prod_node = &nodes[idx_by_id[prod_cid]];
                        if prod_node.ts_ms <= first_node.ts_ms + 1_000 {
                            let prod_ch = &chains[prod_rid];
                            if aux.is_compact_marker
                                && ch.start_ts >= prod_ch.end_ts - 2_000
                                && ch.provider == prod_ch.provider
                            {
                                matched_chains.insert(rid, (*prod_rid, *prod_cid, "compact"));
                                break;
                            }
                            let dt = first_node.ts_ms - prod_node.ts_ms;
                            if ch.members.len() == 1
                                && !ch.has_tool
                                && (-1_000..=SPAWN_WINDOW_MS).contains(&dt)
                            {
                                matched_chains.insert(rid, (*prod_rid, *prod_cid, "spawn"));
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    // 4) 回向扫描（Return：在未命中 Spawn 的候选子链结束后 2 分钟内，父链新增 tr_ / 非首轮 ur_ 包含子链末轮 rs_ 或子链 UUID）
    let unmatched_children: Vec<(i64, i64, i64)> = sorted_roots
        .iter()
        .filter(|&&rid| !matched_chains.contains_key(&rid))
        .map(|&rid| (rid, chains[&rid].start_ts, chains[&rid].end_ts))
        .collect();

    if !unmatched_children.is_empty() {
        for &parent_rid in &sorted_roots {
            let pch = &chains[&parent_rid];
            for (pos, &n_idx) in pch.members.iter().enumerate() {
                let n = &nodes[n_idx];
                // 仅当存在某个未匹配子链在 [n.ts_ms - RETURN_WINDOW_MS, n.ts_ms + 2000] 内刚结束时才读取 tr_/ur_！
                let any_recent_child = unmatched_children.iter().any(|&(crid, c_start, c_end)| {
                    crid != parent_rid
                        && pch.start_ts <= c_start + 5_000
                        && n.ts_ms >= c_end - 2_000
                        && n.ts_ms <= c_end + RETURN_WINDOW_MS
                });
                if !any_recent_child {
                    continue;
                }
                let Some(delta_str) = aux_by_id.get(&n.id).and_then(|a| a.delta_raw.as_deref()) else {
                    continue;
                };
                let mut ret_chars: Vec<char> = Vec::new();
                let mut ret_uuids: Vec<[u8; 36]> = Vec::new();
                for cid in delta_str.split(',') {
                    let take = cid.starts_with("tr_") || (pos > 0 && cid.starts_with("ur_"));
                    if !take {
                        continue;
                    }
                    let loaded = load_input_blob_cached(blobs_dir, cid);
                    for &u in &loaded.uuids {
                        if !ret_uuids.contains(&u) {
                            ret_uuids.push(u);
                        }
                    }
                    if !loaded.norm_chars.is_empty() && ret_chars.len() < 4096 {
                        if !ret_chars.is_empty() {
                            ret_chars.push(' ');
                        }
                        let rem = 4096usize.saturating_sub(ret_chars.len());
                        ret_chars.extend_from_slice(&loaded.norm_chars[..loaded.norm_chars.len().min(rem)]);
                    }
                }

                for u in &ret_uuids {
                    if let Some(&crid) = uuid_to_child_chain.get(u) {
                        if crid != parent_rid && !matched_chains.contains_key(&crid) {
                            let cch = &chains[&crid];
                            if pch.start_ts <= cch.start_ts + 5_000
                                && n.ts_ms >= cch.end_ts - 2_000
                                && n.ts_ms <= cch.end_ts + RETURN_WINDOW_MS
                            {
                                matched_chains.insert(crid, (parent_rid, n.id, "return"));
                            }
                        }
                    }
                }

                if ret_chars.len() >= ANCHOR_CHARS {
                    for win in ret_chars.windows(ANCHOR_CHARS) {
                        let h = hash_char_window(win);
                        if let Some(AnchorSlot::Unique {
                            chain_root: crid,
                            kind: AnchorKind::Rs,
                            exact,
                            ..
                        }) = out_anchor_map.get(&h)
                        {
                            if *crid != parent_rid
                                && exact == win
                                && !matched_chains.contains_key(crid)
                            {
                                let cch = &chains[crid];
                                if pch.start_ts <= cch.start_ts + 5_000
                                    && n.ts_ms >= cch.end_ts - 2_000
                                    && n.ts_ms <= cch.end_ts + RETURN_WINDOW_MS
                                {
                                    matched_chains.insert(*crid, (parent_rid, n.id, "return"));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 5) 写回每条被关联链根节点的 causal_parent_id / causal_kind（附防环护栏）
    for (child_rid, (parent_rid, parent_cid, kind)) in &matched_chains {
        let cch = &chains[child_rid];
        let pch = &chains[parent_rid];
        if *kind != "compact"
            && pch.start_ts > cch.start_ts + 2_000
            && pch.members.len() <= cch.members.len()
        {
            continue;
        }
        // 避免 A <-> B 互指环
        if matched_chains
            .get(parent_rid)
            .is_some_and(|(gp, _, _)| gp == child_rid)
            && parent_rid > child_rid
        {
            continue;
        }
        let first_idx = cch.members[0];
        nodes[first_idx].causal_parent_id = Some(*parent_cid);
        nodes[first_idx].causal_kind = Some((*kind).to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{CallMetrics, Store, StoreEvent};
    use llm_inspector_llm_protocol::canonical::{
        BlobsDir, TYPE_SYSTEM, TYPE_TOOL_RESULT, TYPE_TOOLS, TYPE_USER, make_content_id,
    };
    use llm_inspector_llm_protocol::chain_values;
    use serde_json::json;

    fn emit_chain_call(
        store: &Store,
        _blobs: &BlobsDir,
        flow: u64,
        key: &str,
        ts_ms: u64,
        pid: u32,
        proc_name: &str,
        model: &str,
        cids: Vec<String>,
        session_ref: Option<&str>,
        in_tok: u64,
        out_tok: u64,
        cache_read: u64,
        metrics: CallMetrics,
    ) {
        let (chain_id, steps) = chain_values(&cids);
        let chain_m1 = if steps.len() >= 2 {
            steps[steps.len() - 2].clone()
        } else {
            String::new()
        };
        let mut mount_candidates: Vec<String> = steps[..steps.len().saturating_sub(1)].to_vec();
        mount_candidates.reverse();
        store.send(StoreEvent::CallStart {
            flow,
            chain_id,
            mount_candidates,
            content_ids: cids,
            chain_m1,
            head_json: "{}".into(),
            runtime_key: key.into(),
            source: proc_name.into(),
            provider: "AnthropicMessages".into(),
            model: model.into(),
            ts_start: ts_ms,
            pid: Some(pid),
            process_name: Some(proc_name.into()),
            destination: "api.anthropic.com".into(),
            parent_response_ref: None,
            session_ref: session_ref.map(str::to_string),
            is_stateful_turn: false,
        });
        store.send(StoreEvent::LlmCall {
            flow,
            source: proc_name.into(),
            call_id: key.into(),
            ts_ms: ts_ms + 500,
            pid: Some(pid),
            process_name: Some(proc_name.into()),
            destination: "api.anthropic.com".into(),
            provider: "AnthropicMessages".into(),
            model: model.into(),
            input_tokens: in_tok,
            output_tokens: out_tok,
            cache_read,
            cache_write: 0,
            cache_read_in_input: false,
            stop_reason: "end_turn".into(),
            parser_errors: 0,
            duration_ms: 500,
            request_json: None,
            response_json: Some(json!({"content":[{"type":"text","text":"ok"}]}).to_string()),
            parent_response_ref: None,
            response_ref: None,
            session_ref: session_ref.map(str::to_string),
            metrics,
        });
    }

    #[test]
    fn concurrent_sessions_fork_dag_anatomy_and_cache_diff() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = BlobsDir(Some(dir.path().join("blobs")));
        let mut store = Store::open(dir.path()).unwrap();

        let sy1 = make_content_id(TYPE_SYSTEM, &json!("sys prompt v1"), &blobs);
        let tl1 = make_content_id(TYPE_TOOLS, &json!(["bash", "read"]), &blobs);
        let ur_a1 = make_content_id(TYPE_USER, &json!("session A turn 1"), &blobs);
        let tr_a2 = make_content_id(
            TYPE_TOOL_RESULT,
            &json!("x".repeat(12_000)),
            &blobs,
        );
        let ur_a2_fork = make_content_id(TYPE_USER, &json!("session A retry branch"), &blobs);

        let ur_b1 = make_content_id(TYPE_USER, &json!("session B turn 1"), &blobs);
        let ur_b2 = make_content_id(TYPE_USER, &json!("session B turn 2"), &blobs);

        // 单进程 (pid=777, "Edge") 并发两条独立会话 A 与 B，且会话 A 在第 1 轮后分叉出两条子调用 (DAG)
        emit_chain_call(
            &store,
            &blobs,
            1,
            "rt:a1",
            10_000,
            777,
            "Edge",
            "claude-sonnet-4",
            vec![sy1.clone(), tl1.clone(), ur_a1.clone()],
            None,
            1000,
            100,
            0,
            CallMetrics {
                ttft_ms: Some(240),
                first_output_ms: Some(410),
                conn_reused: Some(false),
                connect_ms: Some(120),
                wire_req_bytes: Some(800),
                wire_resp_bytes: Some(400),
                abort_source: None,
            },
        );
        emit_chain_call(
            &store,
            &blobs,
            2,
            "rt:b1",
            11_000,
            777,
            "Edge",
            "claude-sonnet-4",
            vec![sy1.clone(), tl1.clone(), ur_b1.clone()],
            None,
            1000,
            100,
            900,
            CallMetrics::default(),
        );
        // A 的分支 1（#3，引入 12KB 大体积 tr_a2）
        emit_chain_call(
            &store,
            &blobs,
            1,
            "rt:a2_main",
            12_000,
            777,
            "Edge",
            "claude-sonnet-4",
            vec![sy1.clone(), tl1.clone(), ur_a1.clone(), tr_a2.clone()],
            None,
            4000,
            200,
            1000,
            CallMetrics {
                ttft_ms: Some(180),
                first_output_ms: Some(180),
                conn_reused: Some(true),
                connect_ms: Some(0),
                ..Default::default()
            },
        );
        // B 的第 2 轮（#4，挂到 #2，绝不串到 #1/#3）
        emit_chain_call(
            &store,
            &blobs,
            2,
            "rt:b2",
            13_000,
            777,
            "Edge",
            "claude-sonnet-4",
            vec![sy1.clone(), tl1.clone(), ur_b1.clone(), ur_b2.clone()],
            None,
            1500,
            120,
            1000,
            CallMetrics::default(),
        );
        // A 的重试分叉 2（#5，同样挂到 #1 → 形成分叉 DAG）
        emit_chain_call(
            &store,
            &blobs,
            1,
            "rt:a2_fork",
            14_000,
            777,
            "Edge",
            "claude-sonnet-4",
            vec![sy1.clone(), tl1.clone(), ur_a1.clone(), ur_a2_fork.clone()],
            None,
            1400,
            90,
            1000,
            CallMetrics::default(),
        );

        // 缓存雪崩三类根因构造：
        // #6：tl_ 工具顺序突变（挂在 #3 的 sy1 前缀上）
        let tl_mutated = make_content_id(TYPE_TOOLS, &json!(["read", "bash"]), &blobs);
        let ur_a3 = make_content_id(TYPE_USER, &json!("turn after tool reorder"), &blobs);
        emit_chain_call(
            &store,
            &blobs,
            1,
            "rt:tl_mut",
            15_000,
            777,
            "Edge",
            "claude-sonnet-4",
            vec![
                sy1.clone(),
                tl_mutated.clone(),
                ur_a1.clone(),
                tr_a2.clone(),
                ur_a3.clone(),
            ],
            None,
            4200,
            100,
            200,
            CallMetrics::default(),
        );

        // #7：> 5 分钟 TTL 过期（与 #6 前缀完全一致，时间隔了 6 分钟）
        let ur_a4 = make_content_id(TYPE_USER, &json!("after lunch"), &blobs);
        emit_chain_call(
            &store,
            &blobs,
            1,
            "rt:ttl_exp",
            15_000 + 6 * 60 * 1000,
            777,
            "Edge",
            "claude-sonnet-4",
            vec![
                sy1.clone(),
                tl_mutated.clone(),
                ur_a1.clone(),
                tr_a2.clone(),
                ur_a3.clone(),
                ur_a4.clone(),
            ],
            None,
            4500,
            100,
            0,
            CallMetrics::default(),
        );

        // #8：第 0 块 sy_ 动态时间戳突变（新进程 pid=888 连续两轮，第 2 轮 sy_ 变了导致 prev_id 为空）
        let ur_c1 = make_content_id(TYPE_USER, &json!("hello c1"), &blobs);
        emit_chain_call(
            &store,
            &blobs,
            9,
            "rt:c1",
            600_000,
            888,
            "codex",
            "claude-sonnet-4",
            vec![sy1.clone(), tl1.clone(), ur_c1.clone()],
            None,
            1000,
            80,
            0,
            CallMetrics::default(),
        );
        let sy_ts_mut = make_content_id(TYPE_SYSTEM, &json!("sys prompt v1 @ 12:01:05"), &blobs);
        let ur_c2 = make_content_id(TYPE_USER, &json!("hello c2"), &blobs);
        emit_chain_call(
            &store,
            &blobs,
            9,
            "rt:c2_sy_mut",
            605_000,
            888,
            "codex",
            "claude-sonnet-4",
            vec![
                sy_ts_mut.clone(),
                tl1.clone(),
                ur_c1.clone(),
                ur_c2.clone(),
            ],
            None,
            1200,
            80,
            0,
            CallMetrics::default(),
        );

        store.close();
        let q = Query::open(&dir.path().join("traces.sqlite")).unwrap();

        // 1) 验证单进程双并发不串链 + 分叉 DAG + L3 字段回读
        let nodes = q
            .analytics_nodes(
                100,
                None,
                &CallFilter {
                    pid: Some(777),
                    ..Default::default()
                },
            )
            .unwrap();
        let by_id: HashMap<i64, &TopologyNode> = nodes.iter().map(|n| (n.id, n)).collect();
        assert_eq!(by_id[&1].prev_row_id, None);
        assert_eq!(by_id[&1].ttft_ms, Some(240));
        assert_eq!(by_id[&1].first_output_ms, Some(410));
        assert_eq!(by_id[&1].conn_reused, Some(false));
        assert_eq!(by_id[&2].prev_row_id, None, "会话 B 首轮独立成根");
        assert_eq!(by_id[&3].prev_row_id, Some(1), "A 主分支挂 #1");
        assert_eq!(by_id[&3].conn_reused, Some(true));
        assert_eq!(by_id[&4].prev_row_id, Some(2), "B 第 2 轮精确挂 #2，不串 A");
        assert_eq!(by_id[&5].prev_row_id, Some(1), "A 重试分支同样挂 #1（DAG 分叉）");

        // 2) 验证 slice_anatomy：选段 [#3, #5] 只统计选段内新增 delta，不把继承自 #1 的 sy1/tl1/ur_a1 计入新增，且揪出 #3 引入的 12KB tr_a2
        let anatomy = q
            .slice_anatomy(&SliceAnatomyReq {
                call_ids: vec![3, 5],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(anatomy.call_count, 2);
        assert_eq!(anatomy.inherited_prefix_blocks, 3, "继承自 #1 的 sy+tl+ur");
        assert_eq!(anatomy.total_delta_blocks, 2, "选段内仅新增 tr_a2 与 ur_a2_fork");
        assert_eq!(anatomy.top_heavy_blobs[0].content_id, tr_a2);
        assert_eq!(anatomy.top_heavy_blobs[0].introduced_at_call_id, 3);
        assert!(anatomy.top_heavy_blobs[0].bytes >= 12_000);

        // 3) 验证 cache_diff 准确区分 tl_ 变化、>5min TTL 过期、sy_ 动态时间戳突变
        let diff_tl = q.cache_diff(6).unwrap().unwrap();
        assert_eq!(diff_tl.reason, "prefix_mutated");
        assert_eq!(diff_tl.first_diff_index, Some(1));
        assert_eq!(diff_tl.block_type.as_deref(), Some("tl_"));

        let diff_ttl = q.cache_diff(7).unwrap().unwrap();
        assert_eq!(diff_ttl.reason, "ttl_expired");
        assert_eq!(diff_ttl.first_diff_index, None);
        assert!(diff_ttl.gap_ms.unwrap() >= 5 * 60 * 1000);

        let diff_sy = q.cache_diff(9).unwrap().unwrap();
        assert_eq!(diff_sy.reason, "prefix_mutated");
        assert_eq!(diff_sy.first_diff_index, Some(0));
        assert_eq!(diff_sy.block_type.as_deref(), Some("sy_"));
    }

    #[test]
    fn explain_query_plan_uses_indexes_and_5000_nodes_under_budget() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("perf.sqlite");
        let conn = crate::schema::init_db(&db_path).unwrap();

        // 验证 EXPLAIN QUERY PLAN：所有子查询与主查询均走索引 SEARCH，无全表 SCAN calls p
        let plan_sql = format!(
            "EXPLAIN QUERY PLAN
             SELECT c.id, {ANALYTICS_PARENT_EXPR}
             FROM calls c
             WHERE c.provider != 'Unknown' AND c.id >= 100 AND c.id <= 500 AND COALESCE(c.process_name, '') IN ('at')
             ORDER BY c.id DESC LIMIT 1000"
        );
        let details: Vec<String> = {
            let mut stmt = conn.prepare(&plan_sql).unwrap();
            stmt.query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        for d in &details {
            assert!(
                !d.contains("SCAN p") && !d.contains("SCAN cp"),
                "父节点解析严禁全表扫，实际计划：{details:?}"
            );
        }

        // 构造 5,000 条多进程多分支链数据，验证单次批量拓扑查询耗时
        let tx = conn.unchecked_transaction().unwrap();
        for i in 1..=5000i64 {
            let proc_name = if i % 2 == 0 { "at" } else { "codex" };
            let chain = format!("ar:node:{i}");
            let prev = if i > 2 {
                Some(format!("ar:node:{}", i - 2))
            } else {
                None
            };
            let delta = if i <= 2 {
                "sy_root,tl_root,ur_1"
            } else if i % 10 == 0 {
                "ur_next,tc_1,tr_1"
            } else {
                "tc_1,tr_1"
            };
            tx.execute(
                "INSERT INTO calls (id, ts_ms, duration_ms, runtime_key, chain_id, prev_id, delta,
                                    provider, model, pid, process_name, input_tokens, output_tokens,
                                    cache_read, completeness)
                 VALUES (?1, ?2, 300, ?3, ?4, ?5, ?6, 'OpenAiResponses', 'gpt-5', ?7, ?8, ?9, 120, ?10, 'Complete')",
                rusqlite::params![
                    i,
                    1_798_000_000_000i64 + i * 1000,
                    format!("rt:{i}"),
                    chain,
                    prev,
                    delta,
                    1000 + (i % 2),
                    proc_name,
                    2000 + i * 10,
                    1800 + i * 10,
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        drop(conn);

        let q = Query::open(&db_path).unwrap();
        // 预热一次 SQLite page cache 后测量真实 5,000 条全量拓扑解析耗时
        let _ = q.analytics_nodes(100, None, &CallFilter::default()).unwrap();
        let t0 = std::time::Instant::now();
        let all = q
            .analytics_nodes(5000, None, &CallFilter::default())
            .unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(all.len(), 5000);
        assert_eq!(all[0].id, 5000);
        assert_eq!(all[0].prev_row_id, Some(4998));
        assert_eq!(all[0].prev_via.as_deref(), Some("chain_id"));
        assert!(
            elapsed.as_millis() < 150,
            "5,000 节点批量拓扑查询应极速完成（目标 <30ms，CI/调试态放宽护栏 150ms），实测 {:?}",
            elapsed
        );
    }

    #[test]
    fn pid_blind_150_chains_subagents_compacts_and_vetoes_boilerplate() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pid_blind.sqlite");
        let blobs_path = dir.path().join("blobs");
        std::fs::create_dir_all(&blobs_path).unwrap();
        let blobs = BlobsDir(Some(blobs_path.clone()));
        let conn = crate::schema::init_db(&db_path).unwrap();

        let sy1 = make_content_id(TYPE_SYSTEM, &json!("System v1"), &blobs);
        let sy2 = make_content_id(TYPE_SYSTEM, &json!("System v2 dynamic clock 17:05"), &blobs);
        let tl1 = make_content_id(TYPE_TOOLS, &json!([{"name": "Task"}]), &blobs);
        let ur_agents = make_content_id(
            TYPE_USER,
            &json!("# AGENTS.md instructions for repo\nFollow local rules."),
            &blobs,
        );
        let ur_main1 = make_content_id(
            TYPE_USER,
            &json!("请帮我用 34 个指标技能包跑一份 2026 年 8 月的专病月报数据并核对异常值"),
            &blobs,
        );
        let ur_main2 = make_content_id(
            TYPE_USER,
            &json!("很好，再把异常指标单独导出成复核清单"),
            &blobs,
        );
        let ur_codex_b = make_content_id(
            TYPE_USER,
            &json!("另一个完全独立的窗口：帮我检查樱桃键盘 Option 与 Command 映射设置"),
            &blobs,
        );
        let ur_sub1 = make_content_id(
            TYPE_USER,
            &json!("子任务指令：真实执行 workspace/outputs/05-skills 下全部 34 个指标技能包并输出 2026-08 汇总"),
            &blobs,
        );
        let ur_sub2 = make_content_id(TYPE_TOOL_RESULT, &json!("34/34 executed ok"), &blobs);
        let ur_compact = make_content_id(
            TYPE_USER,
            &json!("<CONTEXT_SUMMARY>\nUser previously asked: 请帮我用 34 个指标技能包跑一份 2026 年 8 月的专病月报数据并核对异常值\n</CONTEXT_SUMMARY>\n继续下一步归档"),
            &blobs,
        );
        let ur_late_observer = make_content_id(
            TYPE_TOOL_RESULT,
            &json!("30 分钟后日志巡检读到旧输出：樱桃键盘左下角建议把 Alt 映射为 Command 键即可顺手使用"),
            &blobs,
        );

        // 写响应 blob（主会话第 2 轮通过 tc_ 派发 Subagent；独立会话 #3 产出一段回复供测试 30 分钟后观察者悖论防误伤）
        std::fs::write(
            blobs_path.join("rb_main2"),
            serde_json::to_vec(&json!({
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_sub_1",
                    "name": "Task",
                    "input": {
                        "Path": "/Users/demo/same/repo",
                        "prompt": "子任务指令：真实执行 workspace/outputs/05-skills 下全部 34 个指标技能包并输出 2026-08 汇总"
                    }
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            blobs_path.join("rb_codex_b"),
            serde_json::to_vec(&json!({
                "content": [{"type": "text", "text": "樱桃键盘左下角建议把 Alt 映射为 Command 键即可顺手使用"}]
            }))
            .unwrap(),
        )
        .unwrap();

        // 全程 pid = NULL, process_name = NULL！
        // #1: 主会话第 1 轮 (t=1000)
        // #2: 主会话第 2 轮，sy1 突变为 sy2 导致 prev_id=NULL，但 delta 重发了 [sy2, tl1, ur_main1, ur_main2] → 应按 first_ur_id 自动续链到 #1！
        // #3: 同目录另一独立会话，虽通过 prefix 误挂到 #1 的共享引导块，但 session_ref 不同 ("sess-B" vs "sess-A") → 应一票否决拆开！
        // #4..#5: #2 通过 Task 工具派生的 2 轮 Subagent (t=2500..3500) → #4 应标 causal_parent_id=Some(2), causal_kind="spawn"！
        // #6: 主会话在 t=10_000 触发 Compact 重开链 (<CONTEXT_SUMMARY> 引用 #1 原话) → #6 应标 causal_parent_id=Some(1), causal_kind="compact"！
        // #7: 30 分钟后 (t=2_000_000) 主会话续轮在 tr_ 里读到了 #3 的历史输出 → 超出 2 分钟回填窗，#3 绝不能被误吸为 #7 的子会话！
        let rows_sql = [
            (
                1i64,
                1_000i64,
                "c1",
                None::<&str>,
                format!("{sy1},{tl1},{ur_agents},{ur_main1}"),
                Some("sess-A"),
                None::<&str>,
            ),
            (
                2,
                2_000,
                "c2",
                None,
                format!("{sy2},{tl1},{ur_main1},{ur_main2}"),
                None,
                Some("rb_main2"),
            ),
            (
                3,
                2_200,
                "c3",
                Some("c1"),
                ur_codex_b.clone(),
                Some("sess-B"),
                Some("rb_codex_b"),
            ),
            (
                4,
                2_500,
                "c4",
                None,
                format!("{sy1},{tl1},{ur_sub1}"),
                None,
                None,
            ),
            (
                5,
                3_500,
                "c5",
                Some("c4"),
                ur_sub2.clone(),
                None,
                None,
            ),
            (
                6,
                10_000,
                "c6",
                None,
                format!("{sy2},{tl1},{ur_compact}"),
                None,
                None,
            ),
            (
                7,
                2_000_000,
                "c7",
                Some("c6"),
                ur_late_observer,
                None,
                None,
            ),
        ];

        for (id, ts, cid, prev, delta, sref, rb) in rows_sql {
            conn.execute(
                "INSERT INTO calls (id, ts_ms, duration_ms, runtime_key, chain_id, prev_id, delta,
                                    provider, model, pid, process_name, input_tokens, output_tokens,
                                    completeness, session_ref, response_blob_ref)
                 VALUES (?1, ?2, 300, ?3, ?4, ?5, ?6, 'AnthropicMessages', 'claude-4', NULL, NULL,
                         32000, 200, 'Complete', ?7, ?8)",
                rusqlite::params![id, ts, format!("rk:{id}"), cid, prev, delta, sref, rb],
            )
            .unwrap();
        }
        drop(conn);

        let q = Query::open(&db_path).unwrap();
        let nodes = q
            .analytics_nodes(100, None, &CallFilter::default())
            .unwrap();
        let by_id: HashMap<i64, &TopologyNode> = nodes.iter().map(|n| (n.id, n)).collect();

        assert_eq!(
            by_id[&2].prev_row_id,
            Some(1),
            "sy_ 动态刷新导致未挂载时应按首条人类 ur_<sha256> 自动续链"
        );
        assert_eq!(by_id[&2].prev_via.as_deref(), Some("first_ur_id"));

        assert_eq!(
            by_id[&3].prev_row_id, None,
            "session_ref 冲突 (sess-B != sess-A) 必须一票否决假挂载"
        );
        assert_eq!(
            by_id[&3].causal_parent_id, None,
            "30 分钟后日志回读不得跨越 2 分钟回填护栏误挂为子会话"
        );

        assert_eq!(by_id[&4].causal_parent_id, Some(2));
        assert_eq!(by_id[&4].causal_kind.as_deref(), Some("spawn"));

        assert_eq!(by_id[&6].causal_parent_id, Some(1));
        assert_eq!(by_id[&6].causal_kind.as_deref(), Some("compact"));
    }
}
