//! # export
//!
//! 导出层（14 号）：JSON / JSONL 两种格式。
//! 全量导出（用户裁定 2026-12-04：不脱敏）；`--redact` 可选脱敏将来实现。

use anyhow::Result;
use llm_inspector_trace_store::{CallRow, Query};
use std::path::Path;

/// 导出格式。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Format {
    Json,
    Jsonl,
}

/// 导出最近 N 条调用到文件。
pub fn export(db_path: &Path, format: Format, output: &Path, limit: i64) -> Result<usize> {
    let query = Query::open(db_path)?;
    let calls = query.list_calls(limit)?;

    let json_calls: Vec<String> = calls
        .iter()
        .map(|c| serde_json::to_string(c).unwrap_or_default())
        .collect();

    let content = match format {
        Format::Json => serde_json::to_string_pretty(&json_calls)?,
        Format::Jsonl => json_calls.join("\n") + "\n",
    };
    std::fs::write(output, content)?;
    Ok(calls.len())
}
