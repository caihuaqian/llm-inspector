//! full 档样本落盘：samples/*.json 完整成对 + 静态资源过滤 + 脱敏 + blob 管理。
//! 原 store.rs 拆分（37 号重构）。


use anyhow::Result;
use sha2::{Digest, Sha256};

use crate::store::migrate::gc_blob_file;
use crate::store::{SAMPLE_MAX, Writer};

/// 静态资源过滤（33 号评审 #1）：true = 跳过不录。
/// 黑名单制——未知类型保留（发现语义）。
fn is_static_resource(req_ct: Option<&str>, resp_ct: Option<&str>) -> bool {
    let ct = resp_ct
        .or(req_ct)
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    ct.starts_with("image/")
        || ct.starts_with("font/")
        || ct.starts_with("audio/")
        || ct.starts_with("video/")
        || ct == "text/css"
        || ct.contains("javascript")
}

/// 脱敏（33 号评审 #2）：--redact 时替换鉴权头
fn redact_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    const SENSITIVE: &[&str] = &[
        "cookie",
        "set-cookie",
        "authorization",
        "proxy-authorization",
        "x-api-key",
    ];
    headers
        .iter()
        .map(|(k, v)| {
            if SENSITIVE.contains(&k.to_ascii_lowercase().as_str()) {
                (k.clone(), "[REDACTED]".to_string())
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
}

fn b64(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// 文件名安全化
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// ts_ms → "YYYY-MM"（UTC，civil-from-days，无 chrono 依赖）。
pub fn month_str(ts_ms: u64) -> String {
    let days = (ts_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y0 = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y0 + 1 } else { y0 };
    format!("{y:04}-{m:02}")
}

/// 数据目录属主的 uid/gid（root 扩展写入用户目录后 chown 归还——33 号实测坑：
/// 系统 0700 + root 属主 = 用户自己进不去 samples/）
#[cfg(unix)]
fn dir_owner(path: &std::path::Path) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::metadata(path).ok()?;
    Some((md.uid(), md.gid()))
}

#[cfg(unix)]
fn chown_to_owner(file: &std::path::Path, owner_dir: &std::path::Path) {
    use std::os::unix::fs::chown;
    if let Some((uid, gid)) = dir_owner(owner_dir) {
        let _ = chown(file, Some(uid), Some(gid));
    }
}

fn header_value(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
}

impl Writer {
    pub(crate) fn write_full_sample(
        &mut self,
        flow: u64,
        pid: &Option<u32>,
        process_name: &Option<String>,
        ts_ms: u64,
        host: &str,
        url: &str,
        method: &str,
        content_type: &Option<String>,
        req_headers: &[(String, String)],
        req_body: &[u8],
        req_decoded: Option<&Vec<u8>>,
        resp_status: Option<u16>,
        resp_headers: &[(String, String)],
        resp_body: &[u8],
        resp_decoded: Option<&Vec<u8>>,
    ) -> Result<()> {
        if let Some(rh) = &self.samples_cfg.record_host {
            if !host.contains(rh.as_str()) {
                return Ok(());
            }
        }
        // 2026-12-05 用户裁定：Full 档 = 尽量全抓（仅静态资源过滤在前面挡）。
        // 条数配额删除——"20 对/host/会话"被遥测突发烧穿挤掉真 API 样本（chatgpt 事故），
        // 且"会话"基数随扩展重启清零，防不住任何东西。磁盘本机自管（2.6TB 可用）。

        std::fs::create_dir_all(&self.samples_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&self.samples_dir, std::fs::Permissions::from_mode(0o700));
            // root 扩展场景：目录归还用户属主（否则 0700+root = 用户无法访问）
            if let Some(base) = self.samples_dir.parent() {
                chown_to_owner(&self.samples_dir, base);
            }
        }
        let (rq_h, rs_h) = if self.samples_cfg.redact {
            (redact_headers(req_headers), redact_headers(resp_headers))
        } else {
            (req_headers.to_vec(), resp_headers.to_vec())
        };
        let cap = |b: &[u8]| -> Vec<u8> { b.iter().copied().take(SAMPLE_MAX).collect() };
        let body_text = |d: Option<&Vec<u8>>| {
            d.map(|x| String::from_utf8_lossy(&cap(x)).into_owned())
                .filter(|t| !t.is_empty())
        };
        let sample = serde_json::json!({
            "schema_version": 1,
            "ts_ms": ts_ms,
            "flow": flow,
            "pid": pid,
            "process": process_name,
            "request": {
                "method": method,
                "url": url,
                "headers": rq_h,
                "body_b64": b64(&cap(req_body)),
                "body_text": body_text(req_decoded),
                "content_type": content_type,
            },
            "response": {
                "status": resp_status,
                "headers": rs_h,
                "body_b64": b64(&cap(resp_body)),
                "body_text": body_text(resp_decoded),
            },
            "meta": {
                "unknown_policy": "full",
                "record_host": self.samples_cfg.record_host,
                "redact": self.samples_cfg.redact,
            },
        });
        let path_hash: String = {
            let mut h: u64 = 0;
            for b in url.bytes() {
                h = h.wrapping_mul(31).wrapping_add(b as u64);
            }
            format!("{h:08x}")
        };
        let name = format!(
            "{}-{}-{}-{}.json",
            ts_ms,
            flow,
            sanitize(host),
            &path_hash[..8.min(path_hash.len())]
        );
        let fpath = self.samples_dir.join(name);
        std::fs::write(&fpath, serde_json::to_vec(&sample)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&fpath, std::fs::Permissions::from_mode(0o600));
            if let Some(base) = self.samples_dir.parent() {
                chown_to_owner(&fpath, base);
            }
        }
        Ok(())
    }

    /// 写 blob 文件（content-addressed：SHA-256 前缀）。
    pub(crate) fn write_blob(&self, data: &[u8]) -> String {
        let hash = Sha256::digest(data);
        let name = format!("{:x}", hash);
        let path = self.blobs.join(&name);
        if !path.exists() {
            let _ = std::fs::write(&path, data);
        }
        name
    }

    /// 滚动配额：该端点类只保留最新 KEEP_PER_CLASS 条，逐出的行删除；
    /// 其 blob 文件若无其他行引用则一并回收（内容寻址去重，可能共享）。
    pub(crate) fn evict_overflow(&self, host: &str, norm_path: &str) {
        const KEEP_PER_CLASS: i64 = 5;
        let evicted: Vec<String> = match self.conn.prepare(
            "SELECT body_ref FROM unknown_samples WHERE host=?1 AND path=?2
             AND rowid NOT IN (
                SELECT rowid FROM unknown_samples WHERE host=?1 AND path=?2
                ORDER BY ts_ms DESC, rowid DESC LIMIT ?3)",
        ) {
            Ok(mut stmt) => stmt
                .query_map(rusqlite::params![host, norm_path, KEEP_PER_CLASS], |r| {
                    r.get(0)
                })
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default(),
            Err(_) => return,
        };
        let _ = self.conn.execute(
            "DELETE FROM unknown_samples WHERE host=?1 AND path=?2
             AND rowid NOT IN (
                SELECT rowid FROM unknown_samples WHERE host=?1 AND path=?2
                ORDER BY ts_ms DESC, rowid DESC LIMIT ?3)",
            rusqlite::params![host, norm_path, KEEP_PER_CLASS],
        );
        for body_ref in evicted {
            self.gc_blob(&body_ref);
        }
    }

    /// blob 无引用则删文件（best-effort）。
    fn gc_blob(&self, body_ref: &str) {
        gc_blob_file(&self.conn, &self.blobs, body_ref);
    }
}

