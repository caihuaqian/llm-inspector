//! 观测事件类型 + JSONL 记录序列化（原 observe.rs 拆分，36 号重构）。

use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use llm_inspector_trace_model::{HttpObsEvent, ObsEvent};

/// 全量记录（用户裁定 2026-12-04：不脱敏，原样落盘——与 mitmproxy/Charles 同）。
/// 保留接口名供 export --redact 将来复用；当前为恒等函数。
pub fn sanitize_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers.to_vec()
}

/// 汇事件：流级 + HTTP 语义级共用一条通道与一份字节配额。
#[derive(Debug, Clone)]
pub enum SinkEvent {
    Flow(ObsEvent),
    Http(HttpObsEvent),
}

pub(crate) fn weight(ev: &SinkEvent) -> u32 {
    let bytes = match ev {
        SinkEvent::Flow(ObsEvent::Chunk { bytes, .. }) => bytes.len() as u32,
        SinkEvent::Flow(_) => 64,
        SinkEvent::Http(HttpObsEvent::RequestChunk { bytes, .. })
        | SinkEvent::Http(HttpObsEvent::ResponseChunk { bytes, .. }) => bytes.len() as u32,
        SinkEvent::Http(HttpObsEvent::WsFrame { payload, .. }) => payload.len() as u32,
        SinkEvent::Http(_) => 256,
    };
    bytes.max(1)
}

/// 观测事件汇：字节有界、满时等待（A02）。

#[derive(Serialize)]
pub(crate) struct JsonlRecord<'a> {
    pub(crate) ts_ms: u64,
    pub(crate) flow: u64,
    #[serde(flatten)]
    pub(crate) ev: JsonlEvent<'a>,
}

#[derive(Serialize)]
pub(crate) enum JsonlEvent<'a> {
    FlowStart {
        pid: Option<u32>,
        process: Option<&'a str>,
        destination: &'a str,
    },
    UpstreamConnected {
        connect_ms: u64,
    },
    Chunk {
        dir: &'static str,
        seq: u64,
        size: usize,
        /// 137 号：请求半关（c2s 空 chunk 收尾）才落，普通 chunk 不带
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fin: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
    },
    FlowEnd {
        end_reason: String,
        completeness: String,
    },
    RequestStart {
        method: &'a str,
        path: &'a str,
        scheme: &'a str,
        authority: &'a str,
        headers: &'a [(String, String)],
        req: u64,
    },
    RequestComplete {
        req: u64,
    },
    RequestAbort {
        req: u64,
        abort_source: &'a str,
    },
    ResponseStart {
        status: u16,
        headers: &'a [(String, String)],
        req: u64,
    },
    WsFrame {
        dir: &'static str,
        opcode: u8,
        seq: u64,
        size: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
    },
    LlmCall {
        provider: String,
        model: String,
        input_tokens: u64,
        output_tokens: u64,
        cache_read: u64,
        cache_write: u64,
        cache_read_in_input: bool,
        stop_reason: String,
        parser_errors: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        content_preview: Option<String>,
        duration_ms: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        conversation_key: Option<String>,
        /// 54 号：两段写匹配键（"{flow}:{req}"；一段路径为空）
        #[serde(skip_serializing_if = "String::is_empty")]
        call_id: String,
        /// 146 号 L3：流式延迟拆解、连接复用、线上字节与中断归因（空值不写 JSONL）
        #[serde(flatten)]
        metrics: llm_inspector_trace_store::CallMetrics,
    },
}

const PREVIEW_MAX: usize = 256;

fn preview(bytes: &[u8]) -> Option<String> {
    let head = &bytes[..bytes.len().min(PREVIEW_MAX)];
    if head.iter().any(|b| *b < 0x09) {
        return None; // 二进制内容不做预览
    }
    Some(String::from_utf8_lossy(head).into_owned())
}

pub(crate) fn to_record<'a>(ts: u64, ev: &'a SinkEvent) -> Option<JsonlRecord<'a>> {
    let (flow, ev) = match ev {
        SinkEvent::Flow(ObsEvent::FlowStart { flow }) => (
            flow.flow.0,
            JsonlEvent::FlowStart {
                pid: flow.pid,
                process: flow.process_name.as_deref(),
                destination: &flow.destination,
            },
        ),
        SinkEvent::Flow(ObsEvent::UpstreamConnected { flow, connect_ms }) => (
            flow.0,
            JsonlEvent::UpstreamConnected {
                connect_ms: *connect_ms,
            },
        ),
        SinkEvent::Flow(ObsEvent::Chunk {
            flow,
            dir,
            seq,
            bytes,
        }) => (
            flow.0,
            JsonlEvent::Chunk {
                dir: match dir {
                    llm_inspector_trace_model::Direction::ClientToServer => "c2s",
                    llm_inspector_trace_model::Direction::ServerToClient => "s2c",
                },
                seq: *seq,
                size: bytes.len(),
                fin: false,
                preview: preview(bytes),
            },
        ),
        SinkEvent::Flow(ObsEvent::FlowEnd { flow, record }) => (
            flow.0,
            JsonlEvent::FlowEnd {
                end_reason: format!("{:?}", record.end_reason),
                completeness: format!("{:?}", record.completeness),
            },
        ),
        SinkEvent::Http(HttpObsEvent::RequestStart {
            flow,
            req,
            method,
            path,
            headers,
            scheme,
            authority,
        }) => (
            flow.0,
            JsonlEvent::RequestStart {
                method,
                path,
                scheme,
                authority,
                headers,
                req: *req,
            },
        ),
        SinkEvent::Http(HttpObsEvent::ResponseStart {
            flow,
            req,
            status,
            headers,
        }) => (
            flow.0,
            JsonlEvent::ResponseStart {
                status: *status,
                headers,
                req: *req,
            },
        ),
        SinkEvent::Http(HttpObsEvent::RequestComplete { flow, req }) => {
            (flow.0, JsonlEvent::RequestComplete { req: *req })
        }
        SinkEvent::Http(HttpObsEvent::RequestAbort {
            flow,
            req,
            abort_source,
        }) => (
            flow.0,
            JsonlEvent::RequestAbort {
                req: *req,
                abort_source,
            },
        ),
        SinkEvent::Http(HttpObsEvent::RequestChunk {
            flow,
            req: _,
            seq,
            bytes,
            fin,
        }) => (
            flow.0,
            JsonlEvent::Chunk {
                dir: "c2s",
                seq: *seq,
                size: bytes.len(),
                fin: *fin,
                preview: preview(bytes),
            },
        ),
        SinkEvent::Http(HttpObsEvent::ResponseChunk {
            flow,
            req,
            seq,
            bytes,
        }) => (
            flow.0,
            JsonlEvent::Chunk {
                dir: "s2c",
                seq: *seq,
                size: bytes.len(),
                fin: false,
                preview: preview(bytes),
            },
        ),
        SinkEvent::Http(HttpObsEvent::WsFrame {
            flow,
            dir,
            opcode,
            seq,
            payload,
        }) => (
            flow.0,
            JsonlEvent::WsFrame {
                dir: match dir {
                    llm_inspector_trace_model::Direction::ClientToServer => "c2s",
                    llm_inspector_trace_model::Direction::ServerToClient => "s2c",
                },
                opcode: *opcode,
                seq: *seq,
                size: payload.len(),
                preview: preview(payload),
            },
        ),
    };
    Some(JsonlRecord {
        ts_ms: ts,
        flow,
        ev,
    })
}

// ---------- 单 flow 预算（契约 4：超出标 Truncated）----------
