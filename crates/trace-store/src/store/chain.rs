//! 60 号：链核心逻辑——挂载点查、delta 计算、materialize 重建。
//!
//! 链住在 calls 表（chain_id / prev_id / delta 三列）。
//! 内容在 blobs/<contentId>（内容寻址文件，存在即跳过）。

use std::collections::HashSet;
use std::path::Path;

use anyhow::Result;
use llm_inspector_llm_protocol::canonical::BlobsDir;
use llm_inspector_llm_protocol::{
    chain_values, decode_chain_digest, hash_participates, map_responses_output_ids,
};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};

/// 挂载结果
#[derive(Debug, Clone)]
pub struct Mount {
    /// 挂载的上一行 chain_id（None = 新链根）
    pub prev_id: Option<String>,
    /// 本行 chain_id（由调用方从 canonical::chain_values 获得）
    pub chain_id: String,
    /// 本行 delta（逗号拼 contentId）
    pub delta: String,
}

/// 挂载点查：从候选链值（尾到头）逐级查 chain_id / chain_m1 / chain_m2
/// K=2 尾部容差——Claude 工具循环会替换最后 1~2 项（tool_result / thinking+tool_result）
pub fn find_mount(conn: &Connection, candidates: &[String]) -> Option<String> {
    // 三条点查语句各解析一次（119 号：库里没有历史的新根行要把候选从头查到尾）
    let mut by_chain = conn
        .prepare_cached("SELECT chain_id FROM calls WHERE chain_id = ?1 LIMIT 1")
        .ok()?;
    let mut by_m1 = conn
        .prepare_cached("SELECT 1 FROM calls WHERE chain_m1 = ?1 LIMIT 1")
        .ok()?;
    let mut by_prefix = conn
        .prepare_cached("SELECT 1 FROM chain_prefixes WHERE chain_value = ?1 LIMIT 1")
        .ok()?;
    for c in candidates {
        // K=0 精确：候选值 == 某调用的 chain_id
        if let Ok(hit) = by_chain.query_row([c], |r| r.get(0)) {
            return Some(hit);
        }
        // K=1 去尾：候选值 == 某调用的 chain_m1 → 返回 chain_m1 本身
        //（prev_id 直接指向 m1 值——重建时据此判断去尾）
        if by_m1.query_row([c], |r| r.get::<_, i64>(0)).is_ok() {
            return Some(c.clone());
        }
        // 68 号：任意 K——前缀索引点查（容忍任意深度尾部重组，
        // 如 Chat 系框架穿插 system 的位置重排）
        if by_prefix.query_row([c], |r| r.get::<_, i64>(0)).is_ok() {
            return Some(c.clone());
        }
    }
    None
}

/// 119 号：写线程对"库里有哪几段历史"的记忆，用来省掉新根行逐个候选查库。
///
/// 记的是每段历史的"第一步"——第一个参与哈希的条目那一步的链值。链值是从第 1 项起逐项
/// 滚出来的，两段历史要有相同的前缀，必须从第 1 项起就相同。所以一个请求的第一步不在这里，
/// 库里就不可能有它的任何前缀。
///
/// 这是内存里的状态，必须和库一致，否则会把老对话当成新对话。两处保证：
/// - 启动时从链根行重建；之后每写一个链根行登记一个
/// - 别的连接往库里提交过（库的 `data_version` 会变），就重建一次
pub struct Histories {
    first_steps: HashSet<String>,
    /// 上一次看库时的 data_version。同一个连接自己提交不会让它变，别的连接提交才会
    data_version: i64,
}

impl Histories {
    pub fn load(conn: &Connection) -> Result<Self> {
        let data_version = data_version(conn)?;
        Ok(Self {
            first_steps: load_first_steps(conn)?,
            data_version,
        })
    }

    /// 库被别的连接写过就重建。正常只有一个写进程，这一步只是读一个整数
    pub(crate) fn refresh_if_stale(&mut self, conn: &Connection) -> Result<()> {
        let seen = data_version(conn)?;
        if seen != self.data_version {
            self.first_steps = load_first_steps(conn)?;
            self.data_version = seen;
        }
        Ok(())
    }

