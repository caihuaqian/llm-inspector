//! v4 方言转发器（39 号）：观察者 ↔ 引擎 ↔ 两段写的桥。
//!
//! 职责：
//! - 事件路由：HTTP 生命周期事件 → conversationKey 解析 → V4Engine.dispatch
//! - emit 消费：call_start/call_end/error → StoreEvent（两段写）
//! - conv 生命周期：onTick 节流派发 + 超时回收（SessionEnd + drop）
//!
//! ts 用观察者处理时刻（v1 简化；评审②的 tee 侧时刻待 HttpObsEvent 加 ts 后切换）。

use std::collections::HashMap;

use llm_inspector_dialect_js::v4::{JsEvent, V4Engine};
use llm_inspector_trace_store::{Store, StoreEvent};

/// 一个已装载的 v4 方言（meta + 它的专属引擎实例）。
pub struct V4Dialect {
    pub meta: llm_inspector_dialect_js::DialectMeta,
    pub engine: V4Engine,
}

/// 转发器：观察者循环在各个事件点调用。
pub struct V4Dispatcher {
    dialects: Vec<V4Dialect>,
    /// conv → 最后事件时刻（超时回收判据；flow 降级键也在此）
    conv_last: HashMap<String, u64>,
    /// conv → error 计数（随下一条 CallEnd 落库）
    conv_errors: HashMap<String, u32>,
    /// 上次 onTick 派发时刻（1s 节流）
    last_tick_sent: u64,
}

/// conv 超时（无事件即回收）
const CONV_IDLE_MS: u64 = 10 * 60 * 1000;
/// onTick 派发周期
const TICK_PERIOD_MS: u64 = 1000;

