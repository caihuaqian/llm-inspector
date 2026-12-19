//! 写入侧事件（Observer → Store 的接口）。100 号起含协议级引用字段
//! （`parent_response_ref` / `session_ref` / `response_ref`），由 `mount.rs` 消费。

use super::SamplesCfg;

/// 写入侧事件（Observer → Store 的接口）。
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
pub enum StoreEvent {
    /// v4 两段写·第一段（方言 emit call_start）：request 确切即落 Pending 行
    CallStart {
        flow: u64,
        chain_id: String,
        mount_candidates: Vec<String>,
        /// v6：全量 contentId 列表（Writer 找到挂载点后截断再存 delta 列）
        content_ids: Vec<String>,
        chain_m1: String,
        /// v6：request_head_json 序列化
        head_json: String,
        /// 两段写配对唯一键（rt:<boot>:f<flow>:r<req>）
        runtime_key: String,
        source: String,
        provider: String,
        model: String,
        ts_start: u64,
        pid: Option<u32>,
        process_name: Option<String>,
        destination: String,
        /// 100 号：请求携带的上一轮响应 id（写库时反查父行填 prev_id，不落列）
        parent_response_ref: Option<String>,
        /// 100 号：外部会话标识（落 session_ref 列）
        session_ref: Option<String>,
        /// 100 号：无全量历史的有状态单轮（方言）——按"同会话最近一行"挂载
        is_stateful_turn: bool,
    },
    /// v4 两段写·第二段（方言 emit call_end）：UPDATE 补齐 → Complete
    CallEnd {
        /// 与 CallStart.runtime_key 相同
        call_id: String,
        response: String,
        /// 100 号：本次响应的标识（落 response_ref 列）
        response_ref: Option<String>,
        /// 响应侧才拿到的外部会话标识（如新对话第 1 轮）：仅在原列为空时回填
        session_ref: Option<String>,
        ts_end: u64,
        stop_reason: String,
        parser_errors: u32,
        input_tokens: u64,
        output_tokens: u64,
    },
    /// 100 号：会话回收——这些 runtime_key 仍未结案 → 标 interrupted
    SessionEnd {
        runtime_keys: Vec<String>,
        ts_end: u64,
    },
    /// 一次完整的 LLM 调用（经典路径：一次 INSERT 终审；FlowTracker finish 后发出）
    LlmCall {
        flow: u64,
        source: String,
        /// 54 号：两段写匹配键（经典路径 "{flow}:{req}"；无 Pending 行时回退 INSERT）
        call_id: String,
        ts_ms: u64,
        pid: Option<u32>,
        process_name: Option<String>,
        destination: String,
        provider: String,
        model: String,
        input_tokens: u64,
        output_tokens: u64,
        cache_read: u64,
        cache_write: u64,
        cache_read_in_input: bool,
        stop_reason: String,
        parser_errors: u32,
        duration_ms: u64,
        /// 序列化的请求 JSON（原样落盘——20 号裁定）
        request_json: Option<String>,
        /// 序列化的响应快照 JSON
        response_json: Option<String>,
        /// 100 号：协议级引用（语义同 CallStart / CallEnd）
        parent_response_ref: Option<String>,
        response_ref: Option<String>,
        session_ref: Option<String>,
    },
    /// 69 号：不认识的 LLM 请求——薄行进 generic_calls（不进 calls、
    /// 不参与用量统计）+ 双向原始体落内容寻址 blob
    GenericCall {
        flow: u64,
        ts_ms: u64,
        pid: Option<u32>,
        process_name: Option<String>,
        host: String,
        path: String,
        method: String,
        model: String,
        req_body: Vec<u8>,
        req_decoded: Option<Vec<u8>>,
        resp_body: Vec<u8>,
        resp_decoded: Option<Vec<u8>>,
    },
    /// Unknown 流量样本（A11 采样 / full 开发态共用；写入器按策略分流）
    /// 48 号：运行时更新采样策略（未知流量三档 / 脱敏 / host 收窄）。
    /// 写线程在事件边界应用——同一请求的样本一次性写入，不存在半份样本。
    SetSamplesCfg(Box<SamplesCfg>),
    UnknownSample {
        flow: u64,
        pid: Option<u32>,
        process_name: Option<String>,
        ts_ms: u64,
        host: String,
        path: String,
        url: String,
        method: String,
        content_type: Option<String>,
        req_headers: Vec<(String, String)>,
        req_body: Vec<u8>,
        req_decoded: Option<Vec<u8>>,
        resp_status: Option<u16>,
        resp_headers: Vec<(String, String)>,
        resp_body: Vec<u8>,
        resp_decoded: Option<Vec<u8>>,
    },
}