    /// 一串条目的"第一步"。从条目算，不从候选算——只有一项的请求没有候选
    pub fn first_step(ids: &[String]) -> Option<String> {
        let id = ids.iter().find(|id| is_content_id(id))?;
        Some(chain_values(std::slice::from_ref(id)).0)
    }

    /// 这段历史在库里有没有可能有前缀。算不出第一步时按"有可能"处理
    pub fn may_have_history(&self, first_step: Option<&String>) -> bool {
        first_step.is_none_or(|c| self.first_steps.contains(c))
    }

    /// 新写入一个链根行时登记
    pub fn insert(&mut self, first_step: Option<&String>) {
        if let Some(c) = first_step {
            self.first_steps.insert(c.clone());
        }
    }
}

fn data_version(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row("PRAGMA data_version", [], |r| r.get(0))?)
}

/// 从链根行（`prev_id` 为空的行）取出每段历史的第一步
fn load_first_steps(conn: &Connection) -> Result<HashSet<String>> {
    let mut set = HashSet::new();
    let mut stmt = conn.prepare("SELECT delta FROM calls WHERE prev_id IS NULL")?;
    let deltas = stmt.query_map([], |r| r.get::<_, Option<String>>(0))?;
    for delta in deltas.flatten().flatten() {
        let ids: Vec<String> = delta.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect();
        if let Some(first) = Histories::first_step(&ids) {
            set.insert(first);
        }
    }
    Ok(set)
}

fn is_content_id(id: &str) -> bool {
    id.len() == 67 && id.is_ascii() && hash_participates(&id[..3])
}

/// 118 号：`chain` 这段历史有没有"再来一次"的行（断线后重发、重新生成），有就返回最新那一行的链值。
/// 重发行的链值写成 `<chain>_retry:<runtime_key>`，按文本排序正好落在 `[chain_, chain\`]` 里
pub fn retry_target(conn: &Connection, chain: &str) -> Option<String> {
    conn.query_row(
        "SELECT chain_id FROM calls WHERE chain_id >= ?1 AND chain_id < ?2 ORDER BY id DESC LIMIT 1",
        [format!("{chain}_"), format!("{chain}`")],
        |r| r.get(0),
    )
    .ok()
}

/// 118 号：这段历史原样再来一次——完整链值已经在库里（它不在候选里，候选都是去掉几项的前缀）。
/// 返回该挂到哪一行：有重发行时是最新的那一行
pub fn same_history_target(conn: &Connection, chain: &str) -> Option<String> {
    conn.query_row("SELECT 1 FROM calls WHERE chain_id = ?1", [chain], |_| Ok(()))
        .ok()?;
    Some(retry_target(conn, chain).unwrap_or_else(|| chain.to_string()))
}

/// previous_response_id 挂载：查 response_ref 索引
pub fn find_mount_by_ref(conn: &Connection, request_ref: &str) -> Option<String> {
    conn.query_row(
        "SELECT chain_id FROM calls WHERE response_ref = ?1 LIMIT 1",
        [request_ref],
        |r| r.get(0),
    )
    .ok()
}

/// 写 blobs/<contentId>（内容寻址，存在即跳过）
pub fn write_blobs(
    blobs_dir: &std::path::Path,
    content_ids: &[String],
    get_content: impl Fn(&str) -> Option<Vec<u8>>,
) -> Result<()> {
    std::fs::create_dir_all(blobs_dir)?;
    for id in content_ids {
        let path = blobs_dir.join(id);
        if path.exists() {
            continue; // 内容寻址：存在即跳过
        }
        if let Some(bytes) = get_content(id) {
            std::fs::write(path, bytes)?;
        }
    }
    Ok(())
}

/// 链上的一个节点，以及它是靠什么找到的
struct Node {
    id: i64,
    prev: Option<String>,
    delta: Option<String>,
    via: Via,
}

#[derive(Clone, Copy, PartialEq)]
enum Via {
    /// `prev_id` 等于这一行的 chain_id：精确挂载
    ChainId,
    /// 等于这一行的 chain_m1：这一行的最后一项不在子行的历史里
    ChainM1,
    /// 等于这一行 delta 里的某个前缀：从命中处截断
    Prefix,
}

