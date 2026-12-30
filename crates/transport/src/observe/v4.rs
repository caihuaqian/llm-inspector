//! v4 方言转发器（39 号；107 号起方言身份由路由表注入）：观察者 ↔ 引擎 ↔ 两段写的桥。
//!
//! 职责：
//! - 事件路由：HTTP 生命周期事件 → 会话键解析 → V4Engine.dispatch
//! - emit 消费：call_start/call_end/error → StoreEvent（两段写）
//! - 会话生命周期：onTick 节流派发 + 超时回收（SessionEnd + drop）
//!
//! 107 号：哪个 URL 归哪个方言由 `routes.json` 决定，观察者查完表把 (下标, 会话键) 记在
//! tracker 上。这里按下标找到方言——每条启用的方言路由一个引擎实例，同一条 `.js`
//! 可以被多条路由（不同域名、不同会话键）复用。
//!
//! ts 用观察者处理时刻（v1 简化；评审②的 tee 侧时刻待 HttpObsEvent 加 ts 后切换）。

use std::collections::HashMap;

use llm_inspector_dialect_js::v4::{JsEvent, V4Engine};
use llm_inspector_runtime_config::{RouteRule, RouteTarget};
use llm_inspector_trace_store::{Store, StoreEvent};

/// 一条启用的方言路由：路由给的身份信息 + 它专属的引擎实例
#[derive(Clone)]
pub struct V4Dialect {
    /// 路由规则 id（引擎实例的身份）
    pub route: String,
    /// 方言文件名（`dialects/<id>.js`）
    pub id: String,
    /// 会话键怎么取：`"flow"` 或 `"query:<参数名>"`
    pub conversation_key: String,
    /// 落库时记的来源（`calls.source`）
    pub source: String,
    /// 落库时记的提供方名（`calls.provider`）
    pub provider: String,
    pub engine: V4Engine,
    /// 源码指纹（热重载判据：指纹不变 → 复用引擎，在途会话不换 JS）
    pub source_hash: u64,
    /// 引擎代数（会话绑定校验：会话绑定 (路由, engine_gen)，代数不匹配 → 路由退休引擎）
    pub engine_gen: u64,
}

impl V4Dialect {
    /// 按路由规则装配并启动引擎（engine_gen 初始 0——reload 时由 dispatcher 递增）。
    /// 引擎起不来如实返回错误，调用方记进回执。
    pub fn start(rule: &RouteRule, source: &str) -> anyhow::Result<Self> {
        let RouteTarget::Dialect(id) = &rule.target else {
            anyhow::bail!("规则 {} 不是方言路由", rule.id);
        };
        Ok(Self {
            engine: V4Engine::start(source)?,
            source_hash: llm_inspector_dialect_js::source_hash(source),
            route: rule.id.clone(),
            id: id.clone(),
            conversation_key: rule
                .conversation_key
                .clone()
                .unwrap_or_else(|| "flow".into()),
            source: rule.source.clone().unwrap_or_default(),
            provider: rule
                .provider
                .clone()
                .unwrap_or_else(|| format!("dialect:{id}")),
            engine_gen: 0,
        })
    }
}

/// 48 号：观察者与热重载线程共享的转发器句柄。
pub type SharedV4 = std::sync::Arc<std::sync::RwLock<V4Dispatcher>>;

/// flow → (pid, 进程名, 目的地)。
pub type FlowMetas = HashMap<u64, (Option<u32>, Option<String>, String)>;

/// 一个会话：(方言下标, 会话键)。同名的会话键出现在两条路由上时互不干扰。
type Conv = (usize, String);

#[derive(Clone, Default)]
struct ActiveV4Call {
    runtime_key: String,
    ts_start: u64,
    first_chunk_ms: Option<u64>,
    conn_reused: Option<bool>,
    connect_ms: Option<u64>,
    wire_req_bytes: Option<u64>,
    wire_resp_bytes: u64,
}

