//! 观察者消费循环（14 号增强版）：JSONL + SQLite 双写 + JS 方言转发 + WS 会话。
//!
//! 每个事件先原样落一行 JSONL，再按类型处理；结案产生的 LlmCall 记录最后补一行。
//! 事件怎么处理都在这个文件里；`mod.rs` 只管通道、启动与工具函数。
//!
//! 107 号起 URL 只用来查路由表：
//! - 命中 `ignore`：不建 tracker，之后的分块与结案自动空转
//! - 命中方言路由：交给它的引擎，标准结账不碰（不再和 `unknown_samples` 双写）
//! - 其余（单协议 / 候选 / auto / 未命中）：响应开始时按"路由 × 请求体形状"裁决一次

use std::collections::HashMap;
use std::io::{BufWriter, Write};
use std::sync::Arc;

use llm_inspector_runtime_config::RouteTarget;
use llm_inspector_trace_model::{HttpObsEvent, ObsEvent};
use llm_inspector_trace_store::remote::StoreEndpoint;
use tokio::sync::mpsc;

use super::decode::{Encoding, StreamDecoder, decode};
use super::emit::{self, Meta};
use super::events::{JsonlRecord, to_record};
use super::flow_status::refresh_flow_status;
use super::route_dispatch::{allows_responses_ws, arbitrate_offload};
use super::tracker::FlowTracker;
use super::v4::SharedV4;
use super::ws_responses;
use super::{FlowStatusSlot, SinkEvent, now_ms};
use crate::routing::SharedRoutes;

/// 观察者的全部状态
pub(crate) struct Observer {
    trackers: HashMap<(u64, u64), FlowTracker>,
    flow_metas: HashMap<u64, Meta>,
    /// 146 号 L3：每条流建连+握手耗时（毫秒）与已见请求计数（判定连接复用）
    flow_connect_ms: HashMap<u64, u64>,
    flow_req_seen: HashMap<u64, u64>,
    /// 方言流在 FlowEnd 后短留元数据（供异步 `onFlowClose` → `call_start` 读取），
    /// 到期在 `on_tick` 回收，防止 `flow_metas` 随历史连接线性泄漏。
    closing_metas: Vec<(u64, u64)>,
    /// 升级成 Responses WebSocket 的连接，逐帧记成一轮轮调用（100 号 C）
    ws: ws_responses::Sessions,
    v4: Option<SharedV4>,
    routes: SharedRoutes,
    store: StoreEndpoint,
    flow_status: Option<FlowStatusSlot>,
    out: Option<BufWriter<std::fs::File>>,
}

/// 消费循环。发射端全部释放后退出。
pub(crate) async fn run(mut o: Observer, mut rx: mpsc::Receiver<SinkEvent>) {
    let mut flush_tick = tokio::time::interval(std::time::Duration::from_millis(200));
    flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let ev = tokio::select! {
            ev = rx.recv() => match ev {
                Some(e) => e,
                None => {
                    // 所有发射端释放后结束接收；宿主正常收尾也会走这里。
                    tracing::info!("观察者发射端已释放，接收循环准备退出");
                    break;
                }
            },
            _ = flush_tick.tick() => {
                o.on_tick();
                continue;
            }
        };
        o.handle(ev).await;
    }
    tracing::info!("观察者接收循环已结束");
}

