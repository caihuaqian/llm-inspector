//! SQLite schema（60 号清库重建·v6）。
//!
//! 旧库 v5 归档不迁移——新库按本文件全新 CREATE。

use anyhow::Result;
use rusqlite::Connection;

pub const SCHEMA_VERSION: i64 = 6;

pub const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS calls (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,

    -- 身份与时间
    ts_ms               INTEGER NOT NULL,
    duration_ms         INTEGER NOT NULL DEFAULT 0,
    runtime_key         TEXT UNIQUE NOT NULL,
    flow_id             INTEGER NOT NULL DEFAULT 0,

    -- 链（内嵌；链节点 = 调用行 1:1）
    chain_id            TEXT UNIQUE NOT NULL,
    prev_id             TEXT,
    delta               TEXT,
    chain_m1            TEXT,

    -- 归族与用量
    provider            TEXT NOT NULL,
    model               TEXT NOT NULL DEFAULT '',
    input_tokens        INTEGER NOT NULL DEFAULT 0,
    output_tokens       INTEGER NOT NULL DEFAULT 0,
    cache_read          INTEGER NOT NULL DEFAULT 0,
    cache_write         INTEGER NOT NULL DEFAULT 0,
    cache_read_in_input INTEGER NOT NULL DEFAULT 0,

    -- 归属
    pid                 INTEGER,
    process_name        TEXT,
    destination         TEXT NOT NULL DEFAULT '',
    source              TEXT NOT NULL DEFAULT '',

    -- 结案
    stop_reason         TEXT,
    parser_errors       INTEGER NOT NULL DEFAULT 0,
    completeness        TEXT NOT NULL DEFAULT 'Pending',

    -- 每请求小参数与响应
    request_head_json   TEXT,
    response_blob_ref   TEXT,

    -- 协议级会话与响应标识（100 号：request_ref 改名 session_ref）
    -- session_ref：c_xxx / conv_xxx / prompt_cache_key——这条记录属于哪个对话；
    --              有状态协议按它找本机同会话的上一轮
    -- response_ref：resp_xxx / r_xxx——本次响应的标识；下一轮带
    --               previous_response_id 时按它反查父行
    session_ref         TEXT,
    response_ref        TEXT,

    -- 146 号 L3：用户态流式延迟拆解、连接复用、线上原始字节与中断归因（全可空，兼容存量库）
    ttft_ms             INTEGER,
    first_output_ms     INTEGER,
    abort_source        TEXT,
    conn_reused         INTEGER,
    connect_ms          INTEGER,
    wire_req_bytes      INTEGER,
    wire_resp_bytes     INTEGER
);

CREATE INDEX IF NOT EXISTS idx_calls_ts ON calls(ts_ms DESC);
CREATE INDEX IF NOT EXISTS idx_calls_chain ON calls(chain_id);
CREATE INDEX IF NOT EXISTS idx_calls_m1 ON calls(chain_m1);
CREATE INDEX IF NOT EXISTS idx_calls_resp_ref ON calls(response_ref);
CREATE INDEX IF NOT EXISTS idx_calls_session_ref ON calls(session_ref);
-- 145 号 L2：只读分析视图二级索引（反查子节点/分叉；按进程与 PID 的复合索引在 ensure_l2_and_l3 中按列存在性幂等创建，兼容最小单测桩表）
CREATE INDEX IF NOT EXISTS idx_calls_prev_id ON calls(prev_id) WHERE prev_id IS NOT NULL;

-- 68 号：前缀索引——每调用的每个前缀链值 → 行号。
-- 挂载从"只认 chain_id/chain_m1 两点"升级为任意前缀点查（容忍任意深度
-- 尾部重组，如 Chat 系框架穿插 system 的位置重排）。主键即索引，点查 O(1)。
CREATE TABLE IF NOT EXISTS chain_prefixes (
    chain_value TEXT PRIMARY KEY,
    row_id      INTEGER NOT NULL
);

