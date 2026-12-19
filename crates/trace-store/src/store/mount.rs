//! 100 号 §3.3：Pending 行的三级 `prev_id` 挂载。
//!
//! 每行只存第 k 轮新增的问（`delta`）与答（`CallEnd` 补）；`prev_id` 指向本机
//! 抓到的上一轮。找上一轮：
//! - ① 带上一轮响应 id（store:true / WS 增量轮）：按 `response_ref` 反查父行，
//!   链值从父行**续算**——增量轮的 chain_id 等于全量序列从头算的值，之后客户端
//!   断线重连改发全量历史时才挂得上
//! - ② 带全量历史（常态）：前缀哈希挂载（60/68 号）
//! - ③ 只有会话号（网页方言）：同会话最近一行；链值以 runtime_key 为种子——
//!   这类请求只含当轮新输入，两轮同发"继续"内容相同，纯内容哈希会撞键
//!
//! 119 号的三处提速：一行和它的前缀索引在一个事务里落库；前缀索引只写挂载点之后的
//! 候选；② 里先看这段历史的第一步在不在库里，不在就不逐个候选查（[`Histories`]）。
//!
//! 118 号：带引用不等于增量。引用指向有内容的行才按引用续算；指向找不到的响应或没有内容的
//! 行时看请求头的 `store`：显式 `false`（codex）是带着全量历史的帧，走 ②；否则按局部链首。
//! 显式 `store:false` 的请求引用有内容的行、又把历史带了一遍的，也按全量处理。
//! 同一段历史再来一次时照常落一行，链值加 `_retry:` 后缀让开唯一约束。

use std::collections::HashSet;
use std::path::Path;

use anyhow::Result;
use llm_inspector_llm_protocol::canonical::BlobsDir;
use llm_inspector_llm_protocol::{
    TYPE_ARRAY, chain_values_with_seed, decode_chain_digest, map_responses_output_ids,
};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use super::chain::{self, Histories};

/// `StoreEvent::CallStart` 的净荷。
pub(crate) struct CallStartRow {
    pub flow: u64,
    /// 仅第 ② 级使用
    pub chain_id: String,
    pub mount_candidates: Vec<String>,
    pub chain_m1: String,
    pub content_ids: Vec<String>,
    pub head_json: String,
    /// 两段写配对键（每轮唯一）
    pub runtime_key: String,
    pub source: String,
    pub provider: String,
    pub model: String,
    pub ts_start: u64,
    pub pid: Option<u32>,
    pub process_name: Option<String>,
    pub destination: String,
    pub parent_response_ref: Option<String>,
    pub session_ref: Option<String>,
    /// 无全量历史的有状态单轮（方言）；标准 API 传 false
    pub is_stateful_turn: bool,
}

struct Resolved {
    prev_id: Option<String>,
    delta: String,
    chain_id: String,
    chain_m1: String,
    /// 进前缀索引的链值（不含挂载点、不含自己的 chain_id）
    prefix_index: Vec<String>,
}

/// runtime_key 已存在时不写（重复投递）。链值已经在库里说明同一段历史又来了一次
/// （断线后重发、重新生成）：照常落一行，`prev_id`、`delta`、请求头都是真的，
/// 只把链值改成 `<链值>_retry:<runtime_key>`，不写前缀索引（118 号）。
pub(crate) fn insert_call_start(
    conn: &mut Connection,
    blobs_dir: &Path,
    histories: &mut Histories,
    row: CallStartRow,
) -> Result<()> {
    histories.refresh_if_stale(conn)?;
    let first_step = Histories::first_step(&row.content_ids);
    let mut r = resolve(conn, blobs_dir, histories, first_step.as_ref(), &row);
    // 一行和它的前缀索引一起落库：要么都在，要么都不在
    let tx = conn.unchecked_transaction()?;
    let again = insert_row(&tx, &r, &row)? == 0;
    if again {
        if key_exists(&tx, &row.runtime_key)? {
            tracing::warn!(
                runtime_key = %row.runtime_key,
                "CallStart 未写入：runtime_key 已存在（重试或重复投递）"
            );
            return Ok(());
        }
        r.chain_id = format!("{}_retry:{}", r.chain_id, row.runtime_key);
        if insert_row(&tx, &r, &row)? == 0 {
            anyhow::bail!("重发行没写成：{}", row.runtime_key);
        }
    }
    let row_id: i64 = tx.query_row(
        "SELECT id FROM calls WHERE runtime_key = ?1",
        [&row.runtime_key],
        |r| r.get(0),
    )?;
    // 前缀索引只对新插入的行写：撞键被忽略时不能把新链的前缀指到旧行。
    // 再来一次的那一行不写：它的前缀第一行已经索引过了
    if !again {
        let mut stmt = tx.prepare_cached("INSERT OR IGNORE INTO chain_prefixes VALUES (?1, ?2)")?;
        for value in &r.prefix_index {
            stmt.execute(rusqlite::params![value, row_id])?;
        }
        drop(stmt);
    }
    tx.commit()?;
    // 新的链根行：它的第一步从此在库里有了
    if r.prev_id.is_none() {
        histories.insert(first_step.as_ref());
    }
    Ok(())
}

