//! A11 Sample 档分类键（2026-12-05 修订）。
//!
//! 旧版问题：键含完整 path+query → `?zx=随机&t=时间戳` 每次请求都是"新类"，
//! 类无限膨胀（2026-12 一个月 278 行/153 类）；固定路径真端点 5 条封顶后
//! 月底也不再更新。
//!
//! 修订：键 = host + 归一化路径（去 query；UUID/长 hex/纯数字段 → `{id}`），
//! 配额 = 每类**滚动保留最近 5 条**（无月窗）。计数持久于 sqlite。

/// 端点分类键：`host|归一化路径`。
pub fn endpoint_class_key(host: &str, path: &str) -> String {
    format!("{host}|{}", normalize_endpoint_path(path))
}

/// 路径归一化：去 query/fragment；ID 形态的段替换为 `{id}`。
/// - `/log?zx=abc&t=123`        → `/log`
/// - `/conversation/6b13ab53-…` → `/conversation/{id}`
/// - `/v1/processSession`       → 不动（普通词，v1 非 ID）
pub fn normalize_endpoint_path(path: &str) -> String {
    let no_query = path.split(['?', '#']).next().unwrap_or(path);
    let segs: Vec<String> = no_query
        .split('/')
        .map(|s| {
            if is_id_segment(s) {
                "{id}".to_string()
            } else {
                s.to_string()
            }
        })
        .collect();
    segs.join("/")
}

/// 段是否为"标识符形态"：UUID、长 hex（≥16）、纯数字。
fn is_id_segment(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    // UUID：hex 8-4-4-4-12（带连字符）
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() == 5 {
        let lens: Vec<usize> = parts.iter().map(|p| p.len()).collect();
        if lens == [8, 4, 4, 4, 12]
            && parts
                .iter()
                .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return true;
        }
    }
    // 纯数字（任意长度：资源 ID、时间戳段）
    if s.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    // 长 hex（≥16：SHA/会话 token 等）
    s.len() >= 16 && s.chars().all(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_and_fragment_stripped() {
        assert_eq!(normalize_endpoint_path("/log?zx=abc&t=123"), "/log");
        assert_eq!(normalize_endpoint_path("/a/b#frag"), "/a/b");
    }

    #[test]
    fn id_like_segments_normalized() {
        assert_eq!(
            normalize_endpoint_path(
                "/backend-api/conversation/6b13ab53-5bec-83eb-be43-5d44ca29e2c8"
            ),
            "/backend-api/conversation/{id}"
        );
        assert_eq!(normalize_endpoint_path("/item/12345"), "/item/{id}");
        assert_eq!(
            normalize_endpoint_path("/s/deadbeefdeadbeefdeadbeef"),
            "/s/{id}"
        );
    }

    #[test]
    fn plain_segments_untouched() {
        assert_eq!(
            normalize_endpoint_path("/v1/processSession"),
            "/v1/processSession"
        );
        assert_eq!(
            normalize_endpoint_path("/backend-api/me"),
            "/backend-api/me"
        );
    }

    #[test]
    fn class_key_collapses_variants() {
        let a = endpoint_class_key(
            "x.com",
            "/conversation/11111111-2222-3333-4444-555555555555",
        );
        let b = endpoint_class_key(
            "x.com",
            "/conversation/99999999-8888-7777-6666-555555555555",
        );
        assert_eq!(a, b);
    }
}
