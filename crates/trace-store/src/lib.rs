//! # trace-store
//!
//! 存储层（14 号）。要点（A04/A11/R09）：
//!
//! - `traces.sqlite` + `blobs/`（大 body 走 blob 文件，SQLite 存 blob_ref）
//! - **独立写线程 + 批量写入**；写入成功后才标记 `Completeness::Complete`；
//!   失败如实标 `StoreFailed` 并继续排空（不阻塞记录队列，不传导到转发）
//! - 第一版不做崩溃恢复体系
//! - 脱敏在本层**强制**：R09 清单再执行一遍（store 是最后一道防线）
//! - Unknown 月度样本：月份 + host + path 分类键、配额、截取范围

pub mod sampling;
pub mod schema;
pub mod store;

pub use sampling::unknown_sample_key;
pub use schema::init_db;
pub use store::{StoreConfig, UnknownPolicy};
pub use store::{CallDetail, CallRow, Query, Store, StoreEvent};
