//! tracker 结账：LlmCall 发射 / Unknown 采样转换 / idle-flush checkpoint。
//! 原 observe.rs 拆分（36 号重构）。

use serde_json::json;

use crate::observe::events::{JsonlEvent, JsonlRecord};
use crate::observe::tracker::{Finished, FlowTracker};

/// finish 一条 tracker 并发射：LLM 调用 → SQLite LlmCall 双写 + 返回 JSONL 记录；
/// 非 LLM → A11 月度采样入库（不写 calls 表）。
/// RequestStart（同 flow 换请求）与 FlowEnd 共用（2026-12-05 修复：
/// 原先 RequestStart 直接覆盖旧 tracker，长连接上的 LLM 调用全部丢失）。
pub(crate) fn emit_llm_call(
    flow_id: u64,
    finished: Finished,
    flow_metas: &std::collections::HashMap<u64, (Option<u32>, Option<String>, String)>,
    store: &llm_inspector_trace_store::Store,
) -> Option<JsonlRecord<'static>> {
    match finished {
        Finished::Llm(boxed) => {
            let (rec, request_json, resp_json) = *boxed;
            if let JsonlEvent::LlmCall {
                provider,
                model,
                input_tokens,
                output_tokens,
                cache_read,
                cache_write,
                cache_read_in_input,
                stop_reason,
                parser_errors,
                content_preview,
                duration_ms,
                conversation_key,
                call_id,
            } = &rec.ev
            {
                let (pid, pname, dest) = flow_metas
                    .get(&flow_id)
                    .cloned()
                    .unwrap_or((None, None, String::new()));
                // source 派生（39 号）：网页流量由方言 emit 给（域名）；
                // 经典路径（官方 API）从进程路径派生应用名
                let source = pname
                    .as_deref()
                    .map(llm_inspector_trace_store::source_from_process)
                    .unwrap_or_default();
                store.send(llm_inspector_trace_store::StoreEvent::LlmCall {
                    flow: flow_id,
                    source,
                    call_id: call_id.clone(),
                    ts_ms: rec.ts_ms,
                    pid,
                    process_name: pname,
                    destination: dest,
                    provider: provider.clone(),
                    model: model.clone(),
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    cache_read: *cache_read,
                    cache_write: *cache_write,
                    cache_read_in_input: *cache_read_in_input,
                    stop_reason: stop_reason.clone(),
                    parser_errors: *parser_errors,
                    content_preview: content_preview.clone(),
                    duration_ms: *duration_ms,
                    conversation_key: conversation_key.clone(),
                    request_json,
                    response_json: resp_json,
                });
            }
            Some(rec)
        }
        Finished::Unknown {
            host,
            path,
            url,
            method,
            content_type,
            ts_ms,
            req_headers,
            req_body,
            req_decoded,
            resp_status,
            resp_headers,
            resp_body,
            resp_decoded,
        } => {
            let (pid, pname, _dest) = flow_metas
                .get(&flow_id)
                .cloned()
                .unwrap_or((None, None, String::new()));
            store.send(llm_inspector_trace_store::StoreEvent::UnknownSample {
                flow: flow_id,
                pid,
                process_name: pname,
                ts_ms,
                host,
                path,
                url,
                method,
                content_type,
                req_headers,
                req_body,
                req_decoded,
                resp_status,
                resp_headers,
                resp_body,
                resp_decoded,
            });
            None
        }
    }
}

/// ts_ms → "YYYY-MM"（UTC，civil-from-days 算法，无 chrono 依赖）。
fn month_str(ts_ms: u64) -> String {
    let days = (ts_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}")
}

/// 空闲冲刷（35 号修订 2026-12-05）：通道腿空闲≥3s 且较上次快照新增 ≥2KB
/// → **追加**一份快照样本（新文件，永不覆盖——用户裁定，演进史保留在
/// samples/ 文件序列里；最后一份即全集）。tracker 不删不消费：方言会话、
/// 累积器原样保留，后续 chunk 继续进同一 tracker。
/// 页面关掉时 FlowEnd 仍走 finish_and_take 正常最终结账。
pub(crate) fn checkpoint_idle_trackers(
    trackers: &mut std::collections::HashMap<(u64, u64), FlowTracker>,
    store: &llm_inspector_trace_store::Store,
    flow_metas: &std::collections::HashMap<u64, (Option<u32>, Option<String>, String)>,
) {
    const MIN_DELTA: usize = 2 * 1024;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let idle_keys: Vec<(u64, u64)> = trackers
        .iter()
        .filter(|(_, t)| {
            t.response_started
                && t.response_raw.len() > 200
                && now.saturating_sub(t.last_activity_ms) > 3000
        })
        .map(|(k, _)| *k)
        .collect();
    for k in idle_keys {
        if let Some(t) = trackers.get_mut(&k) {
            let raw_len = t.response_raw.len();
            if raw_len.saturating_sub(t.snapshot_bytes) < MIN_DELTA {
                continue; // 增量不足：不刷盘（防 idle 期反复写同量数据）
            }
            t.snapshot_bytes = raw_len;
            let finished = t.snapshot_unknown(now);
            if let Some(ev) = to_unknown_sample(finished, k.0, now, flow_metas) {
                store.send(ev);
            }
        }
    }
}

/// idle-flush 的 Finished → StoreEvent::UnknownSample 转换（35 号）。
/// 36 号空壳修复：Llm 形态（消费式结账的产物）不进快照路径——返回 None
/// 跳过（旧版在此返回全空字段样本，产出 `-31--00000000.json` 空壳）。
pub(crate) fn to_unknown_sample(
    finished: Finished,
    flow_id: u64,
    now: u64,
    flow_metas: &std::collections::HashMap<u64, (Option<u32>, Option<String>, String)>,
) -> Option<llm_inspector_trace_store::StoreEvent> {
    let Finished::Unknown {
        host,
        path,
        url,
        method,
        content_type,
        ts_ms: _,
        req_headers,
        req_body,
        req_decoded,
        resp_status,
        resp_headers,
        resp_body,
        resp_decoded,
    } = finished
    else {
        return None;
    };
    let (pid, pname, _dest) = flow_metas
        .get(&flow_id)
        .cloned()
        .unwrap_or((None, None, String::new()));
    Some(llm_inspector_trace_store::StoreEvent::UnknownSample {
        flow: flow_id,
        pid,
        process_name: pname,
        ts_ms: now,
        host,
        path,
        url,
        method,
        content_type,
        req_headers,
        req_body,
        req_decoded,
        resp_status,
        resp_headers,
        resp_body,
        resp_decoded,
    })
}