#[cfg(test)]
mod full_sample_tests {
    // 只有下面的测试用到这几个类型
    use crate::store::{Store, StoreConfig, StoreEvent, UnknownPolicy};

    fn sample_ev(flow: u64, host: &str, ct: &str) -> StoreEvent {
        StoreEvent::UnknownSample {
            flow,
            pid: Some(42),
            process_name: Some("Microsoft Edge".into()),
            ts_ms: 1_000 + flow,
            host: host.into(),
            path: "/api/chat".into(),
            url: format!("https://{host}/api/chat"),
            method: "POST".into(),
            content_type: Some(ct.into()),
            req_headers: vec![
                ("host".into(), host.into()),
                ("cookie".into(), "SID=secret".into()),
            ],
            req_body: b"f.req=%5B%5B".to_vec(),
            req_decoded: Some(b"f.req=[[".to_vec()),
            resp_status: Some(200),
            resp_headers: vec![("content-type".into(), ct.into())],
            resp_body: b")]}'\n[[[\"wrb.fr\"".to_vec(),
            resp_decoded: None,
        }
    }

    #[test]
    fn full_mode_writes_schema_versioned_file_with_perms() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with(
            dir.path(),
            StoreConfig {
                unknown_policy: Some(UnknownPolicy::Full),
                ..Default::default()
            },
        )
        .unwrap();
        store.send(sample_ev(1, "gemini.google.com", "application/json"));
        store.close();

