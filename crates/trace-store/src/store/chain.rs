//! 60 号：链核心逻辑——挂载点查、delta 计算、materialize 重建。
//!
//! 链住在 calls 表（chain_id / prev_id / delta 三列）。
//! 内容在 blobs/<contentId>（内容寻址文件，存在即跳过）。

use anyhow::Result;
use rusqlite::Connection;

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
    for c in candidates {
        // K=0 精确：候选值 == 某调用的 chain_id
        if let Ok(hit) = conn.query_row(
            "SELECT chain_id FROM calls WHERE chain_id = ?1 LIMIT 1",
            [c], |r| r.get(0),
        ) { return Some(hit); }
        // K=1 去尾：候选值 == 某调用的 chain_m1 → 返回 chain_m1 本身
        //（prev_id 直接指向 m1 值——重建时据此判断去尾）
        if let Ok(_) = conn.query_row(
            "SELECT 1 FROM calls WHERE chain_m1 = ?1 LIMIT 1",
            [c], |r| r.get::<_, i64>(0),
        ) { return Some(c.clone()); }
    }
    None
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

/// materialize：沿 prev_id 走链收集 contentId。
/// prev_id 可能指向 chain_id（精确挂载）或 chain_m1（K=1 挂载）。
/// K=1 时：该节点的 delta 去掉最后一项再拼接。
pub fn materialize(
    conn: &Connection,
    blobs_dir: &std::path::Path,
    chain_id: &str,
) -> Result<Vec<String>> {
    let mut delta_groups: Vec<Vec<String>> = Vec::new();
    let mut current = Some(chain_id.to_string());

    while let Some(hash) = current {
        // 先试 chain_id（精确挂载），再试 chain_m1（K=1 挂载）
        let row: Option<(Option<String>, Option<String>, String)> = conn
            .query_row(
                "SELECT prev_id, delta, chain_id FROM calls WHERE chain_id = ?1",
                [&hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();

        let (prev, delta, node_chain_id) = if let Some(r) = row {
            r // hash == chain_id（精确）
        } else {
            // 试 chain_m1（K=1：prev_id 指向的是前一调用的 m1 值）
            conn.query_row(
                "SELECT prev_id, delta, chain_id FROM calls WHERE chain_m1 = ?1 LIMIT 1",
                [&hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|_| anyhow::anyhow!("链行走断链：{} 既不是 chain_id 也不是 chain_m1", hash))?
        };

        if let Some(d) = delta {
            if !d.is_empty() {
                let mut items: Vec<String> = d.split(',').map(|s| s.to_string()).collect();
                // K=1 判断：查找用的 hash ≠ 该行的 chain_id → 去尾 1 项
                if hash != node_chain_id && !items.is_empty() {
                    items.pop();
                }
                delta_groups.push(items);
            }
        }
        current = prev;
    }

    delta_groups.reverse(); // 组序反转（根在前），组内保序
    Ok(delta_groups.into_iter().flatten().collect())
}

/// 按 contentId 批量读 blobs
pub fn read_blobs(
    blobs_dir: &std::path::Path,
    ids: &[String],
) -> Vec<(String, Option<Vec<u8>>)> {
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
    use rusqlite::OpenFlags;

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