/// 转发器：观察者循环在各个事件点调用。
pub struct V4Dispatcher {
    dialects: Vec<V4Dialect>,
    /// 退休引擎（48 号热重载：源变更/停用的路由留在 retired 直到其会话收尾）
    retired: Vec<V4Dialect>,
    /// 会话 →（路由 id, 引擎代）——重载后老会话继续打到老引擎（不中途换 JS）
    conv_binding: HashMap<Conv, (String, u64)>,
    /// 会话 → 最后事件时刻（超时回收判据）
    conv_last: HashMap<Conv, u64>,
    /// 会话键 → error 计数（随下一条 CallEnd 落库）
    conv_errors: HashMap<String, u32>,
    /// 在途调用：(路由 id, 会话键, callId) → 活跃调用元数据（call_start 登记，call_end 取回）
    active_calls: HashMap<(String, String, String), ActiveV4Call>,
    /// 会话最近一次 HTTP 请求的 L3 连接与请求体指标：(conn_reused, connect_ms, wire_req_bytes)
    conv_req_meta: HashMap<Conv, (bool, Option<u64>, u64)>,
    /// 会话最近一轮尚未被 call_start 认领的首块响应到达时刻与累积字节
    conv_resp_progress: HashMap<Conv, (Option<u64>, u64)>,
    emit_seq: u64,
    /// 已派发 SessionEnd、等方言收尾 emit 落库的会话：(会话, 可结案时刻)
    closing: Vec<(Conv, u64)>,
    /// 上次 onTick 派发时刻（1s 节流）
    last_tick_sent: u64,
}

