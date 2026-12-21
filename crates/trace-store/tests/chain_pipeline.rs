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

fn insert_call(
    conn: &Connection,
    chain_id: &str,
    prev_id: Option<&str>,
    delta: &str,
    m1: &str,
    rt: &str,
) {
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
    insert_call(
        &conn,
        "ar_full",
        None,
        "sy_1,tl_2,ur_3",
        "ar_prefix",
        "rt:1",
    );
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
    insert_call(
        &conn,
        "ar_n2",
        Some("ar_m1_n1"),
        "ur_new,tc_3",
        "ar_m1_n2",
        "rt:2",
    );

    // 重建 #2：走链 → #2 → #1（通过 m1）→ 根
    // #1 的 delta [sy,tl,ur_old] 去尾 1 项 → [sy,tl]
    // #2 的 delta [ur_new,tc_3]
    let ids = chain::materialize(&conn, std::path::Path::new("/tmp"), "ar_n2").unwrap();
    assert_eq!(
        ids,
        vec!["sy_1", "tl_2", "ur_new", "tc_3"],
        "K=1 链重建：去尾后拼接，got {:?}",
        ids
    );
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
        "sy_1".into(),
        "tl_2".into(),
        "ur_3".into(),
        "th_t".into(),
        "tc_4".into(),
        "tr_5".into(),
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
    let content_ids = vec!["sy_1".into(), "tl_2".into(), "ur_3".into(), "ur_new".into()];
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
        "sy_1".into(),
        "tl_2".into(),
        "ur_3".into(),
        "th_a".into(),
        "tc_4".into(),
        "th_b".into(),
        "rs_5".into(),
    ];
    // 非th_项 = [sy,tl,ur,tc,rs] = 5 个
    // candidate[0] = 去掉 1 个（rs）→ 前缀覆盖 4 个非th_项（sy,tl,ur,tc）
    let candidates = vec!["ar_c0".into(), "ar_c1".into()];

    let result = chain::truncate_delta(&content_ids, &candidates, &Some("ar_c0".into()));
    // 跳过 4 个非 th_ 项（sy,tl,ur,tc）→ 从 th_b 开始（含穿插的 th_）
    assert_eq!(result, "th_b,rs_5", "截断保留挂载点之后的所有项（含 th_）");
}

// ――― 65 号：prev 指针解析（chain_prev，前端增量回溯） ―――

use llm_inspector_trace_store::Query;

fn insert_call_ts(
    conn: &Connection,
    ts: i64,
    chain_id: &str,
    prev_id: Option<&str>,
    delta: &str,
    m1: &str,
    rt: &str,
) {
    conn.execute(
        "INSERT INTO calls (ts_ms, runtime_key, chain_id, prev_id, delta, chain_m1, provider, model, completeness,
                            input_tokens, output_tokens, cache_read)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'test', 'm-x', 'Complete', 100, 50, 300)",
        rusqlite::params![ts, rt, chain_id, prev_id, delta, m1],
    ).unwrap();
}

#[test]
fn chain_prev_k0_and_root() {
    let (dir, conn, _) = test_db();
    insert_call_ts(
        &conn,
        1000,
        "ar_p",
        None,
        "sy_1,tl_2,ur_3",
        "ar_m1p",
        "rt:1",
    );
    insert_call_ts(
        &conn,
        2000,
        "ar_c",
        Some("ar_p"),
        "tc_4,tr_5",
        "ar_m1c",
        "rt:2",
    );
    drop(conn);
    let q = Query::open(&dir.path().join("t.sqlite")).unwrap();
    let prev = q.chain_prev(2).unwrap().unwrap();
    assert_eq!(prev.row_id, 1, "K=0：prev_id=chain_id 精确命中");
    assert_eq!(prev.via, "chain_id", "K=0 命中方式");
    assert_eq!(prev.item_count, 3, "delta 逗号拼 → 项数");
    // 用量三件套（节点头部统计行：输入=input+cache_read，与首页卡片同口径）
    assert_eq!(
        (prev.input_tokens, prev.output_tokens, prev.cache_read),
        (100, 50, 300)
    );
    assert!(q.chain_prev(1).unwrap().is_none(), "链首 → None");
}

