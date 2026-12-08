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
    /// 源码指纹（48 号热重载判据：同 id 且指纹不变 → 复用引擎，在途会话不换 JS）
    pub source_hash: u64,
    /// 引擎代数（会话绑定校验：conv 绑定 (id, engine_gen)，代数不匹配 → 路由退休引擎）
    pub engine_gen: u64,
}

impl V4Dialect {
    /// 装配并启动引擎（engine_gen 初始 0——reload 时由 dispatcher 递增）。
    pub fn start(meta: llm_inspector_dialect_js::DialectMeta, source: &str) -> anyhow::Result<Self> {
        Ok(Self {
            engine: V4Engine::start(source)?,
            source_hash: source_hash(source),
            meta,
            engine_gen: 0,
        })
    }
}

fn source_hash(source: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut h);
    h.finish()
}

/// 48 号：观察者与热重载线程共享的转发器句柄。
pub type SharedV4 = std::sync::Arc<std::sync::RwLock<V4Dispatcher>>;

/// 转发器：观察者循环在各个事件点调用。
pub struct V4Dispatcher {
    dialects: Vec<V4Dialect>,
    /// 退休引擎（48 号热重载：源变更/禁用的方言留在retired 直到其会话收尾）
    retired: Vec<V4Dialect>,
    /// conv →（方言 id, 引擎代）——重载后老会话继续打到老引擎（不中途换 JS）
    conv_binding: HashMap<String, (String, u64)>,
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
            retired: Vec::new(),
            conv_binding: Default::default(),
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