-- 69 号：不认识的 LLM 请求（六键命中但四家形状都不认领）。
-- 薄行——可列表、可统计出现频率（喂自动晋级）；不进 calls、不参与用量。
-- 原始体走内容寻址 blob（req_blob_ref/resp_blob_ref）。
CREATE TABLE IF NOT EXISTS generic_calls (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms         INTEGER NOT NULL,
    flow          INTEGER NOT NULL DEFAULT 0,
    host          TEXT NOT NULL,
    path          TEXT NOT NULL,
    method        TEXT NOT NULL DEFAULT 'POST',
    pid           INTEGER,
    process_name  TEXT,
    model         TEXT NOT NULL DEFAULT '',
    req_blob_ref  TEXT,
    resp_blob_ref TEXT,
    req_bytes     INTEGER NOT NULL DEFAULT 0,
    resp_bytes    INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_generic_ts ON generic_calls(ts_ms DESC);
CREATE INDEX IF NOT EXISTS idx_generic_host ON generic_calls(host);

CREATE TABLE IF NOT EXISTS unknown_samples (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    month TEXT NOT NULL,
    host TEXT NOT NULL,
    path TEXT NOT NULL,
    ts_ms INTEGER NOT NULL,
    body_ref TEXT,
    body_size INTEGER,
    method TEXT,
    content_type TEXT
);
"#;

/// 打开（或创建）数据库。
///
/// 唯一的存量迁移（100 号 §3.1）：旧 v6 库的第 26 列叫 `request_ref`（全库
/// NULL、从无生产写入）→ 幂等改名为 `session_ref`。必须在 `SCHEMA_SQL` 之前
/// 跑，否则建 `idx_calls_session_ref` 会报 `no such column`。
pub fn init_db(path: &std::path::Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    rename_request_ref_column(&conn)?;
    conn.execute_batch(SCHEMA_SQL)?;
    ensure_l3_columns(&conn)?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    // 68 号修订（修 #449 自引用）：清洗"前缀表里指向自己 prev_id 的映射"——
    // 写侧已跳过挂载值，这里清存量（幂等；root 权限下每次启动跑一次）
    conn.execute(
        "DELETE FROM chain_prefixes WHERE EXISTS (
            SELECT 1 FROM calls c
            WHERE c.id = chain_prefixes.row_id AND c.prev_id = chain_prefixes.chain_value)",
        [],
    )?;
    // 119 号修订：清洗"值等于某行的 chain_id、却指向另一行"的前缀条目。写侧以前把挂载点
    // 之前的旧候选也写进索引，其中等于祖父行 chain_id 的值没人索引过，被指到了孙子行上；
    // 读侧按时间取最近的，会认错上一节点。这些值的主人走 chain_id 一定能查到，删掉是安全的。
    // 写侧已改成只写挂载点之后的候选，这里清存量（幂等）
    let mispointed = conn.execute(
        "DELETE FROM chain_prefixes WHERE EXISTS (
            SELECT 1 FROM calls o
            WHERE o.chain_id = chain_prefixes.chain_value AND o.id != chain_prefixes.row_id)",
        [],
    )?;
    if mispointed > 0 {
        tracing::info!(mispointed, "119 号：清洗指错行的前缀索引条目");
    }
    Ok(conn)
}

/// `request_ref` → `session_ref`（幂等）：表不存在、已是新列名、或两列都没有时不动。
fn rename_request_ref_column(conn: &Connection) -> Result<()> {
    let legacy: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('calls') WHERE name = 'request_ref'",
        [],
        |r| r.get(0),
    )?;
    if legacy == 0 {
        return Ok(());
    }
    conn.execute(
        "ALTER TABLE calls RENAME COLUMN request_ref TO session_ref",
        [],
    )?;
    tracing::info!("存量库迁移：calls.request_ref → session_ref（100 号）");
    Ok(())
}

