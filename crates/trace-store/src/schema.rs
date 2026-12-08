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

    -- wire 级引用（previous_response_id 挂载 + 排障溯源）
    request_ref         TEXT,
    response_ref        TEXT
);

CREATE INDEX IF NOT EXISTS idx_calls_ts ON calls(ts_ms DESC);
CREATE INDEX IF NOT EXISTS idx_calls_chain ON calls(chain_id);
CREATE INDEX IF NOT EXISTS idx_calls_m1 ON calls(chain_m1);
CREATE INDEX IF NOT EXISTS idx_calls_resp_ref ON calls(response_ref);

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

CREATE TABLE IF NOT EXISTS sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_key TEXT UNIQUE NOT NULL,
    source TEXT,
    started_ms INTEGER NOT NULL,
    last_active_ms INTEGER,
    ended_ms INTEGER,
    status TEXT NOT NULL DEFAULT 'active'
);
"#;

/// 打开（或创建）数据库。v6 清库重建——不做迁移。
pub fn init_db(path: &std::path::Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.execute_batch(SCHEMA_SQL)?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_db_v6() {
        let dir = tempfile::tempdir().unwrap();
        let conn = init_db(&dir.path().join("t.sqlite")).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 6);
        let cols: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_table_info('calls')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cols, 27, "27 列（含 chain_m1）");
    }
}
