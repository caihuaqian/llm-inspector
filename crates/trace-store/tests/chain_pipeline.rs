//! 测试组二：lis-call/1 → 数据库写入（链挂载、blob 落盘、重建、K=1）
//!
//! 输入是 MappedRequest（组一的产出），测试 store 层的行为。

use llm_inspector_trace_store::schema::init_db;
use llm_inspector_trace_store::store::chain;
use rusqlite::Connection;

fn test_db() -> (tempfile::TempDir, Connection, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let conn = init_db(&dir.path().join("t.sqlite")).unwrap();
    let blobs = dir.path().join("blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    (dir, conn, blobs)
}

fn insert_call(conn: &Connection, chain_id: &str, prev_id: Option<&str>, delta: &str, m1: &str, rt: &str) {
    conn.execute(
        "INSERT INTO calls (ts_ms, runtime_key, chain_id, prev_id, delta, chain_m1, provider, completeness)
         VALUES (1000, ?1, ?2, ?3, ?4, ?5, 'test', 'Complete')",
        rusqlite::params![rt, chain_id, prev_id, delta, m1],
    ).unwrap();
}

// ――― 挂载 ―――

#[test]
fn mount_exact() {
    let (_d, conn, _) = test_db();
    insert_call(&conn, "ar_aaa", None, "sy_1,tl_2", "ar_xxx", "rt:1");
    let mount = chain::find_mount(&conn, &["ar_aaa".into()]);
    assert_eq!(mount.as_deref(), Some("ar_aaa"));
}

#[test]
fn mount_k1() {
    let (_d, conn, _) = test_db();
    // 前一调用：chain_id = 全量哈希，chain_m1 = 去尾哈希
    insert_call(&conn, "ar_full", None, "sy_1,tl_2,ur_3", "ar_prefix", "rt:1");
    // 当前请求的候选里有 "ar_prefix"（= 前一调用的 m1）
    let mount = chain::find_mount(&conn, &["ar_prefix".into(), "ar_older".into()]);
    // K=1 命中：返回 m1 值本身（不是 chain_id）——prev_id 指向 m1
    assert_eq!(mount.as_deref(), Some("ar_prefix"), "K=1 返回 m1 值");
}

#[test]
fn mount_miss() {
    let (_d, conn, _) = test_db();
    let mount = chain::find_mount(&conn, &["ar_nobody".into()]);
    assert!(mount.is_none());
}

// ――― 重建 ―――

#[test]
fn materialize_exact_chain() {
    let (_d, conn, _) = test_db();
    insert_call(&conn, "ar_r1", None, "sy_1,tl_2", "ar_m1_a", "rt:1");
    insert_call(&conn, "ar_r2", Some("ar_r1"), "ur_3", "ar_m1_b", "rt:2");

    let ids = chain::materialize(&conn, std::path::Path::new("/tmp"), "ar_r2").unwrap();
    assert_eq!(ids, vec!["sy_1", "tl_2", "ur_3"]);
}

#[test]
fn materialize_k1_chain() {
    let (_d, conn, _) = test_db();
    // #1: 全量 delta = [sy, tl, ur_old]，m1 = 去掉 ur_old 的哈希
    insert_call(&conn, "ar_n1", None, "sy_1,tl_2,ur_old", "ar_m1_n1", "rt:1");
    // #2: K=1 挂载——prev_id 指向 #1 的 m1（不是 chain_id）
    insert_call(&conn, "ar_n2", Some("ar_m1_n1"), "ur_new,tc_3", "ar_m1_n2", "rt:2");

    // 重建 #2：走链 → #2 → #1（通过 m1）→ 根
    // #1 的 delta [sy,tl,ur_old] 去尾 1 项 → [sy,tl]
    // #2 的 delta [ur_new,tc_3]
    let ids = chain::materialize(&conn, std::path::Path::new("/tmp"), "ar_n2").unwrap();
    assert_eq!(ids, vec!["sy_1", "tl_2", "ur_new", "tc_3"],
        "K=1 链重建：去尾后拼接，got {:?}", ids);
}

// ――― blob ―――

#[test]
fn blob_write_and_dedup() {
    let (_d, _conn, blobs) = test_db();
    chain::write_blobs(&blobs, &["ur_test".into()], |_| Some(b"hello".to_vec())).unwrap();
    assert!(blobs.join("ur_test").exists());

    // 同 ID 再写——不覆盖
    chain::write_blobs(&blobs, &["ur_test".into()], |_| Some(b"world".to_vec())).unwrap();
    let content = std::fs::read(blobs.join("ur_test")).unwrap();
    assert_eq!(content, b"hello", "内容寻址：存在不覆盖");
}

// ――― 会话归属 ―――

#[test]
fn root_chain_walk() {
    let (_d, conn, _) = test_db();
    insert_call(&conn, "ar_r1", None, "sy_1", "ar_x1", "rt:1");
    insert_call(&conn, "ar_r2", Some("ar_r1"), "ur_2", "ar_x2", "rt:2");
    assert_eq!(chain::find_root(&conn, "ar_r2"), "ar_r1");
    assert_eq!(chain::find_root(&conn, "ar_r1"), "ar_r1");
}

// ――― delta 截断 ―――

#[test]
fn truncate_root() {
    // 新链根：全量
    let ids = vec!["sy_1".into(), "tl_2".into(), "ur_3".into()];
    let result = chain::truncate_delta(&ids, &[], &None);
    assert_eq!(result, "sy_1,tl_2,ur_3");
}

#[test]
fn truncate_k1_mount() {
    // 模拟：全量 6 项，挂载在去掉最后 1 项的前缀上
    let content_ids = vec![
        "sy_1".into(), "tl_2".into(), "ur_3".into(),
        "th_t".into(), "tc_4".into(), "tr_5".into(),
    ];
    // mount_candidates 从最近到最远：去掉 1 个非 th_ 项的哈希、去掉 2 个…
    // 非th_项 = [sy,tl,ur,tc,tr] = 5 个
    // candidate[0] = 去掉最后 1 个（tr_5）→ 前缀覆盖 4 个非th_项
    let candidates = vec!["ar_c0".into(), "ar_c1".into(), "ar_c2".into()];
    
    // 命中 candidate[0]（最近）→ 去掉 1 个非 th_ 项 → 跳过前 4 个非 th_ 项
    let result = chain::truncate_delta(&content_ids, &candidates, &Some("ar_c0".into()));
    // 前 4 个非 th_ 项是 sy,tl,ur,tc → 从第 5 个非 th_ 项（tr_5）开始
    assert_eq!(result, "tr_5", "K=1 截断：只留最后 1 项");
}

#[test]
fn truncate_exact_mount() {
    // 精确挂载（candidate 对应去掉 0 个额外项）
    let content_ids = vec![
        "sy_1".into(), "tl_2".into(), "ur_3".into(), "ur_new".into(),
    ];
    // 非th_项 = 4 个
    // candidate[0] = 去掉 1 个（ur_new）→ 前缀覆盖 3 个非th_项（sy,tl,ur）
    let candidates = vec!["ar_c0".into(), "ar_c1".into()];
    
    let result = chain::truncate_delta(&content_ids, &candidates, &Some("ar_c0".into()));
    // 跳过前 3 个非 th_ 项（sy,tl,ur）→ 从 ur_new 开始
    assert_eq!(result, "ur_new", "精确挂载截断：只留新增 1 项");
}

#[test]
fn truncate_with_th() {
    // th_ 项穿插——截断点从非 th_ 项计数
    let content_ids = vec![
        "sy_1".into(), "tl_2".into(), "ur_3".into(),
        "th_a".into(), "tc_4".into(), "th_b".into(), "rs_5".into(),
    ];
    // 非th_项 = [sy,tl,ur,tc,rs] = 5 个
    // candidate[0] = 去掉 1 个（rs）→ 前缀覆盖 4 个非th_项（sy,tl,ur,tc）
    let candidates = vec!["ar_c0".into(), "ar_c1".into()];
    
    let result = chain::truncate_delta(&content_ids, &candidates, &Some("ar_c0".into()));
    // 跳过 4 个非 th_ 项（sy,tl,ur,tc）→ 从 th_b 开始（含穿插的 th_）
    assert_eq!(result, "th_b,rs_5", "截断保留挂载点之后的所有项（含 th_）");
}
