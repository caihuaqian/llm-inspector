//! 71 号：活流简报——观察者写快照槽，capture-macos 的状态线程读它落盘
//!（前端「流观测」页）。从 observe/mod.rs 挪出来只是为了让主循环文件回到行数红线内。

use super::tracker::FlowTracker;

/// 71 号：活流简报（已接管、未结束的流——前端「流观测」页）
#[derive(Clone, Debug)]
pub struct FlowBrief {
    pub flow: u64,
    pub req: u64,
    pub pid: Option<u32>,
    pub process: Option<String>,
    pub dest: String,
    /// "request"（等请求体）| "response"（响应进行中）
    pub phase: &'static str,
    pub req_bytes: usize,
    pub resp_bytes: usize,
    pub start_ms: u64,
}

/// 71 号：活流快照槽（observer 写，capture-macos 的状态线程读）。
/// (真实总数, 最新 ≤200 条)——总数不截断：堆积规模是 70 号 S1 的关键证据
pub type FlowStatusSlot = std::sync::Arc<std::sync::Mutex<(usize, Vec<FlowBrief>)>>;

/// 71 号：从 trackers × flow_metas 重建活流快照（列表封顶 200 条最新，
/// 总数如实——千流压力下显示层不爆炸、堆积程度不被藏住）
pub(crate) fn refresh_flow_status(
    slot: &FlowStatusSlot,
    trackers: &std::collections::HashMap<(u64, u64), FlowTracker>,
    flow_metas: &std::collections::HashMap<u64, (Option<u32>, Option<String>, String)>,
) {
    let total = trackers.len();
    let mut briefs: Vec<FlowBrief> = trackers
        .iter()
        .map(|((flow, req), t)| {
            let (pid, pname, _dest) =
                flow_metas
                    .get(flow)
                    .cloned()
                    .unwrap_or((None, None, String::new()));
            FlowBrief {
                flow: *flow,
                req: *req,
                pid,
                process: pname,
                dest: t.host.clone(),
                phase: if t.response_started {
                    "response"
                } else {
                    "request"
                },
                req_bytes: t.request_body.len(),
                resp_bytes: t.response_raw.len(),
                start_ms: t.start_ms,
            }
        })
        .collect();
    briefs.sort_by_key(|b| std::cmp::Reverse(b.start_ms));
    briefs.truncate(200);
    if let Ok(mut g) = slot.lock() {
        *g = (total, briefs);
    }
}
