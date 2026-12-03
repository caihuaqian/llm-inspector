//! # trace-store
//!
//! 存储层（14 号工单实现）。要点（A04/A11/R09）：
//!
//! - `traces.sqlite` + `blobs/`（大 body 走 blob 文件，SQLite 存 blob_ref）
//! - **独立写线程 + 批量写入**；写入成功才标记 `Completeness::Complete`；
//!   失败如实标 `StoreFailed` 并继续排空（不阻塞记录队列，不传导到转发）
//! - 第一版不做崩溃恢复体系
//! - 脱敏在本层**强制**：Authorization / Proxy-Authorization / x-api-key / api-key /
//!   Cookie 认证凭据，大小写不敏感、重复 Header 全处理，覆盖 blobs/SQLite/导出/日志
//! - Unknown 月度样本：月份 + host + path 分类键、配额、截取范围（复用同一存储）