#[test]
fn chain_prev_k1_via_m1() {
    let (dir, conn, _) = test_db();
    // 父：chain_id=全量，chain_m1=去尾值
    insert_call_ts(
        &conn,
        1000,
        "ar_full",
        None,
        "sy_1,tl_2,ur_old",
        "ar_prefix",
        "rt:1",
    );
    // 子：K=1 挂载——prev_id 存的是 m1 值
    insert_call_ts(
        &conn,
        2000,
        "ar_n2",
        Some("ar_prefix"),
        "ur_new,tc_3",
        "ar_m1n2",
        "rt:2",
    );
    drop(conn);
    let q = Query::open(&dir.path().join("t.sqlite")).unwrap();
    let prev = q.chain_prev(2).unwrap().unwrap();
    assert_eq!(prev.row_id, 1, "K=1：prev_id=m1 值靠 chain_m1 列命中");
    assert_eq!(prev.via, "chain_m1", "via 报告命中方式");
}

#[test]
fn chain_prev_m1_collision_nearest_wins() {
    let (dir, conn, _) = test_db();
    // 两行同 chain_m1（同前缀不同尾项——重试场景）
    insert_call_ts(&conn, 1000, "ar_a", None, "sy_1,tr_x", "ar_m1", "rt:1");
    insert_call_ts(&conn, 1500, "ar_b", None, "sy_1,tr_y", "ar_m1", "rt:2");
    insert_call_ts(&conn, 3000, "ar_c", Some("ar_m1"), "tc_4", "ar_m1c", "rt:3");
    drop(conn);
    let q = Query::open(&dir.path().join("t.sqlite")).unwrap();
    let prev = q.chain_prev(3).unwrap().unwrap();
    assert_eq!(prev.row_id, 2, "m1 撞车 → 时间最近的先行者");
}

#[test]
fn chain_prev_missing_row() {
    let (dir, conn, _) = test_db();
    drop(conn);
    let q = Query::open(&dir.path().join("t.sqlite")).unwrap();
    assert!(q.chain_prev(99).unwrap().is_none(), "行不存在 → None");
}

// ――― 67 号：SSE 补全推送只取已结案行 ―――

#[test]
fn settled_filter_excludes_pending() {
    let (dir, conn, _) = test_db();
    conn.execute(
        "INSERT INTO calls (ts_ms, runtime_key, chain_id, provider, completeness)
         VALUES (1000, 'rt:p1', 'ar_p1', 'test', 'Pending'),
                (2000, 'rt:c1', 'ar_c1', 'test', 'Complete'),
                (3000, 'rt:p2', 'ar_p2', 'test', 'Pending'),
                (4000, 'rt:x1', 'ar_x1', 'test', 'Error')",
        [],
    )
    .unwrap();
    drop(conn);
    let q = Query::open(&dir.path().join("t.sqlite")).unwrap();
    // watching = [1(Pending), 2(Complete), 3(Pending), 4(Error≠Pending 也算结案)]
    let settled = q.get_settled_by_ids(&[1, 2, 3, 4]).unwrap();
    let ids: Vec<i64> = settled.iter().map(|r| r.id).collect();
    assert_eq!(
        ids,
        vec![2, 4],
        "只返回 ≠Pending 的行；Pending 留在 watching 继续等"
    );
    // 全 Pending → 空（watching 不清空）
    assert!(q.get_settled_by_ids(&[1, 3]).unwrap().is_empty());
}

// ――― 服务端搜索（q 模糊匹配） ―――

