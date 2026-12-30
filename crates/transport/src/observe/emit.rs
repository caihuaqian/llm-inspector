//! tracker 结账：LlmCall 发射 / Unknown 采样转换 / idle-flush checkpoint。
//! 原 observe.rs 拆分（36 号重构）。

use serde_json::json;

use crate::observe::events::{JsonlEvent, JsonlRecord};
use crate::observe::tracker::{Finished, FlowTracker};

/// 一条调用的归属：(pid, 进程名, 目标)
pub(crate) type Meta = (Option<u32>, Option<String>, String);

/// 两段写·第一段：映射结果 → Pending 行事件（HTTP 的 ResponseStart 与 WS 的
/// response.create 共用）。`mapped` 为空（方言/解析不了）时降级：链值用会话键，
/// 内容只有请求原文。
#[allow(clippy::too_many_arguments)]
pub(crate) fn call_start_event(
    flow: u64,
    runtime_key: String,
    provider: &str,
    model: String,
    ts_start: u64,
    mapped: Option<&llm_inspector_llm_protocol::canonical::MappedRequest>,
    request_json: Option<&str>,
    session_key: &str,
    meta: &Meta,
) -> llm_inspector_trace_store::StoreEvent {
    use llm_inspector_trace_store::StoreEvent;
    let (pid, pname, dest) = meta.clone();
    let source = pname
        .as_deref()
        .map(llm_inspector_trace_store::source_from_process)
        .unwrap_or_default();
    StoreEvent::CallStart {
        flow,
        source,
        provider: provider.to_string(),
        runtime_key,
        model,
        ts_start,
        pid,
        process_name: pname,
        destination: dest,
        is_stateful_turn: false,
        parent_response_ref: mapped.and_then(|m| m.parent_response_ref.clone()),
        session_ref: mapped.and_then(|m| m.session_ref.clone()),
        chain_id: mapped
            .map(|m| m.chain_id.clone())
            .unwrap_or_else(|| session_key.to_string()),
        mount_candidates: mapped
            .map(|m| m.mount_candidates.clone())
            .unwrap_or_default(),
        content_ids: match mapped {
            Some(m) => m.content_ids.clone(),
            None => vec![request_json.unwrap_or_default().to_string()],
        },
        chain_m1: mapped.map(|m| m.chain_m1.clone()).unwrap_or_default(),
        head_json: mapped
            .map(|m| serde_json::to_string(&m.head).unwrap_or_default())
            .unwrap_or_default(),
    }
}

/// LlmCall 记录 → 存储事件（HTTP 结账与 WS 轮次共用）。引用由调用方给：
/// HTTP 路径从请求/响应 JSON 里提取，WS 轮次在开轮时就记下了。
pub(crate) fn llm_call_event(
    flow: u64,
    rec: &JsonlRecord<'_>,
    parent_response_ref: Option<String>,
    response_ref: Option<String>,
    session_ref: Option<String>,
    response_json: Option<String>,
    meta: &Meta,
) -> llm_inspector_trace_store::StoreEvent {
    use llm_inspector_trace_store::StoreEvent;
    let JsonlEvent::LlmCall {
        provider,
        model,
        input_tokens,
        output_tokens,
        cache_read,
        cache_write,
        cache_read_in_input,
        stop_reason,
        parser_errors,
        content_preview: _,
        duration_ms,
        conversation_key: _,
        call_id,
        metrics,
    } = &rec.ev
    else {
        // 调用方只会在 LlmCall 记录上调用；其它记录没有对应的存储事件
        return StoreEvent::SessionEnd {
            runtime_keys: Vec::new(),
            ts_end: rec.ts_ms,
        };
    };
    let (pid, pname, dest) = meta.clone();
    // source 派生（39 号）：网页流量由方言 emit 给（域名）；
    // 经典路径（官方 API）从进程路径派生应用名
    let source = pname
        .as_deref()
        .map(llm_inspector_trace_store::source_from_process)
        .unwrap_or_default();
    StoreEvent::LlmCall {
        flow,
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
        duration_ms: *duration_ms,
        // 54 号：两段路径请求 blob 已在第一段持久，不重写
        request_json: None,
        response_json,
        parent_response_ref,
        response_ref,
        session_ref,
        metrics: metrics.clone(),
    }
}

/// finish 一条 tracker 并发射：LLM 调用 → SQLite LlmCall 双写 + 返回 JSONL 记录；
/// 非 LLM → A11 月度采样入库（不写 calls 表）。
/// RequestStart（同 flow 换请求）与 FlowEnd 共用（2026-12-05 修复：
/// 原先 RequestStart 直接覆盖旧 tracker，长连接上的 LLM 调用全部丢失）。
pub(crate) fn emit_llm_call(
    flow_id: u64,
    finished: Finished,
    meta: Meta,
    store: &llm_inspector_trace_store::remote::StoreEndpoint,
) -> Option<JsonlRecord<'static>> {
    match finished {
        Finished::Llm(boxed) => {
            let (rec, request_json, resp_json) = *boxed;
            let provider = match &rec.ev {
                JsonlEvent::LlmCall { provider, .. } => provider.clone(),
                _ => String::new(),
            };
            let refs = request_json
                .as_deref()
                .map(|j| llm_inspector_llm_protocol::extract_request_refs(&provider, j))
                .unwrap_or_default();
            let response_ref = resp_json
                .as_deref()
                .and_then(|j| llm_inspector_llm_protocol::extract_response_ref(&provider, j));
            store.send(llm_call_event(
                flow_id,
                &rec,
                refs.parent_response_ref,
                response_ref,
                refs.session_ref,
                resp_json,
                &meta,
            ));
            Some(rec)
        }
        Finished::Generic {
            host,
            path,
            method,
            ts_ms,
            model,
            req_body,
            req_decoded,
            resp_body,
            resp_decoded,
        } => {
            let (pid, pname, _dest) = meta;
            store.send(llm_inspector_trace_store::StoreEvent::GenericCall {
                flow: flow_id,
                ts_ms,
                pid,
                process_name: pname,
                host,
                path,
                method,
                model,
                req_body,
                req_decoded,
                resp_body,
                resp_decoded,
            });
            None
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
            let (pid, pname, _dest) = meta;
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
    store: &llm_inspector_trace_store::remote::StoreEndpoint,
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
    let (pid, pname, _dest) =
        flow_metas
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
