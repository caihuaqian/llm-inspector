//! # trace-model
//!
//! 观测事件与统一 trace 模型的最小类型集（`docs/05-architecture-decision.md` 契约 2，
//! 经 2026-12-03 review A02/A04/A11 修订）。
//!
//! 依赖方向（无循环）：本 crate 是链路最下游的类型层，
//! **不依赖** capture-core / transport 等任何兄弟 crate——上游把元数据摊平成这里的纯数据。
//!
//! 关键语义：
//! - 完整性（A04）：**写入成功后才标记 `Complete`**；失败如实记录 `Incomplete`
//! - Usage（research/04）：五家 provider 归一化 + `cache_read_in_input` 口径标记
//! - 记录范围（A11）：已识别 LLM 调用全量；Unknown 走月度采样；非目标零记录

use bytes::Bytes;
use serde::{Deserialize, Serialize};

/// 观测流（一条 TCP 连接 = 一个 flow）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FlowId(pub u64);

/// 调用（一次 LLM API call；HTTP 按请求对、WS 按调用标识——A03）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CallId(pub u64);

/// 字节方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    ClientToServer,
    ServerToClient,
}

/// flow 结束原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndReason {
    Eof,
    ConnClosed,
    Error(String),
    Shutdown,
    /// 预算截断（解压上限 / 采样窗口等，契约 4/5）。
    Truncated,
}

/// 不完整原因（A04 修订：不再有丢失区间追踪——队列满时等待，见 A02）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IncompleteReason {
    /// 存储写入失败，如实标记（写线程继续排空，不阻塞队列）。
    StoreFailed,
    /// 语义解析失败（Raw 已保存，A05）。
    ParseFailed,
    /// 预算截断。
    Truncated,
}

/// 完整性判定（A04：写成功才 Complete）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Completeness {
    Complete,
    Incomplete { reason: IncompleteReason },
}

/// flow 终态记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowRecord {
    pub end_reason: EndReason,
    pub completeness: Completeness,
}

/// flow 元数据（纯数据：上游把 CapturedConnection 摊平到这里）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowMeta {
    pub flow: FlowId,
    /// None = 显式代理入口或归属获取失败（与 capture-core 契约一致，如实）。
    pub pid: Option<u32>,
    pub process_name: Option<String>,
    pub destination: String,
    pub scheme: String,
    pub alpn: Option<String>,
}

/// 归一化 usage（research/04 五家矩阵的统一落点）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    /// 口径标记：cached 计数是否已包含在 `input_tokens` 内。
    /// Anthropic/Bedrock = false（独立桶）；OpenAI/Gemini/DeepSeek = true（嵌在 prompt 里）。
    /// 没有它，cache 命中会被按全新 input 口径重复统计。
    pub cache_read_in_input: bool,
}

/// transport → observer 的流级事件（按字节有界队列，满时等待——A02）。
#[derive(Debug, Clone)]
pub enum ObsEvent {
    FlowStart {
        flow: FlowMeta,
    },
    /// L3：上游 TCP + 代理 + TLS + ALPN 握手完成耗时（毫秒，仅连接建立时发一次）。
    UpstreamConnected {
        flow: FlowId,
        connect_ms: u64,
    },
    Chunk {
        flow: FlowId,
        dir: Direction,
        /// 单调递增（每 flow × 方向独立计数）。
        seq: u64,
        bytes: Bytes,
    },
    FlowEnd {
        flow: FlowId,
        record: FlowRecord,
    },
}

/// HTTP 语义层观测事件（transport 解析 HTTP/WS 后发出）。
#[derive(Debug, Clone)]
pub enum HttpObsEvent {
    RequestStart {
        flow: FlowId,
        /// 连接内请求序号（keep-alive 复用下的归属键，与 flow 组成二元组）
        req: u64,
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        scheme: String,
        /// 请求的 authority（H2 腿来自 :authority 伪头；H1 腿为空，用 host 头）。
        /// 供观测侧还原真实目的地（环回腿的 TCP 目标是本机代理）。
        authority: String,
    },
    /// 请求体增量（137 号 H2）：请求方向的字节 + 半关信号。
    /// `fin`：请求体到此为止。chunk 可为空（纯 fin 事件）。
    RequestChunk {
        flow: FlowId,
        req: u64,
        seq: u64,
        bytes: Bytes,
        fin: bool,
    },
    ResponseStart {
        flow: FlowId,
        req: u64,
        status: u16,
        headers: Vec<(String, String)>,
    },
    ResponseChunk {
        flow: FlowId,
        req: u64,
        seq: u64,
        bytes: Bytes,
    },
    /// 请求-响应交换完成（响应体流结束；keep-alive 归属的结账信号）
    RequestComplete {
        flow: FlowId,
        req: u64,
    },
    /// L3：请求-响应流在终态前被中断结账（区分客户端取消 H2 RST_STREAM/断连 vs 上游断流故障）。
    RequestAbort {
        flow: FlowId,
        req: u64,
        abort_source: String,
    },
    WsFrame {
        flow: FlowId,
        dir: Direction,
        opcode: u8,
        seq: u64,
        payload: Bytes,
    },
}

/// 一次 LLM 调用的骨架（14 号工单完善请求/响应细节；第一版不过度抽象——§17）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmCall {
    pub id: CallId,
    /// unix epoch 毫秒。
    pub timestamp_ms: u64,
    pub provider: String,
    pub model: String,
    pub usage: Usage,
    /// 请求/响应细节与 Raw 引用：14 号落字段。
    pub flow: FlowId,
    pub completeness: Completeness,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_cache_accounting_flags() {
        // Anthropic：独立桶
        let anthropic = Usage {
            input_tokens: 100,
            cache_read_input_tokens: 900,
            cache_read_in_input: false,
            ..Default::default()
        };
        // OpenAI：cached 嵌在 prompt 里
        let openai = Usage {
            input_tokens: 1000,
            cache_read_input_tokens: 900,
            cache_read_in_input: true,
            ..Default::default()
        };
        // 两种口径下"真正按全新 input 计费的数量"应一致
        let fresh_a = anthropic.input_tokens;
        let fresh_o = openai.input_tokens - openai.cache_read_input_tokens;
        assert_eq!(fresh_a, fresh_o);
    }

    #[test]
    fn completeness_requires_successful_write() {
        let ok = FlowRecord {
            end_reason: EndReason::Eof,
            completeness: Completeness::Complete,
        };
        let store_failed = FlowRecord {
            end_reason: EndReason::Eof,
            completeness: Completeness::Incomplete {
                reason: IncompleteReason::StoreFailed,
            },
        };
        assert_ne!(ok.completeness, store_failed.completeness);
    }
}