#[test]
fn search_q_matches_and_counts() {
    let (dir, conn, _) = test_db();
    conn.execute(
        "INSERT INTO calls (ts_ms, runtime_key, chain_id, provider, model, process_name, destination, pid)
         VALUES (1000, 'rt:1', 'ar:1', 'AnthropicMessages', 'GLM-5.3', 'agy', 'api.bigmodel.cn', 123),
                (2000, 'rt:2', 'ar:2', 'Gemini', 'gemini-4-carbon', 'node', 'cloudcode-pa.googleapis.com', 456),
                (3000, 'rt:3', 'ar:3', 'OpenAiChatCompletions', 'qwen4-max', 'codex', 'openai.com', NULL)",
        [],
    ).unwrap();
    drop(conn);
    let q = Query::open(&dir.path().join("t.sqlite")).unwrap();
    let f = |q_s: &str| llm_inspector_trace_store::CallFilter {
        q: Some(q_s.into()),
        ..Default::default()
    };
    // 子串匹配：协议、模型、进程、目标、pid 精确
    assert_eq!(q.count_calls(&f("Anthropic")).unwrap(), 1);
    assert_eq!(q.count_calls(&f("Messages")).unwrap(), 1);
    assert_eq!(q.count_calls(&f("GLM")).unwrap(), 1);
    assert_eq!(
        q.count_calls(&f("gemini")).unwrap(),
        1,
        "ASCII 大小写不敏感"
    );
    assert_eq!(q.count_calls(&f("node")).unwrap(), 1);
    assert_eq!(q.count_calls(&f("bigmodel")).unwrap(), 1);
    assert_eq!(q.count_calls(&f("123")).unwrap(), 1, "pid 命中");
    assert_eq!(
        q.count_calls(&f("12")).unwrap(),
        1,
        "pid 子串：'12' 命中 123"
    );
    assert_eq!(q.count_calls(&f("zyx")).unwrap(), 0, "无命中");
    assert_eq!(q.list_calls_filtered(10, &f("GLM-5.3")).unwrap().len(), 1);
}

// ――― 68 号：前缀索引（任意 K 挂载 + 截断 + 回溯） ―――

use llm_inspector_llm_protocol::canonical;