fn insert_row(conn: &Connection, r: &Resolved, row: &CallStartRow) -> Result<usize> {
    Ok(conn.execute(
        "INSERT OR IGNORE INTO calls (ts_ms, duration_ms, runtime_key, flow_id, chain_id, prev_id,
                                      delta, chain_m1, provider, model, pid, process_name,
                                      destination, source, completeness, request_head_json, session_ref)
         VALUES (?1, 0, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, 'Pending', ?14, ?15)",
        rusqlite::params![
            row.ts_start as i64, row.runtime_key, row.flow as i64, r.chain_id, r.prev_id,
            r.delta, r.chain_m1, row.provider, row.model, row.pid, row.process_name,
            row.destination, row.source, row.head_json, row.session_ref,
        ],
    )?)
}

fn key_exists(conn: &Connection, runtime_key: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM calls WHERE runtime_key = ?1",
            [runtime_key],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// 同 `response_ref` 的最新一行（`LlmCall` 回退路径也用）。
pub(crate) fn parent_chain_by_response_ref(
    conn: &Connection,
    response_ref: &str,
) -> Option<String> {
    conn.query_row(
        "SELECT chain_id FROM calls WHERE response_ref = ?1 ORDER BY id DESC LIMIT 1",
        [response_ref],
        |r| r.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

fn resolve(
    conn: &Connection,
    blobs_dir: &Path,
    histories: &Histories,
    first_step: Option<&String>,
    row: &CallStartRow,
) -> Resolved {
    // 显式 store:false：历史在请求里。没写或写 true：历史在服务端
    let store_false = store_is_false(&row.head_json);
    match row.parent_response_ref.as_deref().filter(|s| !s.is_empty()) {
        Some(parent_ref) => match parent_by_ref(conn, parent_ref).map(|parent| {
            let out = response_output_ids(blobs_dir, &parent);
            (parent, out)
        }) {
            Some((parent, out)) => {
                // store:false 的请求里又把历史带了一遍：按全量处理，免得整段历史重复存。
                // 没写 store 或写 true 的不看这一条：历史在服务端，查前缀会命中别的对话的开头
                if store_false && carries_history(row, &parent, &out) {
                    by_prefix(conn, histories, first_step, row)
                } else {
                    // 连接内的后续轮次：请求里只带新输入，增量
                    by_response_ref(conn, blobs_dir, row, &parent, out)
                }
            }
            // 引用找不到、或指向没有内容的行（codex 指向预热帧）。
            // 显式 store:false 是带着全量历史的帧
            None if store_false => by_prefix(conn, histories, first_step, row),
            // 有状态单轮方言（如网页版 ChatGPT）：父响应 id 失配时（上一轮提前结案或漏抓）
            // 回退按同 session_ref 最近一行挂载，不让同一会话断链成 orphan
            None if row.is_stateful_turn => by_session(conn, row),
            // 官方 API 没写或写 true：真 store:true，历史在服务端、不在请求里。按局部链首处理，
            // 不查前缀——这类请求每轮带着同样的 instructions 和 tools，查前缀会命中别的对话的开头
            None => plain(
                row,
                None,
                Sha256::digest(format!("orphan:{}", row.runtime_key)).into(),
                "orphan",
            ),
        },
        None if row.is_stateful_turn => by_session(conn, row),
        None => by_prefix(conn, histories, first_step, row),
    }
}

/// 引用指向的父行：要它有内容。找不到，或那一行是回退出来的空壳（没有 delta 也没有 prev_id）时返回 None
struct Parent {
    chain: String,
    provider: String,
    response_blob: Option<String>,
    /// 父行自己的新输入（它那一轮的 delta）
    delta: Option<String>,
}

/// 请求里是不是把历史又带了一遍（114 号决策表第 5 行）。只带新输入的增量轮不会带着
/// 父行的回答，也不会带着父行自己的输入。只看父行这一行，不回溯整条链。
/// 两条证据占其一就算：带着父行回答里的条目；父行自己的输入全在、后面还带着别的条目
/// （原样再发一遍同一轮不算，那是重试）。
/// 头部的 instructions、tools 和 reasoning 条目不算：前两个每轮都带，后一个按协议要跟着工具结果带回来
fn carries_history(row: &CallStartRow, parent: &Parent, parent_out: &[String]) -> bool {
    let req: HashSet<&str> = row
        .content_ids
        .iter()
        .map(String::as_str)
        .filter(|id| is_body(id))
        .collect();
    let out: HashSet<&str> = parent_out
        .iter()
        .map(String::as_str)
        .filter(|id| is_body(id))
        .collect();
    if !out.is_disjoint(&req) {
        return true;
    }
    let own: HashSet<&str> = parent
        .delta
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|id| is_body(id))
        .collect();
    !own.is_empty() && own.is_subset(&req) && req.len() > own.len()
}

/// 算不算"历史里的一轮"：头部（instructions、tools）和 reasoning 条目不算
fn is_body(id: &str) -> bool {
    !(id.starts_with("sy_") || id.starts_with("tl_") || id.starts_with("th_"))
}

/// 父行回答的条目（归一化后的 id）。只有 Responses 协议按引用续算，别的不用
fn response_output_ids(blobs_dir: &Path, parent: &Parent) -> Vec<String> {
    match (&parent.provider, &parent.response_blob) {
        (p, Some(blob)) if p == "OpenAiResponses" => std::fs::read_to_string(blobs_dir.join(blob))
            .ok()
            .map(|json| map_responses_output_ids(&json, &BlobsDir(None)))
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn parent_by_ref(conn: &Connection, response_ref: &str) -> Option<Parent> {
    conn.query_row(
        "SELECT chain_id, provider, response_blob_ref, delta, prev_id FROM calls
         WHERE response_ref = ?1 ORDER BY id DESC LIMIT 1",
        [response_ref],
        |r| {
            let delta: Option<String> = r.get(3)?;
            let prev: Option<String> = r.get(4)?;
            let has_content = delta.as_deref().is_some_and(|d| !d.is_empty()) || prev.is_some();
            Ok((
                Parent {
                    chain: r.get(0)?,
                    provider: r.get(1)?,
                    response_blob: r.get(2)?,
                    delta,
                },
                has_content,
            ))
        },
    )
    .optional()
    .ok()
    .flatten()
    .filter(|(_, has_content)| *has_content)
    .map(|(parent, _)| parent)
}

/// 请求头里的 `store` 是不是显式的 false
fn store_is_false(head_json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(head_json)
        .ok()
        .and_then(|h| h.get("params")?.get("store")?.as_bool())
        == Some(false)
}

fn plain(row: &CallStartRow, prev_id: Option<String>, seed: [u8; 32], tag: &str) -> Resolved {
    let (chain_id, chain_m1, prefix_index) =
        seeded_chain(seed, &row.content_ids, tag, &row.runtime_key);
    Resolved {
        prev_id,
        delta: row.content_ids.join(","),
        chain_id,
        chain_m1,
        prefix_index,
    }
}

/// ① 增量：引用指向有内容的父行，链值从父行续算。
/// 条目 = 父行回答的 `output[]`（归一化后的 id）+ 本轮新输入；`delta` 只有新输入。
fn by_response_ref(
    conn: &Connection,
    blobs_dir: &Path,
    row: &CallStartRow,
    parent: &Parent,
    parent_out: Vec<String>,
) -> Resolved {
    // 本轮新输入 = content_ids 去掉头部已在父链里的 sy_/tl_
    // 回溯父链只为认出这些头部。请求第一个条目就不是 sy_/tl_ 时（codex 的帧都是），
    // 一项也去不掉，不必回溯（119 号）
    let has_head = row
        .content_ids
        .first()
        .is_some_and(|id| id.starts_with("sy_") || id.starts_with("tl_"));
    let parent_ids = if has_head {
        chain::materialize(conn, blobs_dir, &parent.chain).unwrap_or_default()
    } else {
        Vec::new()
    };
    let seen: HashSet<&str> = parent_ids.iter().map(String::as_str).collect();
    let first_new = row
        .content_ids
        .iter()
        .position(|id| {
            !(id.starts_with("sy_") || id.starts_with("tl_")) || !seen.contains(id.as_str())
        })
        .unwrap_or(row.content_ids.len());
    let new_req = &row.content_ids[first_new..];
    // 父轮回答只参与链哈希，不进 delta（回溯时从父行的 response blob 取）
    let all: Vec<String> = parent_out
        .into_iter()
        .chain(new_req.iter().cloned())
        .collect();
    // 父行的链值就是它那段历史的摘要，子行接着算等于从头算（重试后缀不改变摘要）
    let seed = decode_chain_digest(&parent.chain)
        .unwrap_or_else(|| Sha256::digest(format!("legacy_parent:{}", parent.chain)).into());
    let (chain_id, chain_m1, prefix_index) =
        seeded_chain(seed, &all, "empty_ref", &row.runtime_key);
    Resolved {
        prev_id: Some(parent.chain.clone()),
        delta: new_req.join(","),
        chain_id,
        chain_m1,
        prefix_index,
    }
}

/// ② 全量历史：前缀挂载。
fn by_prefix(
    conn: &Connection,
    histories: &Histories,
    first_step: Option<&String>,
    row: &CallStartRow,
) -> Resolved {
    // 118 号：这段历史原样再来一次（断线后重发）。完整链值已经在库里，但它不在候选里，
    // 候选都是去掉几项之后的前缀。挂在那一行上，自己一项也不多
    if row.chain_id.starts_with(TYPE_ARRAY) && !row.content_ids.is_empty() {
        if let Some(target) = chain::same_history_target(conn, &row.chain_id) {
            return Resolved {
                delta: String::new(),
                prev_id: Some(target),
                chain_id: row.chain_id.clone(),
                chain_m1: row.chain_m1.clone(),
                prefix_index: Vec::new(),
            };
        }
    }
    // 119 号：第一步不在库里，这段历史就没有任何前缀在库里，不用逐个候选查
    let mount_hit = if histories.may_have_history(first_step) {
        chain::find_mount(conn, &row.mount_candidates)
    } else {
        None
    };
    // 118 号：精确命中某一行的链值、而这段历史又有"再来一次"的行时，挂到最新的那一行上
    let prev_id = mount_hit
        .as_deref()
        .and_then(|v| chain::retry_target(conn, v))
        .or_else(|| mount_hit.clone());
    Resolved {
        delta: chain::truncate_delta(&row.content_ids, &row.mount_candidates, &mount_hit),
        prev_id,
        chain_id: row.chain_id.clone(),
        chain_m1: row.chain_m1.clone(),
        // 前缀索引只写挂载点之后的候选（119 号）。挂载点之前的属于祖先行，早已索引过；
        // 以前连它们一起写，其中等于某行 chain_id 的值没人索引过，被指到了本行，
        // 读侧会认错上一节点。候选是从近到远排的，遇到挂载点就停。
        // 都查不到时 mount_hit 为空，全部候选都写（新链根）。
        prefix_index: row
            .mount_candidates
            .iter()
            .take_while(|c| Some(c.as_str()) != mount_hit.as_deref())
            .cloned()
            .collect(),
    }
}

/// ③ 有状态单轮：同会话最近一行。
fn by_session(conn: &Connection, row: &CallStartRow) -> Resolved {
    let prev_id = row.session_ref.as_deref().filter(|s| !s.is_empty()).and_then(|s| {
        conn.query_row(
            "SELECT chain_id FROM calls WHERE session_ref = ?1 ORDER BY ts_ms DESC, id DESC LIMIT 1",
            [s],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten()
    });
    plain(
        row,
        prev_id,
        Sha256::digest(format!("turn:{}", row.runtime_key)).into(),
        "empty_turn",
    )
}

/// 续算 → (chain_id, chain_m1, 各步去掉最后一步)。
/// 没有参与哈希的条目时用兜底值：不能回落到种子，否则与父行撞键。
fn seeded_chain(
    seed: [u8; 32],
    ids: &[String],
    tag: &str,
    key: &str,
) -> (String, String, Vec<String>) {
    let (chain_id, steps) = chain_values_with_seed(Some(seed), ids);
    if steps.is_empty() {
        return (
            format!("{TYPE_ARRAY}{:x}", Sha256::digest(format!("{tag}:{key}"))),
            String::new(),
            Vec::new(),
        );
    }
    let chain_m1 = if steps.len() >= 2 {
        steps[steps.len() - 2].clone()
    } else {
        String::new()
    };
    (chain_id, chain_m1, steps[..steps.len() - 1].to_vec())
}
