//! SQLite schema 与迁移。

use anyhow::Result;
use rusqlite::Connection;

pub const SCHEMA_VERSION: i64 = 3;

pub const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS calls (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    flow_id INTEGER NOT NULL,
    ts_ms INTEGER NOT NULL,
    pid INTEGER,
    process_name TEXT,
    destination TEXT,
    provider TEXT,
    model TEXT,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read INTEGER NOT NULL DEFAULT 0,
    cache_write INTEGER NOT NULL DEFAULT 0,
    cache_read_in_input INTEGER NOT NULL DEFAULT 0,
    stop_reason TEXT,
    parser_errors INTEGER NOT NULL DEFAULT 0,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    conversation_key TEXT,
    content_preview TEXT,
    completeness TEXT NOT NULL DEFAULT 'Complete',
    request_blob_ref TEXT,
    response_blob_ref TEXT,
    raw_events_ref TEXT
);

CREATE INDEX IF NOT EXISTS idx_calls_ts ON calls(ts_ms);
CREATE INDEX IF NOT EXISTS idx_calls_provider ON calls(provider);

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

CREATE INDEX IF NOT EXISTS idx_unknown_key ON unknown_samples(month, host, path);

CREATE TABLE IF NOT EXISTS sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started_ms INTEGER NOT NULL,
    ended_ms INTEGER,
    client TEXT,
    metadata TEXT
);
"#;

/// 打开（或创建）数据库并执行迁移。
pub fn init_db(path: &std::path::Path) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(path)?;
    // WAL：扩展进程写 / CLI 进程读 的跨进程并发安全（25 号阶段 0）
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    let prev: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    conn.execute_batch(SCHEMA_SQL)?;
    // v2 → v3：calls 补 conversation_key（会话关联，33+ 号）
    if prev == 2 {
        let _ = conn.execute(
            "ALTER TABLE calls ADD COLUMN conversation_key TEXT",
            [],
        );
    }
    // v1 → v2：calls 补 duration_ms（新库 CREATE 已含，旧库 ALTER）
    if prev == 1 {
        let _ = conn.execute(
            "ALTER TABLE calls ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT 0",
            [],
        );
    }
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_creates_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let conn = init_db(&dir.path().join("test.sqlite")).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM calls", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
}
