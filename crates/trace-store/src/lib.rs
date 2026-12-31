//! # trace-store
//!
//! 存储层（14 号）。要点（A04/A11/R09）：
//!
//! - `traces.sqlite` + `blobs/`（大 body 走 blob 文件，SQLite 存 blob_ref）
//! - **独立写线程 + 批量写入**；写入成功后才标记 `Completeness::Complete`；
//!   失败如实标 `StoreFailed` 并继续排空（不阻塞记录队列，不传导到转发）
//! - 第一版不做崩溃恢复体系
//! - 脱敏在本层**强制**：R09 清单再执行一遍（store 是最后一道防线）
//! - Unknown 采样（A11 修订 2026-12-05）：键 = host + 归一化路径
//!   （去 query、ID 段 → `{id}`），每类滚动保留最近 5 条（无月窗）

pub mod remote;
pub mod sampling;
pub mod schema;
pub mod store;

pub use sampling::{endpoint_class_key, normalize_endpoint_path};

/// source 值派生（39 号）：进程路径 → 应用名。
/// 规则：路径含 `.app/` → 取**最外层** .app 包名（"Microsoft Edge"）——
/// 须用 find 而非 rfind：macOS 的 helper 可执行嵌套在内层 ".app" 包里
/// （…/Microsoft Edge.app/…/Microsoft Edge Helper (Aperitif).app/…），
/// rfind 会错取内层；否则取可执行文件名（"codex"/"agy"）。
pub fn source_from_process(path: &str) -> String {
    if let Some(i) = path.find(".app/") {
        let head = &path[..i];
        return head
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(head)
            .to_string();
    }
    path.rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string()
}
pub use schema::init_db;
pub use store::{
    AnalyticsFacets, CacheDiff, CallDetail, CallFilter, CallMetrics, CallRow, DeltaCounts,
    HeavyBlob, ModelSummary, ProcessFacet, Query, SequenceBlock, SliceAnatomy, SliceAnatomyReq,
    Store, StoreEvent, TopologyNode, TypeByteStat,
};
pub use store::{SamplesCfg, StoreConfig, UnknownPolicy};