        let sdir = dir.path().join("samples");
        let files: Vec<_> = std::fs::read_dir(&sdir)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(files.len(), 1, "full 模式应产出一个样本文件");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(files[0].path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "样本文件必须 0600");
            let dmode = std::fs::metadata(&sdir).unwrap().permissions().mode();
            assert_eq!(dmode & 0o777, 0o700, "samples 目录必须 0700");
        }
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(files[0].path()).unwrap()).unwrap();
        assert_eq!(v["schema_version"], 1, "schema_version=1");
        assert_eq!(v["request"]["method"], "POST");
        assert_eq!(v["response"]["status"], 200);
        assert!(v["request"]["body_b64"].is_string());
        assert_eq!(v["request"]["body_text"], "f.req=[[");
        assert_eq!(
            v["request"]["headers"][1][1], "SID=secret",
            "未开 redact 原样保留"
        );
    }

    #[test]
    fn full_mode_redacts_sensitive_headers() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with(
            dir.path(),
            StoreConfig {
                unknown_policy: Some(UnknownPolicy::Full),
                redact: true,
                ..Default::default()
            },
        )
        .unwrap();
        store.send(sample_ev(1, "a.com", "application/json"));
        store.close();
        let f = std::fs::read_dir(dir.path().join("samples"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(f.path()).unwrap()).unwrap();
        assert_eq!(
            v["request"]["headers"][1][1], "[REDACTED]",
            "cookie 必须被脱敏"
        );
    }

    #[test]
    fn static_resources_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with(
            dir.path(),
            StoreConfig {
                unknown_policy: Some(UnknownPolicy::Full),
                ..Default::default()
            },
        )
        .unwrap();
        for (i, ct) in [
            "image/png",
            "font/woff2",
            "text/css",
            "application/javascript",
        ]
        .iter()
        .enumerate()
        {
            store.send(sample_ev(i as u64 + 1, "cdn.example.com", ct));
        }
        store.close();
        let sdir = dir.path().join("samples");
        let n = std::fs::read_dir(&sdir).map(|d| d.count()).unwrap_or(0);
        assert_eq!(n, 0, "静态资源一律不录");
    }

    #[test]
    fn full_mode_no_count_cap() {
        // 2026-12-05 用户裁定：Full 档 = 尽量全抓（仅静态资源过滤）。
        // 同 host 连发 50 对必须 50 个文件全落——条数闸已删（chatgpt 事故）。
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_with(
            dir.path(),
            StoreConfig {
                unknown_policy: Some(UnknownPolicy::Full),
                ..Default::default()
            },
        )
        .unwrap();
        for i in 0..50 {
            store.send(sample_ev(i, "same.example.com", "application/json"));
        }
        store.close();
        let n = std::fs::read_dir(dir.path().join("samples"))
            .unwrap()
            .count();
        assert_eq!(n, 50, "Full 档不设条数配额，全量落盘");
    }
}