/// 会话超时（无事件即回收）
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
            active_calls: Default::default(),
            conv_req_meta: Default::default(),
            conv_resp_progress: Default::default(),
            emit_seq: 0,
            closing: Vec::new(),
            last_tick_sent: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.dialects.is_empty()
    }

    /// 某条路由当前引擎的代数（换过几次 JS；没有可用引擎时 None）
    pub fn engine_gen(&self, route_id: &str) -> Option<u64> {
        self.dialects
            .iter()
            .find(|d| d.route == route_id)
            .map(|d| d.engine_gen)
    }

    /// 路由规则 id → 方言下标（观察者把下标记在 tracker 上；路由没有可用引擎时 None）
    pub fn index_of_route(&self, route_id: &str) -> Option<usize> {
        self.dialects.iter().position(|d| d.route == route_id)
    }

    /// 会话键（公开给观察者在 RequestStart 时算路由）
    pub fn route_key(&self, idx: usize, flow: u64, url: &str) -> String {
        self.conv_key(idx, flow, url)
    }

    /// 会话键（39 号 §5.1：声明式，取不到降级为流号）
    fn conv_key(&self, idx: usize, flow: u64, url: &str) -> String {
        if let Some(name) = self.dialects[idx].conversation_key.strip_prefix("query:") {
            if let Some(v) = url_query_param(url, name) {
                return v;
            }
        }
        flow.to_string() // "flow" 或提取失败降级
    }

    fn touch(&mut self, conv: &Conv, now: u64) {
        self.conv_last.insert(conv.clone(), now);
    }

    /// 会话绑定的引擎（48 号）：
    /// - `allow_rebind = false`（在途轮次/心跳）：命中退休引擎 → 继续用老版本 JS；
    /// - `allow_rebind = true`（上一轮已结案、新轮次 Request 到达）：直接切换到最新引擎代，
    ///   防止 HTTP/2 长连接在热重载后永远钉死在旧版 JS 上。
    fn bind_engine(&mut self, idx: usize, conv: &Conv, allow_rebind: bool) -> V4Engine {
        let cur = &self.dialects[idx];
        let cur_id = cur.route.clone();
        let cur_gen = cur.engine_gen;
        if let Some((bid, bgen)) = self.conv_binding.get(conv).cloned() {
            if bid == cur_id {
                if bgen != cur_gen {
                    if !allow_rebind {
                        if let Some(old) = self
                            .retired
                            .iter()
                            .find(|d| d.route == bid && d.engine_gen == bgen)
                        {
                            return old.engine.clone();
                        }
                    }
                } else {
                    return cur.engine.clone();
                }
            }
            // 绑定对不上（下标换了引擎）或空闲后新请求到达：按当前走，重新绑定
        }
        self.conv_binding.insert(conv.clone(), (cur_id, cur_gen));
        cur.engine.clone()
    }

    /// 146 号 L3：记录方言请求的连接复用状态与原始请求体大小。
    pub fn note_req_meta(
        &mut self,
        idx: usize,
        conv: &str,
        conn_reused: bool,
        connect_ms: Option<u64>,
        wire_req_bytes: u64,
    ) {
        let key = (idx, conv.to_string());
        self.conv_req_meta
            .insert(key.clone(), (conn_reused, connect_ms, wire_req_bytes));
        self.conv_resp_progress.remove(&key);
    }

    /// ResponseStart：请求体已齐，派 onRequest。
    #[allow(clippy::too_many_arguments)]
    pub fn on_request(
        &mut self,
        idx: usize,
        flow: u64,
        req_seq: u64,
        url: &str,
        method: &str,
        body: &str,
        now: u64,
    ) {
        let conv = (idx, self.conv_key(idx, flow, url));
        self.touch(&conv, now);
        let route_id = &self.dialects[idx].route;
        let has_active = self
            .active_calls
            .keys()
            .any(|(r, c, _)| r == route_id && c == &conv.1);
        let engine = self.bind_engine(idx, &conv, !has_active);
        engine.dispatch(
            &conv.1,
            JsEvent::Request {
                ts: now,
                flow,
                req_seq,
                method: method.to_string(),
                url: url.to_string(),
                body: body.to_string(),
            },
        );
    }

    /// 139-A：单条 HTTP 请求/响应交换结束（供无尾帧的 RPC 在 H2 复用连接上及时收尾）。
    pub fn request_complete(
        &mut self,
        idx: usize,
        conv: &str,
        flow: u64,
        req_seq: u64,
        flow_end: bool,
        now: u64,
    ) {
        let key = (idx, conv.to_string());
        self.touch(&key, now);
        let engine = self.bind_engine(idx, &key, false);
        engine.dispatch(
            conv,
            JsEvent::RequestComplete {
                ts: now,
                flow,
                req_seq,
                flow_end,
            },
        );
    }

    /// FlowEnd：连接关闭。会话键不带下标——挨个引擎派发，没有这个会话的引擎自己忽略。
    pub fn flow_close(&mut self, conv: &str, flow: u64, now: u64) {
        for (key, t) in self.conv_last.iter_mut() {
            if key.1 == conv {
                *t = now;
            }
        }
        for d in self.dialects.iter().chain(self.retired.iter()) {
            d.engine
                .dispatch(conv, JsEvent::FlowClose { ts: now, flow });
        }
    }

    /// 观察者 flush tick：onTick 节流派发 + emit 消费 + 会话超时回收。
    /// `metas`：flow → (pid, 进程名, 目的地)，给方言调用的行补归属。
    pub fn on_tick(
        &mut self,
        now: u64,
        store: &llm_inspector_trace_store::remote::StoreEndpoint,
        metas: &FlowMetas,
    ) {
        if now.saturating_sub(self.last_tick_sent) >= TICK_PERIOD_MS {
            self.last_tick_sent = now;
            let convs: Vec<Conv> = self.conv_last.keys().cloned().collect();
            for conv in convs {
                let engine = self.bind_engine(conv.0, &conv, false);
                engine.dispatch(&conv.1, JsEvent::Tick { ts: now });
            }
        }
        self.poll_emits(store, metas);
        // 超时回收：SessionEnd + drop（含退休引擎；绑定一并清理）
        let expired: Vec<Conv> = self
            .conv_last
            .iter()
            .filter(|(_, t)| now.saturating_sub(**t) > CONV_IDLE_MS)
            .map(|(k, _)| k.clone())
            .collect();
        for conv in expired {
            for d in self.dialects.iter().chain(self.retired.iter()) {
                d.engine.dispatch(&conv.1, JsEvent::SessionEnd { ts: now });
                d.engine.drop_session(&conv.1);
            }
            self.closing.push((conv.clone(), now + TICK_PERIOD_MS));
            self.conv_last.remove(&conv);
            self.conv_binding.remove(&conv);
            self.conv_req_meta.remove(&conv);
            self.conv_resp_progress.remove(&conv);
        }
        // 引擎是异步的：等一拍让方言对 SessionEnd 的收尾 emit 先落库，仍未结案的才标 interrupted
        for (conv, due) in std::mem::take(&mut self.closing) {
            if now < due {
                self.closing.push((conv, due));
                continue;
            }
            let mut keys = Vec::new();
            self.active_calls.retain(|(_, c, _), active| {
                if *c == conv.1 {
                    keys.push(active.runtime_key.clone());
                    false
                } else {
                    true
                }
            });
            if !keys.is_empty() {
                store.send(llm_inspector_trace_store::StoreEvent::SessionEnd {
                    runtime_keys: keys,
                    ts_end: now,
                });
            }
        }
        self.gc_retired();
    }

    /// 48 号热重载：替换方言集。复用规则——同路由且源指纹不变 → 复用旧引擎
    /// （在途会话不换 JS）；源变更/新增 → 新引擎代数 +1；消失 → 退休收尾。
    /// 返回 (存活方言数, 退休引擎数)。
    pub fn reload(&mut self, fresh: Vec<V4Dialect>) -> (usize, usize) {
        self.reload_with_force(fresh, &[])
    }

    /// 带强制重载名单（「重新加载 JS」按方言触发——同源也换引擎；名单里是方言文件名）
    pub fn reload_with_force(
        &mut self,
        fresh: Vec<V4Dialect>,
        force_dialects: &[String],
    ) -> (usize, usize) {
        let mut next: Vec<V4Dialect> = Vec::with_capacity(fresh.len());
        let mut retired_now: Vec<V4Dialect> = Vec::new();
        for mut nd in fresh {
            match self.dialects.iter().position(|d| d.route == nd.route) {
                Some(i) => {
                    let old = self.dialects.remove(i); // 两种分支都不留原位
                    if old.source_hash == nd.source_hash && !force_dialects.contains(&nd.id) {
                        nd.engine_gen = old.engine_gen;
                        nd.engine = old.engine.clone(); // 复用（新引擎线程随句柄退出）
                    } else {
                        // 同路由换源：新引擎代数 = 该路由历史最大代 +1
                        let max_gen = self
                            .retired
                            .iter()
                            .filter(|d| d.route == nd.route)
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
        // fresh 里没有的现存方言 → 退休（停用/删除/装载失败：在途会话按原版本收尾）
        retired_now.extend(self.dialects.drain(..));
        self.dialects = next;
        self.retired.extend(retired_now);
        let alive = self.dialects.len();
        self.gc_retired();
        (alive, self.retired.len())
    }

    /// 退休引擎 GC：无任何会话绑定即丢弃（引擎线程随最后一个句柄退出）。
    fn gc_retired(&mut self) {
        self.retired.retain(|d| {
            let keep = self
                .conv_binding
                .values()
                .any(|(route, engine_gen)| *route == d.route && *engine_gen == d.engine_gen);
            if !keep {
                tracing::info!(dialect = %d.id, route = %d.route, engine_gen = d.engine_gen, "退休引擎会话已收尾，释放");
            }
            keep
        })
    }

    /// 事件直接派发（观察者持有会话键时用）。
    pub fn dispatch(&mut self, idx: usize, conv: &str, ev: JsEvent) {
        let now = now_ms();
        let key = (idx, conv.to_string());
        self.touch(&key, now);
        if let JsEvent::ResponseChunk { ts, ref chunk, .. } = ev {
            if !chunk.is_empty() {
                let len = chunk.len() as u64;
                let entry = self.conv_resp_progress.entry(key.clone()).or_insert((None, 0));
                entry.0.get_or_insert(ts);
                entry.1 += len;
                if let Some(route_id) = self.dialects.get(idx).map(|d| d.route.clone()) {
                    for ((r, c, _), active) in self.active_calls.iter_mut() {
                        if *r == route_id && c == conv {
                            active.first_chunk_ms.get_or_insert(ts);
                            active.wire_resp_bytes += len;
                        }
                    }
                }
            }
        }
        let engine = self.bind_engine(idx, &key, false);
        engine.dispatch(conv, ev);
    }

    /// 消费引擎推送 → StoreEvent 两段写（emit 契约见 100 号 §4.1）。
    /// 先按引擎、按到达顺序收齐，再逐条消费——call_start 必须排在 call_end 前面。
    pub fn poll_emits(
        &mut self,
        store: &llm_inspector_trace_store::remote::StoreEndpoint,
        metas: &FlowMetas,
    ) {
        let mut batch: Vec<(V4Dialect, _)> = Vec::new();
        for d in self.dialects.iter().chain(self.retired.iter()) {
            while let Some(call) = d.engine.try_recv_emit() {
                batch.push((d.clone(), call));
            }
        }
        for (d, call) in batch {
            self.consume_emit(&d, &call, store, metas);
        }
    }

    fn consume_emit(
        &mut self,
        d: &V4Dialect,
        call: &llm_inspector_dialect_js::v4::EmittedCall,
        store: &llm_inspector_trace_store::remote::StoreEndpoint,
        metas: &FlowMetas,
    ) {
        use llm_inspector_llm_protocol::canonical::{
            BlobsDir, LisHead, TYPE_FILE, TYPE_RAW, TYPE_USER, make_content_id,
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&call.json) else {
            tracing::warn!(dialect = %d.id, "emit 非 JSON，丢弃");
            return;
        };
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).filter(|x| !x.is_empty());
        let n = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        let key: (String, String, String) = (
            d.route.clone(),
            call.conv.clone(),
            s("callId").unwrap_or_default().into(),
        );
        match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "call_start" => {
                if key.2.is_empty() {
                    tracing::warn!(dialect = %d.id, "call_start 缺 callId，丢弃");
                    return;
                }
                let prompts: Vec<&str> = v
                    .get("prompts")
                    .and_then(|p| p.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .filter(|x| !x.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                let blobs = BlobsDir(Some(store.blobs_dir()));
                // 解得出文本 → 逐条 ur_；解不出 → 原始载荷整包 rw_
                let content_ids: Vec<String> = if prompts.is_empty() {
                    s("rawRequest")
                        .map(|raw| vec![make_content_id(TYPE_RAW, &serde_json::json!(raw), &blobs)])
                        .unwrap_or_default()
                } else {
                    prompts
                        .iter()
                        .map(|p| make_content_id(TYPE_USER, &serde_json::json!(p), &blobs))
                        .collect()
                };
                if content_ids.is_empty() {
                    tracing::warn!(dialect = %d.id, "call_start 既无 prompts 也无 rawRequest，丢弃");
                    return;
                }
                let flow = n("flowId");
                let (pid, process_name, destination) =
                    metas.get(&flow).cloned().unwrap_or_default();
                let model = s("model").unwrap_or_default().to_string();
                let head = LisHead {
                    api: format!("dialect:{}", d.id),
                    transport: "http".into(),
                    model: model.clone(),
                    params: serde_json::json!({}),
                    extra: v.get("extra").cloned().unwrap_or(serde_json::json!({})),
                };
                // 每轮唯一：引擎重启、callId 重新计数也不会撞
                self.emit_seq += 1;
                let runtime_key = format!(
                    "rt:{}:v4:{}:{}:{}",
                    crate::observe::boot_tag(),
                    d.route,
                    call.conv,
                    self.emit_seq
                );
                let ts_start = n("tsStart");
                let conv_idx = self.index_of_route(&d.route);
                let req_meta = conv_idx
                    .and_then(|idx| self.conv_req_meta.get(&(idx, call.conv.clone())).copied());
                let resp_prog = conv_idx
                    .and_then(|idx| self.conv_resp_progress.get(&(idx, call.conv.clone())).copied())
                    .unwrap_or((None, 0));
                store.send(StoreEvent::CallStart {
                    flow,
                    // 链值由存储侧按"同会话最近一轮"算（is_stateful_turn）
                    chain_id: String::new(),
                    mount_candidates: vec![],
                    content_ids,
                    chain_m1: String::new(),
                    head_json: serde_json::to_string(&head).unwrap_or_default(),
                    runtime_key: runtime_key.clone(),
                    source: d.source.clone(),
                    provider: d.provider.clone(),
                    model,
                    ts_start,
                    pid,
                    process_name,
                    destination,
                    parent_response_ref: s("parentResponseRef").map(str::to_string),
                    session_ref: s("sessionRef").map(str::to_string),
                    is_stateful_turn: true,
                });
                self.active_calls.insert(
                    key,
                    ActiveV4Call {
                        runtime_key,
                        ts_start,
                        first_chunk_ms: resp_prog.0,
                        conn_reused: req_meta.map(|m| m.0),
                        connect_ms: req_meta.and_then(|m| m.1),
                        wire_req_bytes: req_meta.map(|m| m.2),
                        wire_resp_bytes: resp_prog.1,
                    },
                );
            }
            "call_end" => {
                let Some(active) = self.active_calls.remove(&key) else {
                    tracing::warn!(dialect = %d.id, call_id = %key.2, "call_end 没有对应的 call_start，丢弃");
                    return;
                };
                let runtime_key = active.runtime_key;
                let response_ref = s("responseRef").map(str::to_string);
                let text = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default();
                let usage = |k: &str| {
                    v.pointer(&format!("/usage/{k}"))
                        .and_then(|x| x.as_u64())
                        .unwrap_or(0)
                };
                // 108 号：回答附带的生成文件 → gf_ blob；响应 blob 里只记 id（不进 delta、不进链）
                let blobs = BlobsDir(Some(store.blobs_dir()));
                let files: Vec<String> = v
                    .get("files")
                    .and_then(|f| f.as_array())
                    .map(|a| {
                        a.iter()
                            .filter(|f| f.get("name").is_some_and(|n| n.is_string()))
                            .map(|f| make_content_id(TYPE_FILE, f, &blobs))
                            .collect()
                    })
                    .unwrap_or_default();
                let thinking_str = text("thinking");
                let text_str = text("text");
                let mut response = serde_json::json!({
                    "format": "lis-response/1",
                    "response_ref": response_ref,
                    "thinking": thinking_str,
                    "text": text_str,
                });
                if !files.is_empty() {
                    response["files"] = serde_json::json!(files);
                }
                let stop_reason = s("stopReason").unwrap_or_default().to_string();
                let ttft_ms = v
                    .get("ttftMs")
                    .and_then(|x| x.as_u64())
                    .or_else(|| {
                        active
                            .first_chunk_ms
                            .filter(|_| active.ts_start > 0)
                            .map(|t| t.saturating_sub(active.ts_start))
                    });
                let first_output_ms = v
                    .get("firstOutputMs")
                    .and_then(|x| x.as_u64())
                    .or_else(|| {
                        if thinking_str.is_empty() && (!text_str.is_empty() || !files.is_empty()) {
                            ttft_ms
                        } else {
                            None
                        }
                    });
                let abort_source = s("abortSource").map(str::to_string).or_else(|| {
                    match stop_reason.as_str() {
                        "interrupted" | "cancelled" => Some("client_abort".into()),
                        "error" | "failed" => Some("upstream_error".into()),
                        _ => None,
                    }
                });
                let metrics = llm_inspector_trace_store::CallMetrics {
                    ttft_ms,
                    first_output_ms,
                    abort_source,
                    conn_reused: active.conn_reused,
                    connect_ms: active.connect_ms,
                    wire_req_bytes: active.wire_req_bytes,
                    wire_resp_bytes: (active.wire_resp_bytes > 0)
                        .then_some(active.wire_resp_bytes),
                };
                store.send(StoreEvent::CallEnd {
                    call_id: runtime_key,
                    response: response.to_string(),
                    response_ref,
                    session_ref: s("sessionRef").filter(|x| !x.is_empty()).map(str::to_string),
                    ts_end: n("tsEnd"),
                    stop_reason,
                    parser_errors: self.conv_errors.remove(&call.conv).unwrap_or(0),
                    input_tokens: usage("inputTokens"),
                    output_tokens: usage("outputTokens"),
                    metrics,
                });
            }
            "error" => *self.conv_errors.entry(call.conv.clone()).or_insert(0) += 1,
            other => {
                tracing::warn!(dialect = %d.id, r#type = other, "emit 类型不在白名单，丢弃")
            }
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

    /// 两个版本的同一条脚本：都能装起来，指纹不同
    const V1: &str = "export function createAccumulator(h) { return { onTick() {} }; }";
    const V2: &str =
        "export function createAccumulator(h) { return { onTick() {}, onFlowClose() {} }; }";

    /// 一条指向方言 d 的路由
    fn rule(id: &str) -> RouteRule {
        RouteRule {
            id: id.into(),
            enabled: true,
            note: None,
            r#match: Default::default(),
            target: RouteTarget::Dialect("d".into()),
            conversation_key: None,
            source: None,
            provider: None,
        }
    }

    #[test]
    fn identity_comes_from_the_route() {
        let d = V4Dialect::start(
            &RouteRule {
                conversation_key: Some("query:sid".into()),
                source: Some("web.example.com".into()),
                provider: Some("example".into()),
                ..rule("r1")
            },
            V1,
        )
        .unwrap();
        assert_eq!((d.id.as_str(), d.route.as_str()), ("d", "r1"));
        assert_eq!(d.conversation_key, "query:sid");
        assert_eq!(
            (d.source.as_str(), d.provider.as_str()),
            ("web.example.com", "example")
        );
        let bare = V4Dialect::start(&rule("r2"), V1).unwrap();
        assert_eq!(
            (bare.conversation_key.as_str(), bare.provider.as_str()),
            ("flow", "dialect:d")
        );
        let plain = RouteRule {
            target: RouteTarget::Auto,
            ..rule("r3")
        };
        assert!(V4Dialect::start(&plain, V1).is_err(), "不是方言路由");
        // 同一条脚本被两条路由复用：各一个引擎、各自身份
        let mut disp = V4Dispatcher::new(vec![bare, d]);
        assert_eq!(disp.index_of_route("r2"), Some(0));
        assert_eq!(disp.index_of_route("r1"), Some(1));
        assert_eq!(disp.index_of_route("missing"), None);
        // 同一个会话键值出现在两条路由上，互不串
        disp.on_request(0, 1, 1, "http://x/?sid=1", "POST", "{}", 100);
        disp.on_request(1, 2, 1, "http://x/?sid=1", "POST", "{}", 100);
        assert_eq!(
            disp.conv_binding
                .get(&(0, "1".into()))
                .map(|b| b.0.as_str()),
            Some("r2")
        );
        assert_eq!(
            disp.conv_binding
                .get(&(1, "1".into()))
                .map(|b| b.0.as_str()),
            Some("r1")
        );
    }

    /// 48 号：源不变 → 复用引擎（会话不换 JS）；源变更 → 老引擎退休收尾。
    #[test]
    fn reload_reuses_unchanged_and_retires_changed() {
        let mut d = V4Dispatcher::new(vec![V4Dialect::start(&rule("a"), V1).unwrap()]);
        // 会话 c1 打到路由 a（gen0）
        d.on_request(0, 1, 1, "http://x/", "POST", "{}", 100);
        let bound = |d: &V4Dispatcher| d.conv_binding.get(&(0, "1".into())).map(|b| b.1);
        assert_eq!(bound(&d), Some(0), "flow 降级键 = flow id");

        // 同源重载：引擎复用（代数不变）
        let (alive, _) = d.reload(vec![V4Dialect::start(&rule("a"), V1).unwrap()]);
        assert_eq!(alive, 1);
        assert_eq!(bound(&d), Some(0));
        assert!(d.retired.is_empty(), "源未变不应退休");

        // 换源重载：老引擎退休，新引擎 gen1；绑定仍指 gen0 → 老会话路由退休引擎
        let (alive, retired) = d.reload(vec![V4Dialect::start(&rule("a"), V2).unwrap()]);
        assert_eq!((alive, retired), (1, 1));
        assert_eq!(d.dialects[0].engine_gen, 1);
        assert_eq!(bound(&d), Some(0), "老会话绑定不动");
        // 老会话继续派发（打到退休引擎，不 panic、不换 JS）
        d.dispatch(0, "1", JsEvent::Tick { ts: 200 });

        // 全禁用重载：gen1 从未接会话 → gc 即释放；gen0 有绑定会话保留收尾
        let (_, retired2) = d.reload(vec![]);
        assert_eq!(
            retired2, 1,
            "仅 gen0（有在途会话）留在退休名单；gen1 无会话即释放"
        );
        assert!(d.dialects.is_empty());
        assert_eq!(d.index_of_route("a"), None, "停用后新请求找不到引擎");
    }

    /// 「重新加载 JS」：同源也换引擎（强制名单按方言文件名）
    #[test]
    fn forced_reload_replaces_same_source() {
        let mut d = V4Dispatcher::new(vec![V4Dialect::start(&rule("a"), V1).unwrap()]);
        d.on_request(0, 7, 1, "http://x/", "POST", "{}", 100);
        let (alive, retired) = d.reload_with_force(
            vec![V4Dialect::start(&rule("a"), V1).unwrap()],
            &["d".into()],
        );
        assert_eq!((alive, retired), (1, 1));
        assert_eq!(d.dialects[0].engine_gen, 1);
        let other = V4Dialect::start(&rule("a"), V1).unwrap();
        assert!(
            other.source_hash == d.dialects[0].source_hash,
            "源没变，换的是引擎"
        );
    }

    /// 退休引擎在会话全部回收后释放（gc_retired）。
    #[test]
    fn retired_released_after_sessions_expire() {
        let mut d = V4Dispatcher::new(vec![V4Dialect::start(&rule("b"), V1).unwrap()]);
        d.on_request(0, 7, 1, "http://x/", "POST", "{}", 100);
        d.reload(vec![V4Dialect::start(&rule("b"), V2).unwrap()]);
        assert_eq!(d.retired.len(), 1);
        // 会话超时回收（10 分钟空闲）
        d.on_tick(
            100 + CONV_IDLE_MS + 1,
            &unbounded_store(),
            &Default::default(),
        );
        assert!(d.retired.is_empty(), "会话回收后退休引擎释放");
    }

    /// 124 号：HTTP/2 长连接在上一轮已结案（active_calls 无在途）时，热重载后的新 Request
    /// 必须切到新引擎代，不能永远钉死在 retired 旧版 JS 上。
    #[test]
    fn idle_flow_rebinds_to_new_engine_on_next_request() {
        let mut d = V4Dispatcher::new(vec![V4Dialect::start(&rule("a"), V1).unwrap()]);
        d.on_request(0, 7, 1, "http://x/", "POST", "{}", 100);
        d.reload(vec![V4Dialect::start(&rule("a"), V2).unwrap()]);
        assert_eq!(d.dialects[0].engine_gen, 1);
        // active_calls 为空（上一轮已结案），新 Request 到来 → 自动升级到 gen1
        d.on_request(0, 7, 2, "http://x/", "POST", "{}", 200);
        let bound = d.conv_binding.get(&(0, "7".into())).map(|b| b.1);
        assert_eq!(bound, Some(1), "空闲长连接新轮次应切到新版引擎 gen1");
    }

    fn unbounded_store() -> llm_inspector_trace_store::remote::StoreEndpoint {
        // 仅触达 poll_emits/store.send 路径：临时目录真实 Store
        let dir = tempfile::tempdir().unwrap();
        llm_inspector_trace_store::remote::StoreEndpoint::Local(
            llm_inspector_trace_store::Store::open_with(dir.path(), Default::default()).unwrap(),
        )
    }
}