impl Observer {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        routes: SharedRoutes,
        v4: Option<SharedV4>,
        store: StoreEndpoint,
        flow_status: Option<FlowStatusSlot>,
        out: Option<BufWriter<std::fs::File>>,
    ) -> Self {
        Observer {
            trackers: HashMap::new(),
            flow_metas: HashMap::new(),
            flow_connect_ms: HashMap::new(),
            flow_req_seen: HashMap::new(),
            closing_metas: Vec::new(),
            ws: ws_responses::Sessions::default(),
            v4,
            routes,
            store,
            flow_status,
            out,
        }
    }

    fn write(&mut self, rec: &JsonlRecord<'_>) {
        if let Some(f) = self.out.as_mut() {
            if let Ok(line) = serde_json::to_string(rec) {
                let _ = writeln!(f, "{line}");
            }
        }
    }

    /// 心跳：落盘、空闲 checkpoint、方言 onTick、活流快照
    fn on_tick(&mut self) {
        if let Some(f) = self.out.as_mut() {
            let _ = f.flush();
        }
        // 35 号 idle-flush：通道腿空闲 ≥3s → checkpoint 样本落盘
        emit::checkpoint_idle_trackers(&mut self.trackers, &self.store, &self.flow_metas);
        // 39 号 v4：onTick 节流 + 会话超时回收 + emit 消费（两段写）
        let now = now_ms();
        if let Some(v4) = &self.v4 {
            if let Ok(mut g) = v4.write() {
                g.on_tick(now, &self.store, &self.flow_metas);
            }
        }
        // 回收已超过保留窗口的方言流元数据
        let mut keep = Vec::new();
        for (flow, due) in std::mem::take(&mut self.closing_metas) {
            if now < due {
                keep.push((flow, due));
            } else if !self.trackers.keys().any(|(f, _)| *f == flow) {
                self.flow_metas.remove(&flow);
                self.flow_connect_ms.remove(&flow);
                self.flow_req_seen.remove(&flow);
            }
        }
        self.closing_metas = keep;
        self.refresh_flow_status();
    }

    fn refresh_flow_status(&self) {
        // 71 号：活流快照（事件后与 tick 里都刷——事件静默期 age 也在走）
        if let Some(slot) = &self.flow_status {
            refresh_flow_status(slot, &self.trackers, &self.flow_metas);
        }
    }

    async fn handle(&mut self, ev: SinkEvent) {
        let now = now_ms();
        // 原始事件行（JSONL）——先于处理记录（处理可能 move 字段）
        if let Some(rec) = to_record(now, &ev) {
            self.write(&rec);
        }
        let mut llm_recs: Vec<JsonlRecord<'static>> = Vec::new();
        match ev {
            SinkEvent::Flow(ObsEvent::FlowStart { flow }) => {
                self.flow_metas.insert(
                    flow.flow.0,
                    (
                        flow.pid,
                        flow.process_name.clone(),
                        flow.destination.clone(),
                    ),
                );
            }
            SinkEvent::Flow(ObsEvent::UpstreamConnected { flow, connect_ms }) => {
                self.flow_connect_ms.insert(flow.0, connect_ms);
            }
            SinkEvent::Http(HttpObsEvent::RequestStart {
                flow,
                req,
                method,
                path,
                headers,
                scheme,
                authority,
            }) => {
                self.request_start(flow.0, req, method, path, headers, scheme, authority, now);
            }
            SinkEvent::Http(HttpObsEvent::RequestChunk {
                flow,
                req,
                bytes,
                fin,
                ..
            }) => {
                // 107 号：请求体到达时不再试探识别（响应开始时裁决一次）。
                // SpoolBody 自管溢写（无 4MB 截断）
                // 137 号 H2：方言流在响应开始后继续收上行增量（Connect 双向流）
                let mut deliver: Option<(usize, String, String, bool)> = None;
                if let Some(t) = self.trackers.get_mut(&(flow.0, req)) {
                    t.last_activity_ms = now;
                    t.request_body.extend_from_slice(&bytes);
                    if t.response_started && t.v4.is_some() && (!bytes.is_empty() || fin) {
                        let plain = if bytes.is_empty() {
                            Vec::new()
                        } else {
                            match t.dialect_req_dec.as_mut() {
                                None => bytes.to_vec(),
                                Some(d) => d.push(&bytes).unwrap_or_else(|e| {
                                    if !t.decode_failed {
                                        tracing::warn!(flow = flow.0, error = ?e, "方言请求流解码失败：后续上行不再交给方言，原始字节已保留");
                                    }
                                    t.decode_failed = true;
                                    Vec::new()
                                }),
                            }
                        };
                        if !plain.is_empty() || fin {
                            let chunk = super::decode::bytes_to_js_string(&plain, t.binary_body);
                            if let Some((idx, conv)) = t.v4.clone() {
                                deliver = Some((idx, conv, chunk, fin));
                            }
                        }
                    }
                }
                if let Some((idx, conv, chunk, fin)) = deliver {
                    if let Some(mut g) = self.v4.as_ref().and_then(|s| s.write().ok()) {
                        use llm_inspector_dialect_js::v4::JsEvent;
                        g.dispatch(
                            idx,
                            &conv,
                            JsEvent::RequestChunk {
                                ts: now,
                                flow: flow.0,
                                req_seq: req,
                                chunk,
                                fin,
                            },
                        );
                    }
                }
            }
            SinkEvent::Http(HttpObsEvent::ResponseStart {
                flow,
                req,
                status,
                headers,
                ..
            }) => {
                self.response_start(flow.0, req, status, headers, now).await;
            }
            SinkEvent::Http(HttpObsEvent::ResponseChunk {
                flow, req, bytes, ..
            }) => {
                self.response_chunk(flow.0, req, &bytes, now);
            }
            SinkEvent::Http(HttpObsEvent::RequestComplete { flow, req }) => {
                if let Some(rec) = self.finish((flow.0, req), false, now).await {
                    llm_recs.push(rec);
                }
            }
            SinkEvent::Http(HttpObsEvent::RequestAbort {
                flow,
                req,
                abort_source,
            }) => {
                if let Some(t) = self.trackers.get_mut(&(flow.0, req)) {
                    t.abort_source = Some(abort_source);
                }
                if let Some(rec) = self.finish((flow.0, req), true, now).await {
                    llm_recs.push(rec);
                }
            }
            SinkEvent::Flow(ObsEvent::FlowEnd { flow, record }) => {
                // 连接关闭：清该 flow 全部在途请求（各结各账）+ 方言的通道关闭事件
                let end_abort = match &record.end_reason {
                    llm_inspector_trace_model::EndReason::Error(msg)
                        if msg.contains("超时")
                            || msg.to_ascii_lowercase().contains("timeout") =>
                    {
                        "timeout"
                    }
                    llm_inspector_trace_model::EndReason::Error(msg)
                        if msg.starts_with("上游")
                            || msg.to_ascii_lowercase().contains("upstream") =>
                    {
                        "upstream_error"
                    }
                    _ => "client_abort",
                };
                let keys: Vec<(u64, u64)> = self
                    .trackers
                    .keys()
                    .filter(|(f, _)| *f == flow.0)
                    .cloned()
                    .collect();
                let has_v4 = keys
                    .iter()
                    .any(|k| self.trackers.get(k).is_some_and(|t| t.v4.is_some()));
                for k in keys {
                    if let Some(t) = self.trackers.get_mut(&k) {
                        t.abort_source.get_or_insert_with(|| end_abort.to_string());
                    }
                    if let Some(rec) = self.finish(k, true, now).await {
                        llm_recs.push(rec);
                    }
                }
                // 100 号 C：WS 上还没等到终态的轮次按打断结案
                if self.ws.handles(flow.0) {
                    let ctx = Self::ws_ctx(&self.flow_metas, &self.store, flow.0, now);
                    llm_recs.extend(self.ws.close(flow.0, end_abort, &ctx));
                }
                // 回收 flow_metas（非方言流立即删；方言流短留 5s 给异步 onFlowClose emit 后在 on_tick 回收）
                if has_v4 {
                    self.closing_metas.push((flow.0, now.saturating_add(5_000)));
                } else {
                    self.flow_metas.remove(&flow.0);
                    self.flow_connect_ms.remove(&flow.0);
                    self.flow_req_seen.remove(&flow.0);
                }
            }
            SinkEvent::Http(HttpObsEvent::WsFrame {
                flow,
                dir,
                opcode,
                payload,
                ..
            }) => {
                // 100 号 C：Responses WebSocket 的数据消息（切分器已解成明文）→ 逐轮落库
                if matches!(opcode, 0x1 | 0x2) && self.ws.handles(flow.0) {
                    let ctx = Self::ws_ctx(&self.flow_metas, &self.store, flow.0, now);
                    llm_recs.extend(self.ws.on_frame(flow.0, dir, &payload, &ctx));
                }
            }
            // 流级 Chunk：仅 jsonl 记录（35 号 TODO 未实施）
            SinkEvent::Flow(ObsEvent::Chunk { .. }) => {}
        }
        for rec in &llm_recs {
            self.write(rec);
        }
    }

    fn request_start(
        &mut self,
        flow: u64,
        req: u64,
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        scheme: String,
        authority: String,
        now: u64,
    ) {
        let host = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("host"))
            .map(|(_, v)| v.clone())
            .filter(|h| !h.is_empty())
            .or_else(|| {
                let a = authority.clone();
                (!a.is_empty()).then_some(a)
            })
            .unwrap_or_default();
        // keep-alive 归属修复（32 号）：按 (flow, req) 记账。
        // destination 修正：FlowStart 记的是 TCP 目标（环回代理腿），真实 host 以请求头为准
        if !host.is_empty() {
            self.flow_metas
                .entry(flow)
                .and_modify(|e| e.2 = host.clone());
        }
        let seen = self
            .flow_req_seen
            .entry(flow)
            .and_modify(|c| *c += 1)
            .or_insert(1);
        let reused = req > 1 || *seen > 1;
        // 107 号：先查路由表。命中 ignore 的请求不建 tracker——零缓存、零落库、零采样
        let hit = self.routes.read().ok().and_then(|r| {
            r.resolve(&method, &host, &path)
                .map(|(i, r)| (i, r.clone()))
        });
        if matches!(
            hit.as_ref().map(|(_, r)| &r.target),
            Some(RouteTarget::Ignore)
        ) {
            return;
        }
        let mut trk = FlowTracker::new(&host, &scheme, &path, &method, &headers, now);
        trk.conn_reused = Some(reused);
        trk.connect_ms = if reused {
            Some(0)
        } else {
            self.flow_connect_ms.get(&flow).copied()
        };
        trk.blobs_dir = Some(self.store.blobs_dir().display().to_string());
        trk.route = hit.as_ref().map(|(_, r)| r.target.clone());
        // 方言路由：找到这条路由的引擎，把 (下标, 会话键) 记在 tracker 上
        if let Some((_, rule)) = hit
            .as_ref()
            .filter(|(_, r)| matches!(r.target, RouteTarget::Dialect(_)))
        {
            let url = format!("{scheme}://{host}{}", path.as_str());
            let engine = self.v4.as_ref().and_then(|g| g.read().ok()).and_then(|g| {
                let idx = g.index_of_route(&rule.id)?;
                Some((idx, g.route_key(idx, flow, &url)))
            });
            match engine {
                Some((idx, conv)) => trk.v4 = Some((idx, conv)),
                None => {
                    tracing::debug!(route = %rule.id, "方言路由没有可用引擎（装载失败或已停用）：这条请求按未知流量处理")
                }
            }
        }
        self.trackers.insert((flow, req), trk);
    }

    async fn response_start(
        &mut self,
        flow: u64,
        req: u64,
        status: u16,
        headers: Vec<(String, String)>,
        now: u64,
    ) {
        // 107 号：裁决与第一段写库挪到阻塞线程，期间 tracker 不在表里
        let mut arbitrate = false;
        let mut ws_upgrade = false;
        // (方言下标, 会话键, 请求体明文, URL, 方法)
        let mut dialect: Option<(usize, String, String, String, String)> = None;
        if let Some(t) = self.trackers.get_mut(&(flow, req)) {
            t.last_activity_ms = now;
            t.response_started = true;
            t.response_status = Some(status);
            t.response_headers = headers.clone();
            t.response_encoding_kind = Encoding::from_headers(&headers);
            // 139-B：响应侧独立判别二进制 content-type；响应未带 Content-Type 时沿用请求侧
            if let Some((_, ct)) = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            {
                t.resp_binary = super::decode::is_binary_content_type(ct);
            } else {
                t.resp_binary = t.binary_body;
            }
            if status == 101 {
                // 100 号 C：升级握手不是一次请求-响应交换——不写第一段，连接结束时也不结账
                ws_upgrade = allows_responses_ws(t.route.as_ref());
            } else if let Some((idx, conv)) = t.v4.clone() {
                // 方言独占：解压后的请求体交给它的引擎，不走标准轨道
                t.pending_body_check = false;
                t.dialect_dec = StreamDecoder::new(t.response_encoding_kind);
                let raw_req = t.request_body.read_all();
                // 137 号 H2 + 139-C：响应开始后的上行增量也要能解（Connect 双向流），
                // 先把响应开始前已收到的压缩字节 replay 进增量解码器（丢弃返回明文——由 onRequest 交全）
                t.dialect_req_dec = StreamDecoder::new(t.request_encoding_kind);
                if let Some(d) = t.dialect_req_dec.as_mut() {
                    if !raw_req.is_empty() {
                        if let Err(e) = d.push(&raw_req) {
                            if !t.decode_failed {
                                tracing::warn!(flow, error = ?e, "方言请求流解码器预热失败：后续上行不再交给方言，原始字节已保留");
                            }
                            t.decode_failed = true;
                        }
                    }
                }
                let plain = decode(&raw_req, t.request_encoding_kind).plain;
                // 137 号 H1：二进制 content-type（connect+proto 等）Latin-1 保真
                let body = super::decode::bytes_to_js_string(&plain, t.binary_body);
                let url = format!("{}://{}{}", t.scheme, t.host, t.path);
                let method = t.method.clone();
                dialect = Some((idx, conv, body, url, method));
            } else {
                arbitrate = t.pending_body_check;
            }
        }
        if ws_upgrade {
            self.ws.upgrade(flow);
        }
        if let Some((idx, conv, body, url, method)) = dialect {
            let raw_req_len = self
                .trackers
                .get(&(flow, req))
                .map(|t| t.request_body.len() as u64)
                .unwrap_or(body.len() as u64);
            let reused = self
                .trackers
                .get(&(flow, req))
                .and_then(|t| t.conn_reused)
                .unwrap_or(req > 1);
            let connect_ms = self
                .trackers
                .get(&(flow, req))
                .and_then(|t| t.connect_ms);
            if let Some(mut g) = self.v4.as_ref().and_then(|s| s.write().ok()) {
                g.note_req_meta(idx, &conv, reused, connect_ms, raw_req_len);
                g.on_request(idx, flow, req, &url, &method, &body, now);
            }
        }
        if arbitrate {
            self.arbitrate(flow, req).await;
        }
    }

    /// 标准协议：定协议 + 写第一段（Pending 行）
    async fn arbitrate(&mut self, flow: u64, req: u64) {
        let Some(t) = self.trackers.remove(&(flow, req)) else {
            return;
        };
        let Some((t, first)) = arbitrate_offload(t, flow, req).await else {
            tracing::warn!(flow, req, "协议裁决任务失败：这一条请求的数据丢了");
            return;
        };
        self.trackers.insert((flow, req), t);
        if let Some(first) = first {
            let (provider, meta) = match self.trackers.get(&(flow, req)) {
                Some(t) => (
                    format!("{:?}", t.provider),
                    self.flow_metas.get(&flow).cloned().unwrap_or_default(),
                ),
                None => return,
            };
            tracing::debug!(flow, req, call_id = %first.call_id, %provider, "协议已定：Pending 行落库（链式）");
            self.store.send(emit::call_start_event(
                flow,
                first.call_id,
                &provider,
                first.model.clone().unwrap_or_default(),
                first.ts_start,
                first.mapped.as_ref(),
                first.request_json.as_deref(),
                &first.session_key,
                &meta,
            ));
        }
    }

    fn response_chunk(&mut self, flow: u64, req: u64, bytes: &[u8], now: u64) {
        let Some(t) = self.trackers.get_mut(&(flow, req)) else {
            return;
        };
        if !t.response_started {
            return;
        }
        t.last_activity_ms = now;
        if !bytes.is_empty() {
            t.first_resp_chunk_ms.get_or_insert(now);
        }
        // 照抄 claude-tap：只累积原始字节（O(1)/chunk），结案时一次性解压
        t.response_raw.extend_from_slice(bytes);
        if !bytes.is_empty() {
            let end = t.response_raw.len();
            if let Some(last) = t.resp_chunk_marks.last_mut().filter(|m| m.1 == now) {
                last.0 = end;
            } else if t.resp_chunk_marks.len() < 8192 {
                t.resp_chunk_marks.push((end, now));
            }
        }
        if t.v4.is_none() {
            return;
        }
        // 方言：增量解码 → onResponseChunk（会话在引擎侧；112 号：JS 只看明文）
        let decoded = match t.dialect_dec.as_mut() {
            None => Ok(bytes.to_vec()),
            Some(d) => d.push(bytes),
        };
        if let Err(e) = &decoded {
            if !t.decode_failed {
                tracing::warn!(flow, error = ?e, "方言响应流解码失败：之后的分块不再交给方言，原始字节已保留");
            }
            t.decode_failed = true;
        }
        let plain = decoded.unwrap_or_default();
        if plain.is_empty() {
            return;
        }
        let chunk = super::decode::bytes_to_js_string(&plain, t.resp_binary);
        let Some((idx, conv)) = t.v4.clone() else {
            return;
        };
        if let Some(shared) = &self.v4 {
            if let Ok(mut g) = shared.write() {
                use llm_inspector_dialect_js::v4::JsEvent;
                g.dispatch(
                    idx,
                    &conv,
                    JsEvent::ResponseChunk {
                        ts: now,
                        flow,
                        req_seq: req,
                        chunk,
                    },
                );
            }
        }
    }

    /// 一条请求到此为止：方言收尾、原始录制、结案。
    /// `flow_end`：是连接关闭触发的（方言要收到通道关闭事件）。
    async fn finish(
        &mut self,
        key: (u64, u64),
        flow_end: bool,
        now: u64,
    ) -> Option<JsonlRecord<'static>> {
        let mut complete_ev: Option<(usize, String)> = None;
        let mut closes: Option<String> = None;
        if let Some(t) = self.trackers.get_mut(&key) {
            // 112 号：响应流结束——把增量解码器里剩下的明文交给方言，并确认压缩流是完整的
            dialect_tail(t, &self.v4, key.0, key.1, now);
            if let Some((idx, conv)) = t.v4.clone() {
                complete_ev = Some((idx, conv.clone()));
                if flow_end {
                    closes = Some(conv);
                }
            }
        }
        if let Some((idx, conv)) = complete_ev {
            if let Some(mut g) = self.v4.as_ref().and_then(|s| s.write().ok()) {
                g.request_complete(idx, &conv, key.0, key.1, flow_end, now);
            }
        }
        if let Some(conv) = closes {
            if let Some(mut g) = self.v4.as_ref().and_then(|s| s.write().ok()) {
                g.flow_close(&conv, key.0, now);
            }
        }
        let t = self.trackers.remove(&key)?;
        // 100 号 C：升级握手的 tracker 不是一次调用，不结账
        if t.response_status == Some(101) {
            return None;
        }
        // full 模式全留档（用户裁定 2026-12-05）：命中路由的流量也落完整成对样本
        full_mode_snapshot(&t, key.0, now, &self.flow_metas, &self.store);
        // 107 号：方言路由独占——只留原始录制，不走标准结账（不再和 unknown_samples 双写）
        if t.v4.is_some() {
            return None;
        }
        // 46 号评审#6：finish 读回 + 解压 + 解析是同步重 IO——spawn_blocking 不卡转发；
        // 只取当前 flow 的单条 Meta，不再全量 clone 整张 flow_metas。
        let meta = self.flow_metas.get(&key.0).cloned().unwrap_or_default();
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            emit::emit_llm_call(key.0, t.finish_and_take(now, key.0), meta, &store)
        })
        .await
        .ok()
        .flatten()
    }
    /// 100 号 C：WS 会话落库要的上下文（调用方先确认这条连接是升级成的 WS）。
    /// 只借用用到的两个字段：调用方接着要可变借用 `ws`
    fn ws_ctx<'a>(
        flow_metas: &'a HashMap<u64, Meta>,
        store: &'a StoreEndpoint,
        flow: u64,
        now: u64,
    ) -> ws_responses::Ctx<'a> {
        ws_responses::Ctx {
            now,
            meta: flow_metas.get(&flow).cloned().unwrap_or_default(),
            store,
        }
    }
}