/// 真实链值造数据：用 canonical 的 chain_values 算前缀值
fn prefix_chain() -> (String, Vec<String>) {
    let ids: Vec<String> = ["sy_1", "tl_2", "ur_3", "tc_4", "tr_5", "ur_6"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    canonical::chain_values(&ids) // (chain_id, steps)
}

#[test]
fn mount_via_prefix_index() {
    let (dir, conn, _) = test_db();
    let (chain_id, steps) = prefix_chain();
    // 父：6 项全量，只落 m1（不落 chain_prefixes——模拟前缀表缺席的老路径）
    insert_call_ts(
        &conn,
        1000,
        &chain_id,
        None,
        "sy_1,tl_2,ur_3,tc_4,tr_5,ur_6",
        &steps[4],
        "rt:1",
    );
    // 68 号：前缀索引表——父的全部前缀链值
    for s in &steps[..5] {
        conn.execute(
            "INSERT INTO chain_prefixes (chain_value, row_id) VALUES (?1, 1)",
            [s],
        )
        .unwrap();
    }
    drop(conn);
    let q = Query::open(&dir.path().join("t.sqlite")).unwrap();
    let _ = &q;

    // 子的候选里有 steps[2]（前缀 3 项处）——既不是父 chain_id 也不是 m1
    let conn2 = Connection::open(dir.path().join("t.sqlite")).unwrap();
    let mount = chain::find_mount(&conn2, &[steps[2].clone(), "ar_none".into()]);
    assert!(mount.is_some(), "前缀索引命中任意 K");
    assert_eq!(mount.unwrap(), steps[2]);
}

#[test]
fn materialize_prefix_truncation() {
    let (dir, conn, _) = test_db();
    let (chain_id, steps) = prefix_chain();
    insert_call_ts(
        &conn,
        1000,
        &chain_id,
        None,
        "sy_1,tl_2,ur_3,tc_4,tr_5,ur_6",
        &steps[4],
        "rt:1",
    );
    for s in &steps[..5] {
        conn.execute(
            "INSERT INTO chain_prefixes (chain_value, row_id) VALUES (?1, 1)",
            [s],
        )
        .unwrap();
    }
    // 子：prev_id = steps[2]（前缀 3 项处挂载），delta = 新 2 项
    insert_call_ts(
        &conn,
        2000,
        "ar_child",
        Some(&steps[2]),
        "tc_7,tr_8",
        "ar_cm1",
        "rt:2",
    );
    drop(conn);

    // materialize 子链：父贡献截到 steps[2] 处 = [sy_1, tl_2, ur_3]（3 项）+ 子 2 项
    let ids = chain::materialize(&conn_of(&dir), std::path::Path::new("/tmp"), "ar_child").unwrap();
    assert_eq!(
        ids,
        vec!["sy_1", "tl_2", "ur_3", "tc_7", "tr_8"],
        "前缀挂载重建：父截到命中前缀处"
    );
}

#[test]
fn chain_prev_via_prefix() {
    let (dir, conn, _) = test_db();
    let (chain_id, steps) = prefix_chain();
    insert_call_ts(
        &conn,
        1000,
        &chain_id,
        None,
        "sy_1,tl_2,ur_3,tc_4,tr_5,ur_6",
        &steps[4],
        "rt:1",
    );
    for s in &steps[..5] {
        conn.execute(
            "INSERT INTO chain_prefixes (chain_value, row_id) VALUES (?1, 1)",
            [s],
        )
        .unwrap();
    }
    insert_call_ts(
        &conn,
        2000,
        "ar_child",
        Some(&steps[2]),
        "tc_7,tr_8",
        "ar_cm1",
        "rt:2",
    );
    drop(conn);
    let q = Query::open(&dir.path().join("t.sqlite")).unwrap();
    let prev = q.chain_prev(2).unwrap().unwrap();
    assert_eq!(prev.row_id, 1);
    assert_eq!(prev.via, "prefix", "via=prefix");
    assert_eq!(prev.item_count, 3, "item_count = 截断后展示数（3 项）");
}

fn conn_of(dir: &tempfile::TempDir) -> Connection {
    Connection::open(dir.path().join("t.sqlite")).unwrap()
}

// ――― 68 号修订：前缀表自引用（#449 现场回归） ―――

#[test]
fn chain_prev_never_self_via_prefix_table() {
    let (dir, conn, _) = test_db();
    let (chain_id, steps) = prefix_chain();
    // 父：只按老行为落库（chain_id/m1——前缀表零条目，模拟先于 68 号的行
    // 或 K=0 场景下父本就不写自己的 chain_id）
    insert_call_ts(
        &conn,
        1000,
        &chain_id,
        None,
        "sy_1,tl_2,ur_3,tc_4,tr_5,ur_6",
        &steps[4],
        "rt:1",
    );
    // 子：K=0 挂载（prev_id = 父 chain_id）。**bug 现场**：子的候选含挂载值，
    // 旧代码把它写进前缀表 → chain_prefixes[挂载值] → 子自己
    insert_call_ts(
        &conn,
        2000,
        "ar_child",
        Some(&chain_id),
        "tc_7,tr_8",
        "ar_cm1",
        "rt:2",
    );
    conn.execute(
        "INSERT INTO chain_prefixes (chain_value, row_id) VALUES (?1, 2)",
        [&chain_id],
    )
    .unwrap(); // 模拟坏行（写侧修复前的产物）
    drop(conn);

    let q = Query::open(&dir.path().join("t.sqlite")).unwrap();
    let prev = q.chain_prev(2).unwrap().unwrap();
    assert_eq!(
        prev.row_id, 1,
        "即使前缀表有自引用坏行，也必须返回父（读侧排除自己）"
    );
    assert_eq!(prev.via, "chain_id");
}

#[test]
fn init_db_cleans_self_referential_prefixes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.sqlite");
    {
        // 最小现场：坏行（前缀值 = 自己的 prev_id）+ 好行
        //（session_ref 列：init_db 会在它上面建索引）
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE calls (id INTEGER PRIMARY KEY AUTOINCREMENT, prev_id TEXT,
                 ts_ms INTEGER DEFAULT 0, chain_id TEXT, chain_m1 TEXT, response_ref TEXT,
                 session_ref TEXT);
             CREATE TABLE chain_prefixes (chain_value TEXT PRIMARY KEY, row_id INTEGER NOT NULL);
             INSERT INTO calls (id, prev_id) VALUES (1, NULL), (2, 'ar_self'), (3, 'ar_ok');
             INSERT INTO chain_prefixes VALUES ('ar_self', 2);   -- 坏：指向自己 prev_id
             INSERT INTO chain_prefixes VALUES ('ar_ok', 1);      -- 好：正常映射",
        )
        .unwrap();
    }
    // init_db 跑清洗（IF NOT EXISTS 建表不动数据 + DELETE 自引用）
    let conn = llm_inspector_trace_store::schema::init_db(&db).unwrap();
    let bad: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM chain_prefixes cp JOIN calls c ON c.id = cp.row_id
         WHERE c.prev_id = cp.chain_value",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let good: i64 = conn
        .query_row("SELECT COUNT(*) FROM chain_prefixes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bad, 0, "自引用映射被清洗");
    assert_eq!(good, 1, "正常映射保留");
}

