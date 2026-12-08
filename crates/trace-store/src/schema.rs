//! SQLite schema 与迁移。

use anyhow::Result;
use rusqlite::Connection;

pub const SCHEMA_VERSION: i64 = 5;

pub const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS calls (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    flow_id INTEGER NOT NULL,
    ts_ms INTEGER NOT NULL,
    source TEXT,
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
    call_id TEXT NOT NULL DEFAULT '',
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
    session_key TEXT UNIQUE NOT NULL,   -- 与 calls.conversation_key 同源
    source TEXT,                        -- 首见归属（域名或应用名）
    started_ms INTEGER NOT NULL,        -- call_start 首达即 INSERT，'active'
    last_active_ms INTEGER,
    ended_ms INTEGER,
    status TEXT NOT NULL DEFAULT 'active'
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
    // v3 → v4（39 号）：sessions 重建（旧表零数据）+ calls 加 source +
    // 存量行 source 回填（process_name 派生应用名）
    if prev == 3 {
        let _ = conn.execute_batch(
            "DROP TABLE IF EXISTS sessions;
             CREATE TABLE sessions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_key TEXT UNIQUE NOT NULL,
                source TEXT,
                started_ms INTEGER NOT NULL,
                last_active_ms INTEGER,
                ended_ms INTEGER,
                status TEXT NOT NULL DEFAULT 'active'
             );",
        );
        let _ = conn.execute("ALTER TABLE calls ADD COLUMN source TEXT", []);
        let paths: Vec<String> = conn
            .prepare("SELECT DISTINCT process_name FROM calls WHERE process_name IS NOT NULL")
            .and_then(|mut stmt| {
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                Ok(rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
            })
            .unwrap_or_default();
        for path in paths {
            let src = crate::source_from_process(&path);
            let _ = conn.execute(
                "UPDATE calls SET source = ?1 WHERE process_name = ?2 AND source IS NULL",
                rusqlite::params![src, path],
            );
        }
    }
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
    // v4 → v5（54 号）：calls 加 call_id（经典路径两段写的精确匹配键；
    // 新库 CREATE 已含该列，旧库 ALTER——已存在则忽略）
    if (1..=4).contains(&prev) {
        let _ = conn.execute(
            "ALTER TABLE calls ADD COLUMN call_id TEXT NOT NULL DEFAULT ''",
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

#[cfg(test)]
mod v4_tests {
    use super::*;
    use rusqlite::Connection;

    /// v3 → v4 迁移：旧 sessions 被重建为新结构；calls 获得 source 列并按
    /// process_name 派生回填（39 号）。
    #[test]
    fn migrates_v3_to_v4_backfills_source() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.sqlite");
        // 手工造一个 v3 形态的库：
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "CREATE TABLE calls (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    flow_id INTEGER NOT NULL, ts_ms INTEGER NOT NULL,
                    pid INTEGER, process_name TEXT, destination TEXT,
                    provider TEXT, model TEXT,
                    input_tokens INTEGER NOT NULL DEFAULT 0,
                    output_tokens INTEGER NOT NULL DEFAULT 0,
                    cache_read INTEGER NOT NULL DEFAULT 0,
                    cache_write INTEGER NOT NULL DEFAULT 0,
                    cache_read_in_input INTEGER NOT NULL DEFAULT 0,
                    stop_reason TEXT, parser_errors INTEGER NOT NULL DEFAULT 0,
                    duration_ms INTEGER NOT NULL DEFAULT 0, conversation_key TEXT,
                    content_preview TEXT,
                    completeness TEXT NOT NULL DEFAULT 'Complete',
                    request_blob_ref TEXT, response_blob_ref TEXT, raw_events_ref TEXT);
                 CREATE TABLE sessions (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    started_ms INTEGER NOT NULL, ended_ms INTEGER, client TEXT, metadata TEXT);
                 INSERT INTO calls (flow_id, ts_ms, pid, process_name, destination, provider, model)
                 VALUES (1, 100, 42,
                    '/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge Helper',
                    'x:443', 'AnthropicMessages', 'claude');
                 INSERT INTO calls (flow_id, ts_ms, pid, process_name, destination, provider, model)
                 VALUES (2, 200, 43, '/Users/u/.nvm/versions/node/v24/bin/codex', 'y:443',
                    'OpenAiResponses', 'gpt-5.2');
                 PRAGMA user_version = 3;",
            )
            .unwrap();
        }
        // 迁移
        let conn = init_db(&db).unwrap();
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        // sessions 新结构
        let cols: i64 = conn
            .query_row("SELECT COUNT(*) FROM pragma_table_info('sessions')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cols, 7, "sessions 七列（id/session_key/source/started/last_active/ended/status）");
        // source 回填
        let (s1, s2): (String, String) = conn
            .query_row(
                "SELECT (SELECT source FROM calls WHERE flow_id=1), (SELECT source FROM calls WHERE flow_id=2)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(s1, "Microsoft Edge", ".app 路径 → 应用名");
        assert_eq!(s2, "codex", "普通路径 → 可执行名");
    }

    #[test]
    fn source_from_process_variants() {
        assert_eq!(
            crate::source_from_process(
                "/Applications/Microsoft Edge.app/Contents/Frameworks/x/Helpers/Microsoft Edge Helper (Aperitif).app/Contents/MacOS/Microsoft Edge Helper (Aperitif)"
            ),
            "Microsoft Edge"
        );
        assert_eq!(crate::source_from_process("/Users/u/.local/bin/agy"), "agy");
        assert_eq!(crate::source_from_process("codex"), "codex");
    }
}