/// 112 号：响应流结束——把增量解码器里剩下的明文交给方言，并确认压缩流是完整的。
/// 截断的流多半到这里才暴露；出错之后如实告警，原始字节仍留在样本里。
/// 不写成方法：调用方手里正可变借用着 tracker，这里只再借 `v4`
fn dialect_tail(t: &mut FlowTracker, v4: &Option<SharedV4>, flow: u64, req: u64, now: u64) {
    let Some(dec) = t.dialect_dec.as_mut() else {
        return;
    };
    let plain = match dec.finish() {
        Ok(plain) => plain,
        Err(e) => {
            if !t.decode_failed {
                tracing::warn!(flow, error = ?e, "方言响应流不完整：压缩流被截断，原始字节已保留");
            }
            t.decode_failed = true;
            return;
        }
    };
    let Some((idx, conv)) = t.v4.clone().filter(|_| !plain.is_empty()) else {
        return;
    };
    if let Some(mut g) = v4.as_ref().and_then(|s| s.write().ok()) {
        use llm_inspector_dialect_js::v4::JsEvent;
        g.dispatch(
            idx,
            &conv,
            JsEvent::ResponseChunk {
                ts: now,
                flow,
                req_seq: req,
                chunk: super::decode::bytes_to_js_string(&plain, t.resp_binary),
            },
        );
    }
}