// ――― 69 号：generic_calls 薄行落库 ―――

#[test]
fn generic_call_row_written() {
    let (dir, conn, _blobs) = test_db();
    drop(conn);
    use llm_inspector_trace_store::{Store, StoreConfig, StoreEvent, UnknownPolicy};
    use std::path::Path;
    let cfg = StoreConfig {
        unknown_policy: Some(UnknownPolicy::Sample),
        ..Default::default()
    };
    // open_with 需要 base 目录（建 traces.sqlite + blobs）
    let store = Store::open_with(&dir.path(), cfg).unwrap();
    store.send(StoreEvent::GenericCall {
        flow: 42,
        ts_ms: 1700000000,
        pid: Some(501),
        process_name: Some("Qianwen Helper".into()),
        host: "chat2.qianwen.com".into(),
        path: "/api/v2/chat".into(),
        method: "POST".into(),
        model: "Qwen".into(),
        req_body: br#"{"model":"Qwen","messages":[]}"#.to_vec(),
        req_decoded: None,
        resp_body: b"data: x".to_vec(),
        resp_decoded: None,
    });
    // 写线程异步消费——close 排空通道
    drop(store);

    let conn = Connection::open(dir.path().join("traces.sqlite")).unwrap();
    let row = conn
        .query_row(
            "SELECT host, path, model, req_bytes, req_blob_ref FROM generic_calls",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row.0, "chat2.qianwen.com");
    assert_eq!(row.1, "/api/v2/chat");
    assert_eq!(row.2, "Qwen");
    assert_eq!(row.3, 30, "req_bytes = 原始体量");
    assert!(row.4.is_some(), "请求体落内容寻址 blob");
}

// ――― 75 号 Phase 1：RemoteStore 帧桥 e2e（agent 进程内模拟） ―――

use llm_inspector_trace_store::{Store, StoreEvent};

#[cfg(unix)]
#[test]
fn remote_store_bridge_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("agent.sock");

    // agent 侧：后台线程监听 + 收帧落本地 Store
    let agent_dir = dir.path().to_path_buf();
    let agent = std::thread::spawn(move || {
        let mut store = Store::open_with(&agent_dir, Default::default()).unwrap();
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let (mut conn, _) = listener.accept().unwrap();
        loop {
            // 手工解码帧（5B 头 + JSON）——测试不依赖 pub decode 路径也行，直接用 pub 的
            let mut head = [0u8; 5];
            use std::io::Read;
            if conn.read_exact(&mut head).is_err() {
                break;
            }
            let len = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
            let mut payload = vec![0u8; len];
            conn.read_exact(&mut payload).unwrap();
            if head[4] == 0x01 {
                if let Ok(ev) = serde_json::from_slice::<StoreEvent>(&payload) {
                    store.send(ev);
                }
            }
        }
    });
    std::thread::sleep(std::time::Duration::from_millis(200)); // 等 listener 起来

    // sysext 侧：RemoteStore 连上发事件
    let remote =
        llm_inspector_trace_store::remote::RemoteStore::connect(&dir.path()).expect("应连上 agent");
    remote.send(StoreEvent::GenericCall {
        flow: 7,
        ts_ms: 1700000000,
        pid: Some(501),
        process_name: Some("bridge-test".into()),
        host: "example.com".into(),
        path: "/api".into(),
        method: "POST".into(),
        model: "m".into(),
        req_body: b"{}".to_vec(),
        req_decoded: None,
        resp_body: b"ok".to_vec(),
        resp_decoded: None,
    });
    std::thread::sleep(std::time::Duration::from_millis(500));
    drop(remote); // 关 socket → agent 读到 EOF 退出循环
    agent.join().unwrap();

    // 验证：agent 侧落库成功
    let conn = Connection::open(dir.path().join("traces.sqlite")).unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM generic_calls WHERE host='example.com'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1, "StoreEvent 经帧桥到 agent 落库");
}
