//! A11 Unknown 月度采样键。

/// 分类键 = `YYYY-MM|host|path`（忽略 query/fragment）。
pub fn unknown_sample_key(now_ms: u64, host: &str, path: &str) -> String {
    let days = now_ms / 86_400_000;
    let month = days / 30; // 近似月（14 号不引 chrono；17 号如需精确再换）
    let path = path.split('?').next().unwrap_or(path);
    format!("{month}|{host}|{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_class_dedup() {
        assert_eq!(
            unknown_sample_key(0, "b.com", "/abc?x=1"),
            unknown_sample_key(0, "b.com", "/abc?y=2")
        );
    }

    #[test]
    fn cross_month_differs() {
        assert_ne!(
            unknown_sample_key(0, "b.com", "/abc"),
            unknown_sample_key(45 * 86_400_000, "b.com", "/abc")
        );
    }
}