impl V4Dispatcher {
    pub fn new(dialects: Vec<V4Dialect>) -> Self {
        Self {
            dialects,
            conv_last: Default::default(),
            conv_errors: Default::default(),
            last_tick_sent: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.dialects.is_empty()
    }

    /// meta 匹配（委托 dialect-js 的规则判断）。
    pub fn matches(&self, host: &str, path: &str, method: &str) -> Option<usize> {
        for (i, d) in self.dialects.iter().enumerate() {
            if llm_inspector_dialect_js::meta_matches(&d.meta, host, path, method, b"") {
                return Some(i);
            }
        }
        None
    }

    /// conversationKey 解析（公开给观察者在 RequestStart 时算路由）。
    pub fn route_key(&self, idx: usize, flow: u64, url: &str) -> String {
        self.conv_key(idx, flow, url)
    }

    /// conversationKey 解析（39 号 §5.1：声明式，降级 flow）。
    fn conv_key(&self, idx: usize, flow: u64, url: &str) -> String {
        let decl = self.dialects[idx]
            .meta
            .conversation_key
            .as_deref()
            .unwrap_or("flow");
        if let Some(name) = decl.strip_prefix("query:") {
            if let Some(v) = url_query_param(url, name) {
                return v;
            }
        }
        flow.to_string() // "flow" 或提取失败降级
    }

    fn touch(&mut self, conv: &str, now: u64) {
        self.conv_last.insert(conv.to_string(), now);
    }

    /// ResponseStart：请求体已齐，派 onRequest。
    pub fn on_request(
        &mut self,
        idx: usize,
        flow: u64,
        url: &str,
        method: &str,
        body: &str,
        now: u64,
    ) {
        let conv = self.conv_key(idx, flow, url);
        self.touch(&conv, now);
        self.dialects[idx].engine.dispatch(
            &conv,
            JsEvent::Request {
                ts: now,
                flow,
                method: method.to_string(),
                url: url.to_string(),
                body: body.to_string(),
            },
        );
    }

    /// ResponseChunk（宿主已 gunzip）。
    pub fn on_chunk(&mut self, idx: usize, flow: u64, url_hint: &Option<String>, chunk: &str, now: u64) {
        // conv 由 flow 反查：flow 降级键直接命中；query 键的流需要 url——
        // 调用方传 ResponseStart 时记下的 url（简化：观察者在 tracker 里存 v4 conv）
        let _ = url_hint;
        let _ = (idx, flow, chunk, now);
        unreachable!("观察者应直接用 tracker.v4_conv 调 dispatch_chunk")
    }

    /// FlowEnd。
    pub fn flow_close(&mut self, conv: &str, flow: u64, now: u64) {
        self.touch(conv, now);
        for d in &self.dialects {
            d.engine.dispatch(conv, JsEvent::FlowClose { ts: now, flow });
        }
    }

    /// 观察者 flush tick：onTick 节流派发 + conv 超时回收 + emit 消费。
    pub fn on_tick(&mut self, now: u64, store: &Store) {
        if now.saturating_sub(self.last_tick_sent) >= TICK_PERIOD_MS {
            self.last_tick_sent = now;
            for conv in self.conv_last.keys() {
                for d in &self.dialects {
                    d.engine.dispatch(conv, JsEvent::Tick { ts: now });
                }
            }
        }
        // 超时回收：SessionEnd + drop
        let expired: Vec<String> = self
            .conv_last
            .iter()
            .filter(|(_, t)| now.saturating_sub(**t) > CONV_IDLE_MS)
            .map(|(k, _)| k.clone())
            .collect();
        for conv in expired {
            for d in &self.dialects {
                d.engine.dispatch(&conv, JsEvent::SessionEnd { ts: now });
                d.engine.drop_session(&conv);
            }
            // 39 号 §5.3 兜底：悬空 Pending 标 interrupted + session 关闭
            store.send(llm_inspector_trace_store::StoreEvent::SessionEnd {
                session_key: format!("web:{conv}"),
                ts_end: now,
            });
            self.conv_last.remove(&conv);
        }
        self.poll_emits(store);
    }

    /// 事件直接派发（观察者持有 conv 键时用，绕过反查）。
    pub fn dispatch(&mut self, idx: usize, conv: &str, ev: JsEvent) {
        self.touch(conv, now_ms());
        self.dialects[idx].engine.dispatch(conv, ev);
    }

    /// 消费引擎推送 → StoreEvent 两段写（39 号 §5.2 契约校验在此）。
    pub fn poll_emits(&mut self, store: &Store) {
        // 先收齐（避免 &self.dialects 与 &mut self.conv_errors 的借用冲突）
        let mut batch: Vec<(llm_inspector_dialect_js::DialectMeta, llm_inspector_dialect_js::v4::EmittedCall)> = Vec::new();
        for d in &self.dialects {
            while let Some(call) = d.engine.try_recv_emit() {
                batch.push((d.meta.clone(), call));
            }
        }
        for (meta, call) in batch {
            self.consume_emit(&meta, &call, store);
        }
    }

    fn consume_emit(&mut self, meta: &llm_inspector_dialect_js::DialectMeta, call: &llm_inspector_dialect_js::v4::EmittedCall, store: &Store) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&call.json) else {
            tracing::warn!(dialect = %meta.id, "emit 非 JSON，丢弃");
            return;
        };
        let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match ty {
            "call_start" => {
                let (Some(request), Some(ts_start)) = (
                    v.get("request").and_then(|x| x.as_str()),
                    v.get("tsStart").and_then(|x| x.as_u64()),
                ) else {
                    tracing::warn!(dialect = %meta.id, "call_start 缺必填（request/tsStart），丢弃");
                    return;
                };
                let session = v.get("session").and_then(|x| x.as_str()).unwrap_or(&call.conv);
                store.send(StoreEvent::CallStart {
                    flow: v.get("flowId").and_then(|x| x.as_u64()).unwrap_or(0),
                    session_key: format!("web:{session}"),
                    call_id: v.get("callId").and_then(|x| x.as_str()).unwrap_or("c0").to_string(),
                    source: v
                        .get("source")
                        .and_then(|x| x.as_str())
                        .or(meta.source.as_deref())
                        .unwrap_or("")
                        .to_string(),
                    provider: meta.provider.clone(),
                    model: v.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    request: request.to_string(),
                    ts_start,
                });
            }
            "call_end" => {
                let Some(response) = v.get("response").and_then(|x| x.as_str()) else {
                    tracing::warn!(dialect = %meta.id, "call_end 缺 response，丢弃");
                    return;
                };
                let session = v.get("session").and_then(|x| x.as_str()).unwrap_or(&call.conv);
                let errors = self.conv_errors.remove(&call.conv).unwrap_or(0);
                store.send(StoreEvent::CallEnd {
                    session_key: format!("web:{session}"),
                    call_id: v.get("callId").and_then(|x| x.as_str()).unwrap_or("c0").to_string(),
                    response: response.to_string(),
                    ts_end: v.get("tsEnd").and_then(|x| x.as_u64()).unwrap_or(0),
                    stop_reason: v.get("stopReason").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    parser_errors: errors,
                    input_tokens: v.get("usage").and_then(|u| u.get("inputTokens")).and_then(|x| x.as_u64()).unwrap_or(0),
                    output_tokens: v.get("usage").and_then(|u| u.get("outputTokens")).and_then(|x| x.as_u64()).unwrap_or(0),
                });
            }
            "error" => {
                *self.conv_errors.entry(call.conv.clone()).or_insert(0) += 1;
            }
            other => tracing::warn!(dialect = %meta.id, r#type = other, "emit 类型不在白名单，丢弃"),
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// URL query 参数提取（极简：不做百分号解码——会话键实测为安全字符集）。
fn url_query_param(url: &str, name: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    for kv in q.split('&') {
        let (k, v) = kv.split_once('=')?;
        if k == name {
            return Some(v.to_string());
        }
    }
    None
}