/// 按 `hash` 找节点：先试 chain_id，再试 chain_m1，最后试前缀索引（68 号：任意 K）。
/// `exclude` 是发出这个 `hash` 的那一行（子行）。必须排除它：一行只新增一项、又挂在更早的
/// 前缀上时，它自己的 chain_m1 就等于它的挂载点，不排除会把自己认成自己的父亲，链走不完。
/// 同值有多行时取行号最小的：父行一定比子行先入库
fn find_node(conn: &Connection, hash: &str, exclude: Option<i64>) -> Result<Option<Node>> {
    let by_col = |col: &str, via: Via| -> Result<Option<Node>> {
        Ok(conn
            .query_row(
                &format!(
                    "SELECT id, prev_id, delta FROM calls
                     WHERE {col} = ?1 AND (?2 IS NULL OR id != ?2) ORDER BY id LIMIT 1"
                ),
                rusqlite::params![hash, exclude],
                |r| Ok(Node { id: r.get(0)?, prev: r.get(1)?, delta: r.get(2)?, via }),
            )
            .optional()?)
    };
    if let Some(node) = by_col("chain_id", Via::ChainId)? {
        return Ok(Some(node));
    }
    if let Some(node) = by_col("chain_m1", Via::ChainM1)? {
        return Ok(Some(node));
    }
    let id: Option<i64> = conn
        .query_row(
            "SELECT row_id FROM chain_prefixes
             WHERE chain_value = ?1 AND (?2 IS NULL OR row_id != ?2) LIMIT 1",
            rusqlite::params![hash, exclude],
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id else { return Ok(None) };
    let (prev, delta): (Option<String>, Option<String>) = conn.query_row(
        "SELECT prev_id, delta FROM calls WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(Some(Node { id, prev, delta, via: Via::Prefix }))
}

fn split_delta(delta: &str) -> Vec<String> {
    delta.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// materialize：沿 prev_id 走链收集 contentId（请求侧的条目，从根到本行）。
/// `prev_id` 可能指向 chain_id（精确挂载）、chain_m1（去尾一项）或任意前缀（截到命中处）。
/// 起点在库里找不到时报错；中途断了也报错。链上不该有环，遇到重复的行就停
pub fn materialize(conn: &Connection, blobs_dir: &Path, chain_id: &str) -> Result<Vec<String>> {
    let mut delta_groups: Vec<Vec<String>> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    let mut hash = chain_id.to_string();
    let mut node = find_node(conn, &hash, None)?
        .ok_or_else(|| anyhow::anyhow!("链行走断链：{hash} 既不是 chain_id、chain_m1 也不在前缀索引"))?;
    loop {
        if !seen.insert(node.id) {
            tracing::warn!(row = node.id, "链上有环，走到这里停下");
            break;
        }
        if let Some(d) = &node.delta {
            if !d.is_empty() {
                let items = split_delta(d);
                let items = match node.via {
                    Via::ChainId => items,
                    Via::ChainM1 => items[..items.len().saturating_sub(1)].to_vec(),
                    Via::Prefix => truncate_row(conn, blobs_dir, node.prev.as_deref(), &items, &hash),
                };
                delta_groups.push(items);
            }
        }
        let Some(prev) = node.prev.clone() else { break };
        hash = prev;
        node = find_node(conn, &hash, Some(node.id))?
            .ok_or_else(|| anyhow::anyhow!("链行走断链：{hash} 既不是 chain_id、chain_m1 也不在前缀索引"))?;
    }
    delta_groups.reverse(); // 组序反转（根在前），组内保序
    Ok(delta_groups.into_iter().flatten().collect())
}

/// 链值往前走一步：`th_` 不参与。返回（这一步的摘要，这一步的链值）
fn step_hash(prev: Option<[u8; 32]>, id: &str) -> Option<([u8; 32], String)> {
    if id.starts_with("th_") {
        return None;
    }
    let mut hasher = Sha256::new();
    if let Some(p) = prev {
        hasher.update(p);
    }
    hasher.update(id.as_bytes());
    let next: [u8; 32] = hasher.finalize().into();
    Some((next, format!("ar_{}", hex(&next))))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(DIGITS[(b >> 4) as usize] as char);
        s.push(DIGITS[(b & 15) as usize] as char);
    }
    s
}

/// 沿 `items` 累积链哈希（起点 `c0`），截到 `target` 那一步（含该步，含其间穿插的 `th_`）。
/// `target` 不在这段里时返回 `None`
fn truncate_seeded(c0: Option<[u8; 32]>, items: &[String], target: &str) -> Option<Vec<String>> {
    let mut c = c0;
    for (i, id) in items.iter().enumerate() {
        let Some((next, value)) = step_hash(c, id) else {
            continue;
        };
        if value == target {
            return Some(items[..=i].to_vec());
        }
        c = Some(next);
    }
    None
}

/// 68 号：把链根行的 delta 截到指定前缀链值处。匹配不到返回全量（保守）。
pub fn truncate_to_step_pub(items: &[String], target: &str) -> Vec<String> {
    truncate_seeded(None, items, target).unwrap_or_else(|| items.to_vec())
}

/// 118 号：把某一行的 delta 截到指定前缀链值处，起点是这一行自己的挂载点。
///
/// 全量行的链值从挂载点的摘要接着算。按引用续算的行在挂载点和 delta 之间还有父行的回答，
/// 回答的条目也参与哈希——按全量行算对不上时，把父行的回答先喂进去再走。
/// 命中在父行回答里，说明分叉点在本行之前，本行一项都不贡献。都对不上返回整段（保守）。
pub fn truncate_row(
    conn: &Connection,
    blobs_dir: &Path,
    prev: Option<&str>,
    delta: &[String],
    target: &str,
) -> Vec<String> {
    let seed = prev.and_then(decode_chain_digest);
    if let Some(items) = truncate_seeded(seed, delta, target) {
        return items;
    }
    let parent_out = match prev {
        Some(p) => parent_output_ids(conn, blobs_dir, p),
        None => Vec::new(),
    };
    if let Some(_items) = truncate_seeded(seed, &parent_out, target) {
        return Vec::new();
    }
    let head = parent_out.len();
    let mut all = parent_out;
    all.extend_from_slice(delta);
    truncate_seeded(seed, &all, target)
        .map(|items| items[head.min(items.len())..].to_vec())
        .unwrap_or_else(|| delta.to_vec())
}

/// 读侧用：`row_id` 这一行的 delta 截到 `target` 处之后有几项（前端"上一节点贡献几项"）。
/// 父行的挂载点就是它自己的 `prev_id`
pub fn truncated_len(conn: &Connection, blobs_dir: &Path, row_id: i64, target: &str) -> usize {
    let (prev, delta): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT prev_id, delta FROM calls WHERE id = ?1",
            [row_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or((None, None));
    truncate_row(
        conn,
        blobs_dir,
        prev.as_deref(),
        &split_delta(delta.as_deref().unwrap_or("")),
        target,
    )
    .len()
}

/// 父行回答的条目（归一化后的 id）。只有 Responses 协议的增量轮用得上
fn parent_output_ids(conn: &Connection, blobs_dir: &Path, parent_chain: &str) -> Vec<String> {
    let blob: Option<String> = conn
        .query_row(
            "SELECT response_blob_ref FROM calls WHERE chain_id = ?1 AND provider = 'OpenAiResponses'",
            [parent_chain],
            |r| r.get(0),
        )
        .ok();
    blob.and_then(|b| std::fs::read_to_string(blobs_dir.join(b)).ok())
        .map(|json| map_responses_output_ids(&json, &BlobsDir(None)))
        .unwrap_or_default()
}

/// 按 contentId 批量读 blobs
pub fn read_blobs(blobs_dir: &std::path::Path, ids: &[String]) -> Vec<(String, Option<Vec<u8>>)> {
    ids.iter()
        .map(|id| {
            let path = blobs_dir.join(id);
            let data = std::fs::read(path).ok();
            (id.clone(), data)
        })
        .collect()
}

/// 会话归属：沿 prev_id 走到底，返回链根 chain_id
pub fn find_root(conn: &Connection, chain_id: &str) -> String {
    let mut current = chain_id.to_string();
    loop {
        let prev: Option<String> = conn
            .query_row(
                "SELECT prev_id FROM calls WHERE chain_id = ?1",
                [&current],
                |r| r.get(0),
            )
            .unwrap_or(None);
        match prev {
            Some(p) if !p.is_empty() => current = p,
            _ => return current,
        }
    }
}

// ――― 测试 ―――

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::init_db;

    fn test_db() -> (tempfile::TempDir, Connection, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.sqlite");
        let conn = init_db(&db).unwrap();
        let blobs = dir.path().join("blobs");
        std::fs::create_dir_all(&blobs).unwrap();
        (dir, conn, blobs)
    }

    fn insert_call(
        conn: &Connection,
        chain_id: &str,
        prev_id: Option<&str>,
        delta: &str,
        runtime_key: &str,
    ) {
        conn.execute(
            "INSERT INTO calls (ts_ms, runtime_key, chain_id, prev_id, delta, provider, completeness)
             VALUES (1000, ?1, ?2, ?3, ?4, 'test', 'Complete')",
            rusqlite::params![runtime_key, chain_id, prev_id, delta],
        )
        .unwrap();
    }

    #[test]
    fn mount_finds_prefix() {
        let (_d, conn, _) = test_db();
        insert_call(&conn, "ar_aaa", None, "sy_1,tl_2", "rt:1");
        insert_call(&conn, "ar_bbb", Some("ar_aaa"), "ur_3", "rt:2");

        // 候选里有 ar_bbb → 命中
        let mount = find_mount(&conn, &["ar_bbb".into(), "ar_aaa".into()]);
        assert_eq!(mount.as_deref(), Some("ar_bbb"));

        // 只有 ar_aaa → 命中
        let mount = find_mount(&conn, &["ar_aaa".into()]);
        assert_eq!(mount.as_deref(), Some("ar_aaa"));

        // 都不在 → None
        let mount = find_mount(&conn, &["ar_zzz".into()]);
        assert!(mount.is_none());
    }

    #[test]
    fn mount_by_response_ref() {
        let (_d, conn, _) = test_db();
        conn.execute(
            "INSERT INTO calls (ts_ms, runtime_key, chain_id, prev_id, delta, provider, completeness, response_ref)
             VALUES (1000, 'rt:1', 'ar_aaa', NULL, 'ur_1', 'test', 'Complete', 'resp_abc')",
            [],
        )
        .unwrap();

        let mount = find_mount_by_ref(&conn, "resp_abc");
        assert_eq!(mount.as_deref(), Some("ar_aaa"));

        let miss = find_mount_by_ref(&conn, "resp_xyz");
        assert!(miss.is_none());
    }

    #[test]
    fn materialize_walks_chain() {
        let (_d, conn, _) = test_db();
        insert_call(&conn, "ar_r1", None, "sy_1,tl_2", "rt:1");
        insert_call(&conn, "ar_r2", Some("ar_r1"), "ur_3,tc_4", "rt:2");
        insert_call(&conn, "ar_r3", Some("ar_r2"), "tr_5,rs_6", "rt:3");

        let ids = materialize(&conn, std::path::Path::new("/tmp"), "ar_r3").unwrap();
        assert_eq!(
            ids,
            vec!["sy_1", "tl_2", "ur_3", "tc_4", "tr_5", "rs_6"],
            "从根到本行的完整 contentId 序列"
        );
    }

    /// 119 号：第一步集合从链根行重建；`th_` 开头时取第一个参与哈希的条目；
    /// 非根行不计；只有一项的请求也算
    #[test]
    fn histories_follow_roots() {
        let (_d, conn, _) = test_db();
        let id = |c: char| format!("ur_{:064x}", c as u32); // 每个字符一个不同的条目
        let (u0, u1, z, q) = (id('a'), id('b'), id('z'), id('q'));
        let th = format!("th_{}", "a".repeat(64));
        insert_call(&conn, "ar_r1", None, &format!("{th},{u0},{u1}"), "rt:1");
        insert_call(&conn, "ar_r2", Some("ar_r1"), &u1, "rt:2"); // 不是根，不计

        let known = |h: &super::Histories, one: &String| {
            h.may_have_history(super::Histories::first_step(std::slice::from_ref(one)).as_ref())
        };
        let h = super::Histories::load(&conn).unwrap();
        assert!(known(&h, &u0), "第一个根：取第一个参与哈希的条目");
        assert!(!known(&h, &z), "库里没有以 z 开头的历史");
        assert!(h.may_have_history(None), "算不出第一步时按有可能处理");

        insert_call(&conn, "ar_r3", None, &z, "rt:3");
        let mut h = super::Histories::load(&conn).unwrap();
        assert!(known(&h, &z), "重建后认得新根");
        h.insert(super::Histories::first_step(std::slice::from_ref(&q)).as_ref());
        assert!(known(&h, &q));
    }

    /// 别的连接提交过，库的 data_version 会变，第一步集合要重建；自己提交不会让它变
    #[test]
    fn histories_reload_when_another_connection_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sqlite");
        let conn = init_db(&path).unwrap();
        let id = |c: char| format!("ur_{:064x}", c as u32);
        let mut h = super::Histories::load(&conn).unwrap();
        insert_call(&conn, "ar_mine", None, &id('a'), "rt:1");
        h.refresh_if_stale(&conn).unwrap();
        assert!(!h.may_have_history(super::Histories::first_step(&[id('a')]).as_ref()), "自己提交不算别人写过");

        let other = Connection::open(&path).unwrap();
        other.execute(
            "INSERT INTO calls (ts_ms, runtime_key, chain_id, delta, provider) VALUES (1, 'rt:o', 'ar_other', ?1, 'test')",
            [&id('b')],
        )
        .unwrap();
        drop(other);
        h.refresh_if_stale(&conn).unwrap();
        assert!(h.may_have_history(super::Histories::first_step(&[id('b')]).as_ref()), "别人写的根行重建后认得");
    }

    #[test]
    fn root_finds_deepest() {
        let (_d, conn, _) = test_db();
        insert_call(&conn, "ar_r1", None, "sy_1", "rt:1");
        insert_call(&conn, "ar_r2", Some("ar_r1"), "ur_2", "rt:2");

        assert_eq!(find_root(&conn, "ar_r2"), "ar_r1");
        assert_eq!(find_root(&conn, "ar_r1"), "ar_r1");
    }

    #[test]
    fn blob_write_dedup() {
        let (_d, _conn, blobs) = test_db();
        write_blobs(&blobs, &["ur_test".into()], |_| Some(b"hello".to_vec())).unwrap();
        assert!(blobs.join("ur_test").exists());

        // 再写一次 → 存在即跳过
        write_blobs(&blobs, &["ur_test".into()], |_| Some(b"world".to_vec())).unwrap();
        let content = std::fs::read(blobs.join("ur_test")).unwrap();
        assert_eq!(content, b"hello", "内容寻址：已存在不覆盖");
    }
}

/// 截断 delta：找到挂载点后，只保留新增项。
///
/// mount_candidates 从最近到最远排列，每个候选对应去掉一个非 th_ 项的前缀。
/// 如果候选 candidate[i] 命中，说明前 (total_non_th - 1 - i) 个非 th_ 项已被链覆盖。
/// delta = content_ids 中从该位置之后的所有项（含 th_）。
pub fn truncate_delta(
    content_ids: &[String],
    mount_candidates: &[String],
    mount_hit: &Option<String>,
) -> String {
    let Some(hit) = mount_hit else {
        // 新链根：全量
        return content_ids.join(",");
    };

    // 找到命中的候选在列表中的索引
    let hit_index = mount_candidates.iter().position(|c| c == hit);

    let Some(idx) = hit_index else {
        // 候选不在列表中（previous_response_id 挂载等）——保守全量
        return content_ids.join(",");
    };

    // 候选 idx 对应去掉了 (idx + 1) 个非 th_ 项
    // 前缀覆盖了 (total_non_th - idx - 1) 个非 th_ 项
    // delta 从第 (total_non_th - idx - 1) 个非 th_ 项之后开始
    let items_to_skip = count_non_th_prefix(content_ids) - idx - 1;

    // 找到第 items_to_skip 个非 th_ 项，截断点在该项之后（含紧跟的 th_）
    let mut non_th_count = 0usize;
    for (i, id) in content_ids.iter().enumerate() {
        if !id.starts_with("th_") {
            non_th_count += 1;
            if non_th_count == items_to_skip {
                return content_ids[i + 1..].join(",");
            }
        }
    }

    content_ids.join(",")
}

fn count_non_th_prefix(ids: &[String]) -> usize {
    ids.iter().filter(|id| !id.starts_with("th_")).count()
}