    /// conv 绑定到的引擎（48 号）：绑定 (id,engine_gen) 命中退休引擎 → 老会话继续
    /// 用老版本 JS；无绑定/绑定即当前 → 当前方言（并补记绑定）。
    fn bind_engine(&mut self, idx: usize, conv: &str) -> V4Engine {
        let cur = &self.dialects[idx];
        let cur_id = cur.meta.id.clone();
        let cur_gen = cur.engine_gen;
        if let Some((bid, bgen)) = self.conv_binding.get(conv).cloned() {
            if bid == cur_id && bgen != cur_gen {
                if let Some(old) = self
                    .retired
                    .iter()
                    .find(|d| d.meta.id == bid && d.engine_gen == bgen)
                {
                    return old.engine.clone();
                }
            }
            if bid == cur_id && bgen == cur_gen {
                return cur.engine.clone();
            }
            // 绑定到别的方言（理论不可达——观察者每 tracker 固定 idx）：按当前走
        }
        self.conv_binding.insert(conv.to_string(), (cur_id, cur_gen));
        cur.engine.clone()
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
        let engine = self.bind_engine(idx, &conv);
        engine.dispatch(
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
        for d in self.dialects.iter().chain(self.retired.iter()) {
            d.engine.dispatch(conv, JsEvent::FlowClose { ts: now, flow });
        }
    }

    /// 观察者 flush tick：onTick 节流派发 + conv 超时回收 + emit 消费。
    pub fn on_tick(&mut self, now: u64, store: &Store) {
        if now.saturating_sub(self.last_tick_sent) >= TICK_PERIOD_MS {
            self.last_tick_sent = now;
            let engines: Vec<V4Engine> = self
                .dialects
                .iter()
                .chain(self.retired.iter())
                .map(|d| d.engine.clone())
                .collect();
            for conv in self.conv_last.keys() {
                for e in &engines {
                    e.dispatch(conv, JsEvent::Tick { ts: now });
                }
            }
        }
        // 超时回收：SessionEnd + drop（含退休引擎；绑定一并清理）
        let expired: Vec<String> = self
            .conv_last
            .iter()
            .filter(|(_, t)| now.saturating_sub(**t) > CONV_IDLE_MS)
            .map(|(k, _)| k.clone())
            .collect();
        for conv in expired {
            for d in self.dialects.iter().chain(self.retired.iter()) {
                d.engine.dispatch(&conv, JsEvent::SessionEnd { ts: now });
                d.engine.drop_session(&conv);
            }
            // 39 号 §5.3 兜底：悬空 Pending 标 interrupted + session 关闭
            store.send(llm_inspector_trace_store::StoreEvent::SessionEnd {
                session_key: format!("web:{conv}"),
                ts_end: now,
            });
            self.conv_last.remove(&conv);
            self.conv_binding.remove(&conv);
        }
        self.gc_retired();
        self.poll_emits(store);
    }

    /// 48 号热重载：替换方言集。复用规则——同 id 且源指纹不变 → 复用旧引擎
    /// （在途会话不换 JS）；源变更/新增 → 新引擎代数 +1；消失 → 退休收尾。
    /// 返回 (存活方言数, 退休引擎数)。
    pub fn reload(&mut self, fresh: Vec<V4Dialect>) -> (usize, usize) {
        self.reload_with_force(fresh, &[])
    }

    /// 带强制重载名单（48 号：前端「重新加载」按 token 触发——同源也换引擎）。
    pub fn reload_with_force(&mut self, fresh: Vec<V4Dialect>, force_ids: &[String]) -> (usize, usize) {
        let mut next: Vec<V4Dialect> = Vec::with_capacity(fresh.len());
        let mut retired_now: Vec<V4Dialect> = Vec::new();
        for mut nd in fresh {
            match self.dialects.iter().position(|d| d.meta.id == nd.meta.id) {
                Some(i) => {
                    let old = self.dialects.remove(i); // 两种分支都不留原位
                    if old.source_hash == nd.source_hash && !force_ids.contains(&old.meta.id) {
                        nd.engine_gen = old.engine_gen;
                        nd.engine = old.engine.clone(); // 复用（新引擎线程随句柄退出）
                    } else {
                        // 同 id 换源：新引擎代数 = 该 id 历史最大代 +1
                        let max_gen = self
                            .retired
                            .iter()
                            .filter(|d| d.meta.id == nd.meta.id)
                            .map(|d| d.engine_gen)
                            .max()
                            .unwrap_or(0);
                        nd.engine_gen = max_gen + 1;
                        retired_now.push(old);
                    }
                    next.push(nd);
                }
                None => next.push(nd), // 新增（engine_gen 0 起点）
            }
        }
        // fresh 里没有的现存方言 → 退休（禁用/删除：在途会话按原版本收尾）
        retired_now.extend(self.dialects.drain(..));
        self.dialects = next;
        self.retired.extend(retired_now);
        let alive = self.dialects.len();
        self.gc_retired();
        (alive, self.retired.len())
    }

    /// 退休引擎 GC：无任何 conv 绑定即丢弃（引擎线程随最后一个句柄退出）。
    fn gc_retired(&mut self) {
        self.retired.retain(|d| {
            let keep = self
                .conv_binding
                .values()
                .any(|(id, engine_gen)| *id == d.meta.id && *engine_gen == d.engine_gen);
            if !keep {
                tracing::info!(dialect = %d.meta.id, engine_gen = d.engine_gen, "退休引擎会话已收尾，释放");
            }
            keep
        })
    }

    /// 事件直接派发（观察者持有 conv 键时用，绕过反查）。
    pub fn dispatch(&mut self, idx: usize, conv: &str, ev: JsEvent) {
        self.touch(conv, now_ms());
        let engine = self.bind_engine(idx, conv);
        engine.dispatch(conv, ev);
    }

    /// 消费引擎推送 → StoreEvent 两段写（39 号 §5.2 契约校验在此）。
    pub fn poll_emits(&mut self, store: &Store) {
        // 先收齐（避免 &self.dialects 与 &mut self.conv_errors 的借用冲突）
        let mut batch: Vec<(llm_inspector_dialect_js::DialectMeta, llm_inspector_dialect_js::v4::EmittedCall)> = Vec::new();
        for d in self.dialects.iter().chain(self.retired.iter()) {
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
                let dialect_key = format!("rt:v4:{}:{}", meta.id, session);
                store.send(StoreEvent::CallStart {
                    flow: v.get("flowId").and_then(|x| x.as_u64()).unwrap_or(0),
                    chain_id: format!("web:{}", session),
                    mount_candidates: vec![],
                    content_ids: vec![request.to_string()],
                    chain_m1: String::new(),
                                        head_json: String::new(),
                    runtime_key: dialect_key,
                    source: v
                        .get("source")
                        .and_then(|x| x.as_str())
                        .or(meta.source.as_deref())
                        .unwrap_or("")
                        .to_string(),
                    provider: meta.provider.clone(),
                    model: v.get("model").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    ts_start,
                    pid: None,
                    process_name: None,
                    destination: String::new(),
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


#[cfg(test)]
mod reload_tests {
    use super::*;

    fn meta(id: &str) -> llm_inspector_dialect_js::DialectMeta {
        serde_json::from_value(serde_json::json!({
            "apiVersion": 4, "id": id, "provider": "Test", "level": "L3",
        }))
        .unwrap()
    }

    /// 48 号：源不变 → 复用引擎（会话不换 JS）；源变更 → 老引擎退休收尾。
    #[test]
    fn reload_reuses_unchanged_and_retires_changed() {
        let mut d = V4Dispatcher::new(vec![V4Dialect::start(meta("a"), "v1").unwrap()]);
        // 会话 c1 打到方言 a（gen0）
        d.on_request(0, 1, "http://x/", "POST", "{}", 100);
        assert_eq!(d.conv_binding.get("1").map(|b| b.1), Some(0), "flow 降级键 = flow id");

        // 同源重载：引擎复用（代数不变）
        let (alive, _) = d.reload(vec![V4Dialect::start(meta("a"), "v1").unwrap()]);
        assert_eq!(alive, 1);
        assert_eq!(d.conv_binding.get("1").map(|b| b.1), Some(0));
        assert!(d.retired.is_empty(), "源未变不应退休");

        // 换源重载：老引擎退休，新引擎 gen1；绑定仍指 gen0 → 老会话路由退休引擎
        let (alive, retired) = d.reload(vec![V4Dialect::start(meta("a"), "v2").unwrap()]);
        assert_eq!((alive, retired), (1, 1));
        assert_eq!(d.dialects[0].engine_gen, 1);
        assert_eq!(d.conv_binding.get("1").map(|b| b.1), Some(0), "老会话绑定不动");
        // 老会话继续派发（打到退休引擎，不 panic、不换 JS）
        d.dispatch(0, "1", JsEvent::Tick { ts: 200 });

        // 全禁用重载：gen1 从未接会话 → gc 即释放；gen0 有绑定会话保留收尾
        let (_, retired2) = d.reload(vec![]);
        assert_eq!(retired2, 1, "仅 gen0（有在途会话）留在退休名单；gen1 无会话即释放");
        assert!(d.dialects.is_empty());
        assert!(d.matches("x", "/", "POST").is_none(), "禁用后不再匹配新请求");
    }

    /// 退休引擎在会话全部回收后释放（gc_retired）。
    #[test]
    fn retired_released_after_sessions_expire() {
        let mut d = V4Dispatcher::new(vec![V4Dialect::start(meta("b"), "v1").unwrap()]);
        d.on_request(0, 7, "http://x/", "POST", "{}", 100);
        d.reload(vec![V4Dialect::start(meta("b"), "v2").unwrap()]);
        assert_eq!(d.retired.len(), 1);
        // 会话超时回收（10 分钟空闲）
        d.on_tick(100 + CONV_IDLE_MS + 1, &unbounded_store());
        assert!(d.retired.is_empty(), "会话回收后退休引擎释放");
    }

    fn unbounded_store() -> Store {
        // 仅触达 poll_emits/store.send 路径：临时目录真实 Store
        let dir = tempfile::tempdir().unwrap();
        llm_inspector_trace_store::Store::open(dir.path()).unwrap()
    }
}
