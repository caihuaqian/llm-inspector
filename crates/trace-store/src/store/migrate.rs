//! A11 Sample 档旧键迁移（2026-12-05 修订配套）：存量行 path 含完整 query
//! → 归一化重写；每类滚动保留最新 5 条；孤儿 blob 回收。幂等，best-effort。

use std::path::Path;

use rusqlite::Connection;

use crate::sampling::normalize_endpoint_path;

pub(crate) fn gc_blob_file(conn: &Connection, blobs_dir: &Path, body_ref: &str) {
    let refs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM unknown_samples WHERE body_ref=?1",
            rusqlite::params![body_ref],
            |r| r.get(0),
        )
        .unwrap_or(1);
    if refs == 0 {
        let _ = std::fs::remove_file(blobs_dir.join(body_ref));
    }
}

/// 旧键迁移（A11 修订 2026-12-05）：存量行的 path 含完整 query → 归一化重写；
/// 每类滚动保留最新 5 条，逐出行的 blob 无引用则回收。幂等，best-effort。
pub(crate) fn migrate_unknown_sample_keys(conn: &Connection, blobs_dir: &Path) {
    let rows: Vec<(i64, String, String, i64, String)> = match conn
        .prepare("SELECT rowid, host, path, ts_ms, body_ref FROM unknown_samples")
    {
        Ok(mut stmt) => stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?,
                ))
            })
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default(),
        Err(_) => return,
    };
    // ① 键归一化重写
    for (rowid, _host, path, _, _) in &rows {
        let norm = crate::sampling::normalize_endpoint_path(path);
        if &norm != path {
            let _ = conn.execute(
                "UPDATE unknown_samples SET path=?1 WHERE rowid=?2",
                rusqlite::params![norm, rowid],
            );
        }
    }
    // ② 每类保留最新 5 条（同 ts 用 rowid 破平）
    let mut by_class: std::collections::HashMap<(String, String), Vec<(i64, i64, String)>> =
        std::collections::HashMap::new();
    for (rowid, host, path, ts_ms, body_ref) in &rows {
        let norm = crate::sampling::normalize_endpoint_path(path);
        by_class
            .entry((host.clone(), norm))
            .or_default()
            .push((*rowid, *ts_ms, body_ref.clone()));
    }
    for (_, mut members) in by_class {
        members.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0))); // 新→旧
        for (rowid, _, body_ref) in members.into_iter().skip(5) {
            let _ = conn.execute("DELETE FROM unknown_samples WHERE rowid=?1", rusqlite::params![rowid]);
            gc_blob_file(conn, blobs_dir, &body_ref);
        }
    }
}

