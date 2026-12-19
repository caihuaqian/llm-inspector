//! # transport
//!
//! HTTP 传输层（10-12 号工单实现）。核心红线（Plan.md §12 + A02/A11 修订）：
//!
//! - 转发路径**永不完整缓冲**：请求/响应逐 chunk 流过
//! - 记录路径**入队前过滤**（A11）：已识别 LLM 调用全量 / Unknown 月度采样 / 非目标零记录
//! - 记录队列按字节有界、可配置（默认 64MB），满时**等待**（背压），不丢 chunk（A02）
//! - 解析失败/存储失败不阻塞转发（A05/A04：写线程持续排空）
//! - H1/H2 双侧由 hyper 处理（四组合已实测，research/03）
//! - SSE 只透字节，framing 在 llm-protocol；WS 升级后只搬字节（109 号），
//!   旁路的只读切分器把完整消息记成 `WsFrame`（permessage-deflate 记明文）
//!
//! ## 产品边界（2026-12-04 裁定）
//!
//! **数据入口只有 OS 交给 LIS 一条路**（capture 后端 → CapturedConnection → 管道）。
//! 本 crate 不监听任何端口、不对外提供代理/反代服务；显式代理形态曾是
//! Phase 1 研发车辆，已退役（git 历史可查）。[`forward`] 是入口无关的转发基座。

pub mod entry;
pub mod forward;
pub mod mitm_bypass;
pub mod observe;
pub mod routing;
mod socks5;
pub mod upstream_conn;
pub mod ws;