/// 146 号 L3：存量 v6 库幂等补齐 7 个可空流式指标列（O(1) 字典更新，不重写旧行，已有列自动跳过）。
fn ensure_l3_columns(conn: &Connection) -> Result<()> {
    const L3_COLS: &[(&str, &str)] = &[
        ("ttft_ms", "INTEGER"),
        ("first_output_ms", "INTEGER"),
        ("abort_source", "TEXT"),
        ("conn_reused", "INTEGER"),
        ("connect_ms", "INTEGER"),
        ("wire_req_bytes", "INTEGER"),
        ("wire_resp_bytes", "INTEGER"),
    ];
    let existing: std::collections::HashSet<String> = {
        let mut stmt = conn.prepare("SELECT name FROM pragma_table_info('calls')")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut added = 0usize;
    for &(name, ty) in L3_COLS {
        if !existing.contains(name) {
            conn.execute(&format!("ALTER TABLE calls ADD COLUMN {name} {ty}"), [])?;
            added += 1;
        }
    }
    if added > 0 {
        tracing::info!(added, "存量库迁移：calls 幂等补齐 L3 流式观测可空列（146 号）");
    }
    if existing.contains("process_name") && existing.contains("ts_ms") {
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_calls_proc_ts ON calls(process_name, ts_ms DESC)",
            [],
        )?;
    }
    if existing.contains("pid") && existing.contains("ts_ms") {
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_calls_pid_ts ON calls(pid, ts_ms DESC) WHERE pid IS NOT NULL",
            [],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column_names(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('calls') ORDER BY cid")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    #[test]
    fn fresh_db_v6() {
        let dir = tempfile::tempdir().unwrap();
        let conn = init_db(&dir.path().join("t.sqlite")).unwrap();
        let v: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 6);
        let cols = column_names(&conn);
        assert_eq!(cols.len(), 34, "v6 27 列 + 146 号 L3 7 可空列 = 34 列");
        assert!(cols.contains(&"session_ref".to_string()));
        assert!(cols.contains(&"ttft_ms".to_string()));
        assert!(cols.contains(&"first_output_ms".to_string()));
        assert!(cols.contains(&"abort_source".to_string()));
        assert!(!cols.contains(&"request_ref".to_string()));
        // 旧库遗留的 sessions 空表：新库不再创建
        let sessions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sessions'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sessions, 0);
    }

    /// 100 号验收 1：存量 v6 库（第 26 列叫 request_ref）打开后自动改名，
    /// 列数不变、数据保留、索引建好，且重复打开幂等。
    /// 119 号：启动时删掉"值是某行的 chain_id、却指向另一行"的前缀条目；
    /// 正常条目（值是某行 delta 里的中间前缀）留着。幂等。
    #[test]
    fn init_db_removes_mispointed_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sqlite");
        {
            let conn = init_db(&path).unwrap();
            conn.execute(
                "INSERT INTO calls (id, ts_ms, runtime_key, chain_id, prev_id, delta, provider)
                 VALUES (1, 1, 'rt:1', 'ar_grand', NULL, 'a,b,c', 'test'),
                        (2, 2, 'rt:2', 'ar_father', 'ar_grand', 'd,e', 'test'),
                        (3, 3, 'rt:3', 'ar_child', 'ar_father', 'f,g', 'test')",
                [],
            )
            .unwrap();
            // 正常两条；"ar_grand" 是祖父的 chain_id 却指向孙子（119 号清洗）；
            // "ar_father" 是第 3 行自己的挂载点，指回自己（68 号的自引用清洗）
            for (value, row_id) in [("ar_inner_of_1", 1), ("ar_inner_of_3", 3), ("ar_grand", 3), ("ar_father", 3)] {
                conn.execute(
                    "INSERT INTO chain_prefixes (chain_value, row_id) VALUES (?1, ?2)",
                    rusqlite::params![value, row_id],
                )
                .unwrap();
            }
        }
        let conn = init_db(&path).unwrap();
        let left: Vec<String> = conn
            .prepare("SELECT chain_value FROM chain_prefixes ORDER BY chain_value")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap();
        assert_eq!(left, ["ar_inner_of_1", "ar_inner_of_3"], "只留正常的条目");
        // 再开一次不再报错、结果不变
        drop(conn);
        let conn = init_db(&path).unwrap();
        let n: i64 = conn.query_row("SELECT count(*) FROM chain_prefixes", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
    }

    #[test]
    fn legacy_request_ref_is_renamed_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sqlite");
        {
            // 造旧库：用当前 DDL 把 session_ref 换回 request_ref、去掉新索引
            let legacy_ddl = SCHEMA_SQL
                .replace("session_ref         TEXT", "request_ref         TEXT")
                .replace(
                    "CREATE INDEX IF NOT EXISTS idx_calls_session_ref ON calls(session_ref);",
                    "",
                );
            assert!(legacy_ddl.contains("request_ref"));
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&legacy_ddl).unwrap();
            conn.execute(
                "INSERT INTO calls (ts_ms, runtime_key, chain_id, provider, request_ref)
                 VALUES (1, 'rt:old', 'ar_old', 'test', 'c_legacy')",
                [],
            )
            .unwrap();
        }
        let conn = init_db(&path).unwrap();
        let cols = column_names(&conn);
        assert_eq!(cols.len(), 34);
        assert!(cols.contains(&"session_ref".to_string()));
        assert!(cols.contains(&"ttft_ms".to_string()));
        assert!(!cols.contains(&"request_ref".to_string()));
        let kept: Option<String> = conn
            .query_row(
                "SELECT session_ref FROM calls WHERE runtime_key = 'rt:old'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept.as_deref(), Some("c_legacy"), "改列名不丢数据");
        let idx: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_calls_session_ref'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx, 1, "新索引已建");
        drop(conn);
        // 幂等：再打开一次不报错、列不变
        let again = init_db(&path).unwrap();
        assert_eq!(column_names(&again).len(), 34);
    }

    /// 146 号验收：既有 27 列 v6 存量库升级后自动补齐 7 个 L3 列与 3 个 L2 索引，历史记录完好且 L3 默认为 NULL。
    #[test]
    fn legacy_27_col_v6_migrates_l3_and_l2_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v6_27col.sqlite");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE calls (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    ts_ms INTEGER NOT NULL,
                    duration_ms INTEGER NOT NULL DEFAULT 0,
                    runtime_key TEXT UNIQUE NOT NULL,
                    flow_id INTEGER NOT NULL DEFAULT 0,
                    chain_id TEXT UNIQUE NOT NULL,
                    prev_id TEXT,
                    delta TEXT,
                    chain_m1 TEXT,
                    provider TEXT NOT NULL,
                    model TEXT NOT NULL DEFAULT '',
                    input_tokens INTEGER NOT NULL DEFAULT 0,
                    output_tokens INTEGER NOT NULL DEFAULT 0,
                    cache_read INTEGER NOT NULL DEFAULT 0,
                    cache_write INTEGER NOT NULL DEFAULT 0,
                    cache_read_in_input INTEGER NOT NULL DEFAULT 0,
                    pid INTEGER,
                    process_name TEXT,
                    destination TEXT NOT NULL DEFAULT '',
                    source TEXT NOT NULL DEFAULT '',
                    stop_reason TEXT,
                    parser_errors INTEGER NOT NULL DEFAULT 0,
                    completeness TEXT NOT NULL DEFAULT 'Pending',
                    request_head_json TEXT,
                    response_blob_ref TEXT,
                    session_ref TEXT,
                    response_ref TEXT
                );
                INSERT INTO calls (ts_ms, duration_ms, runtime_key, chain_id, provider, model, input_tokens, completeness)
                VALUES (1798000000000, 1234, 'rt:v6:1', 'ar:v6:1', 'AnthropicMessages', 'claude-sonnet-4', 4096, 'Complete');",
            )
            .unwrap();
            assert_eq!(column_names(&conn).len(), 27);
        }
        let conn = init_db(&path).unwrap();
        assert_eq!(column_names(&conn).len(), 34);
        let (in_tok, ttft, abort): (i64, Option<i64>, Option<String>) = conn
            .query_row(
                "SELECT input_tokens, ttft_ms, abort_source FROM calls WHERE runtime_key='rt:v6:1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(in_tok, 4096);
        assert_eq!(ttft, None);
        assert_eq!(abort, None);
        for idx_name in ["idx_calls_prev_id", "idx_calls_proc_ts", "idx_calls_pid_ts"] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name=?1",
                    [idx_name],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "索引 {idx_name} 已幂等创建");
        }
        drop(conn);
        let again = init_db(&path).unwrap();
        assert_eq!(column_names(&again).len(), 34);
    }
}