/// full 模式全留档（用户裁定 2026-12-05 调试增强）：detect 命中的 LLM 流量与方言流量
/// 也落完整成对样本——samples/ 成为全流量快照层，判读不再跨 jsonl/calls/blobs。
fn full_mode_snapshot(
    t: &FlowTracker,
    flow: u64,
    now: u64,
    flow_metas: &HashMap<u64, Meta>,
    store: &StoreEndpoint,
) {
    use llm_inspector_llm_protocol::Provider;
    if store.unknown_policy() != llm_inspector_trace_store::UnknownPolicy::Full {
        return;
    }
    if matches!(t.provider, Provider::Unknown) && t.v4.is_none() {
        return; // 非方言 Unknown 走 finish 内的样本路径，勿重复；方言流会在 finish 提前 return，必须在这里落盘
    }
    if let Some(ev) = emit::to_unknown_sample(t.snapshot_unknown(now), flow, now, flow_metas) {
        store.send(ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 35 号修订回归：长轮询 tracker 的 idle 快照是 **append 不覆盖**——
    /// 旧版一次 checkpoint 后 remove tracker，gemini 回答主体 46KB 全丢。
    #[test]
    fn idle_checkpoint_appends_and_keeps_tracker() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            llm_inspector_trace_store::remote::StoreEndpoint::Local(
                llm_inspector_trace_store::Store::open_with(
                    dir.path(),
                    llm_inspector_trace_store::StoreConfig {
                        unknown_policy: Some(llm_inspector_trace_store::UnknownPolicy::Full),
                        ..Default::default()
                    },
                )
                .unwrap(),
            )
        };
        let mut trackers: HashMap<(u64, u64), FlowTracker> = HashMap::new();
        let metas: HashMap<u64, Meta> = HashMap::new();
        let t = trackers.entry((1, 3)).or_insert_with(|| {
            FlowTracker::new(
                "geminiweb-pa.example.com",
                "https",
                "/v1/processSession?gsessionid=abc",
                "GET",
                &[],
                1000,
            )
        });
        t.response_started = true;
        t.response_raw.extend_from_slice(&vec![b'x'; 2500]);
        t.last_activity_ms = 0; // 远古 → idle

        let count_files = || {
            std::fs::read_dir(dir.path().join("samples"))
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter(|e| e.path().extension().map(|x| x == "json").unwrap_or(false))
                        .count()
                })
                .unwrap_or(0)
        };
        let store = open();
        emit::checkpoint_idle_trackers(&mut trackers, &store, &metas);
        drop(store);
        assert_eq!(count_files(), 1, "首轮 idle 快照落盘");
        let n1 = count_files();

        // 增量 <2KB：不刷盘
        trackers
            .get_mut(&(1, 3))
            .unwrap()
            .response_raw
            .extend_from_slice(&vec![b'y'; 100]);
        trackers.get_mut(&(1, 3)).unwrap().last_activity_ms = 0;
        let store = open();
        emit::checkpoint_idle_trackers(&mut trackers, &store, &metas);
        drop(store);
        assert_eq!(count_files(), n1, "增量不足 2KB 不追加");

        // 增量 ≥2KB：追加第二份（tracker 仍在，数据持续累积）
        let t = trackers.get_mut(&(1, 3)).unwrap();
        t.response_raw.extend_from_slice(&vec![b'z'; 3000]);
        t.last_activity_ms = 0;
        let store = open();
        emit::checkpoint_idle_trackers(&mut trackers, &store, &metas);
        drop(store);
        assert_eq!(count_files(), n1 + 1, "足量增量追加一份（append 不覆盖）");
        assert!(trackers.contains_key(&(1, 3)), "tracker 保留，通道可续推");
        assert_eq!(trackers.get(&(1, 3)).unwrap().response_raw.len(), 5600);
    }

    /// 用户裁定（2026-12-05 调试增强）：full 模式下命中路由的流量也落完整样本
    #[test]
    fn full_mode_snapshots_detected_llm_traffic() {
        let dir = tempfile::tempdir().unwrap();
        let store = llm_inspector_trace_store::remote::StoreEndpoint::Local(
            llm_inspector_trace_store::Store::open_with(
                dir.path(),
                llm_inspector_trace_store::StoreConfig {
                    unknown_policy: Some(llm_inspector_trace_store::UnknownPolicy::Full),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let t = FlowTracker::new(
            "api.anthropic.com",
            "https",
            "/v1/messages",
            "POST",
            &[("content-type".into(), "application/json".into())],
            1000,
        );
        // 协议在响应开始时裁决；这里模拟裁决之后
        let t = FlowTracker {
            provider: llm_inspector_llm_protocol::Provider::AnthropicMessages,
            ..t
        };
        let metas: HashMap<u64, Meta> = HashMap::new();
        full_mode_snapshot(&t, 1, 2000, &metas, &store);
        drop(store);
        let n = std::fs::read_dir(dir.path().join("samples"))
            .map(|rd| rd.filter_map(|e| e.ok()).count())
            .unwrap_or(0);
        assert_eq!(n, 1, "命中路由的流量在 full 模式下也落样本");

        // 非 full 模式：不落（保持原行为）
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = llm_inspector_trace_store::remote::StoreEndpoint::Local(
            llm_inspector_trace_store::Store::open_with(dir2.path(), Default::default()).unwrap(),
        );
        let t2 = FlowTracker::new(
            "api.anthropic.com",
            "https",
            "/v1/messages",
            "POST",
            &[],
            1000,
        );
        let t2 = FlowTracker {
            provider: llm_inspector_llm_protocol::Provider::AnthropicMessages,
            ..t2
        };
        full_mode_snapshot(&t2, 1, 2000, &metas, &store2);
        drop(store2);
        let n2 = std::fs::read_dir(dir2.path().join("samples"))
            .map(|rd| rd.filter_map(|e| e.ok()).count())
            .unwrap_or(0);
        assert_eq!(n2, 0, "sample 档不落（仅 full 模式全留档）");
    }

    /// 回归：full 模式下，方言流（provider=Unknown 且 v4=Some）必须落最终样本快照；
    /// 非方言 Unknown 仍交给 emit_llm_call（勿双写）；sample 档不落。
    #[test]
    fn full_mode_snapshots_dialect_traffic() {
        let count_samples = |dir: &std::path::Path| {
            std::fs::read_dir(dir.join("samples"))
                .map(|rd| rd.filter_map(|e| e.ok()).count())
                .unwrap_or(0)
        };
        let make_store = |dir: &std::path::Path, full: bool| {
            llm_inspector_trace_store::remote::StoreEndpoint::Local(
                llm_inspector_trace_store::Store::open_with(
                    dir,
                    llm_inspector_trace_store::StoreConfig {
                        unknown_policy: full
                            .then_some(llm_inspector_trace_store::UnknownPolicy::Full),
                        ..Default::default()
                    },
                )
                .unwrap(),
            )
        };
        let metas: HashMap<u64, Meta> = HashMap::new();

        // 1) full 模式 + 方言流 → 落盘
        let dir1 = tempfile::tempdir().unwrap();
        let store1 = make_store(dir1.path(), true);
        let mut t1 = FlowTracker::new(
            "agentn.global.api5.cursor.sh",
            "https",
            "/aiserver.v1.InferenceService/RunInference",
            "POST",
            &[("content-type".into(), "application/connect+proto".into())],
            1000,
        );
        t1.v4 = Some((0, "grok-connect:1".into()));
        full_mode_snapshot(&t1, 1, 2000, &metas, &store1);
        drop(store1);
        assert_eq!(count_samples(dir1.path()), 1, "full 模式方言流必须落最终样本");

        // 2) full 模式 + 非方言 Unknown → 不在此处落（交给 emit_llm_call，避免双写）
        let dir2 = tempfile::tempdir().unwrap();
        let store2 = make_store(dir2.path(), true);
        let t2 = FlowTracker::new("unknown.example", "https", "/foo", "POST", &[], 1000);
        full_mode_snapshot(&t2, 2, 2000, &metas, &store2);
        drop(store2);
        assert_eq!(count_samples(dir2.path()), 0, "非方言 Unknown 不应在此双写");

        // 3) sample 模式 + 方言流 → 不落
        let dir3 = tempfile::tempdir().unwrap();
        let store3 = make_store(dir3.path(), false);
        let mut t3 = FlowTracker::new(
            "agentn.global.api5.cursor.sh",
            "https",
            "/aiserver.v1.InferenceService/RunInference",
            "POST",
            &[],
            1000,
        );
        t3.v4 = Some((0, "grok-connect:2".into()));
        full_mode_snapshot(&t3, 3, 2000, &metas, &store3);
        drop(store3);
        assert_eq!(count_samples(dir3.path()), 0, "sample 档方言流不落");
    }

    #[tokio::test]
    async fn flow_end_reclaims_flow_metas() {
        use llm_inspector_trace_model::{
            Completeness, EndReason, FlowId, FlowMeta, FlowRecord,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = llm_inspector_trace_store::remote::StoreEndpoint::Local(
            llm_inspector_trace_store::Store::open_with(dir.path(), Default::default()).unwrap(),
        );
        let routes = crate::routing::shared_routes(
            llm_inspector_runtime_config::RoutesConfig::builtin_default(),
        );
        let mut obs = Observer::new(routes, None, store, None, None);
        for fid in 1..=20u64 {
            obs.handle(SinkEvent::Flow(ObsEvent::FlowStart {
                flow: FlowMeta {
                    flow: FlowId(fid),
                    pid: Some(1234),
                    process_name: Some("test-proc".into()),
                    destination: "example.com:443".into(),
                    scheme: "https".into(),
                    alpn: Some("h2".into()),
                },
            }))
            .await;
            obs.handle(SinkEvent::Flow(ObsEvent::FlowEnd {
                flow: FlowId(fid),
                record: FlowRecord {
                    end_reason: EndReason::Eof,
                    completeness: Completeness::Complete,
                },
            }))
            .await;
        }
        assert!(
            obs.flow_metas.is_empty(),
            "FlowEnd 后 flow_metas 必须回收归零，剩余 {}",
            obs.flow_metas.len()
        );
    }
}
