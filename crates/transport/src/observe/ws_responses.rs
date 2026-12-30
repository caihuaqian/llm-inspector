//! 100 号 C：OpenAI Responses WebSocket 观测。
//!
//! 一条 WS 连接是一个会话，上面可以跑很多轮。每一轮：
//! - 客户端一条 `response.create` 文本帧（内容就是 HTTP 请求体加一个 `type`）→
//!   发 `CallStart`，Pending 行立刻可见
//! - 服务端若干条事件文本帧（`type` 即事件名）→ 喂给 Responses 累积器；终态一到
//!   就发 `LlmCall` 结案，会话留着服务下一轮
//! - 连接关闭时还没等到终态的轮次 → 按 `interrupted` 结案，不留悬空的 Pending
//!
//! 没有任何内容条目的帧（codex 每条连接先发一帧 `input` 为空的预热）不进 `calls` 表（118 号）：
//! 它不是模型调用，以前照常落库只会剩一个空壳。服务端照样给它分响应 id、后续轮次会引用它，
//! 所以这一轮仍留在内存里把事件消费完，记录照常进 traces.jsonl。
//! 只消费旁路事件，不碰转发：帧由 `ws.rs` 的切分器解成明文，连接真正结束才有 FlowEnd。

use std::collections::HashMap;

use llm_inspector_llm_protocol::canonical::BlobsDir;
use llm_inspector_llm_protocol::{
    ResponsesAccumulator, SseEvent, extract_response_ref, is_responses_terminal_event,
    map_request_with_transport,
};
use llm_inspector_trace_model::Direction;
use serde_json::Value;

use super::boot_tag;
use super::emit::{self, Meta};
use super::events::{JsonlEvent, JsonlRecord};
use super::keys::content_text;

const PROVIDER: &str = "OpenAiResponses";

#[derive(Default)]
pub(crate) struct Sessions {
    /// flow → 该连接上的会话
    flows: HashMap<u64, Session>,
}

#[derive(Default)]
struct Session {
    /// 这条连接上开过的轮次数（runtime_key 用）
    turns: u64,
    /// 在途轮次
    in_flight: Vec<Turn>,
}

struct Turn {
    stream_id: String,
    runtime_key: String,
    ts_start: u64,
    /// 请求里写的模型（预热帧没有）
    model: String,
    parent_response_ref: Option<String>,
    session_ref: Option<String>,
    /// `response.created` 里记下的响应 id——给之后的服务端事件认领用
    response_id: Option<String>,
    acc: ResponsesAccumulator,
    /// 没有任何内容条目的帧：把事件消费完，但不落库
    skip_store: bool,
    /// 146 号 L3：WS 轮次首字/非思考输出时刻与帧字节统计
    first_token_ms: Option<u64>,
    first_output_ms: Option<u64>,
    conn_reused: bool,
    wire_req_bytes: u64,
    wire_resp_bytes: u64,
}

/// 一次落库要的东西
pub(crate) struct Ctx<'a> {
    pub now: u64,
    /// 归属：(pid, 进程名, 目标)
    pub meta: Meta,
    pub store: &'a llm_inspector_trace_store::remote::StoreEndpoint,
}

impl Sessions {
    /// 101 到了：这条连接从现在起按帧记
    pub(crate) fn upgrade(&mut self, flow: u64) {
        self.flows.entry(flow).or_default();
    }

    /// 这条连接是不是升级成的 Responses WebSocket
    pub(crate) fn handles(&self, flow: u64) -> bool {
        self.flows.contains_key(&flow)
    }

    /// 一条完整的数据消息（明文）。返回因此结案的 JSONL 记录。
    pub(crate) fn on_frame(
        &mut self,
        flow: u64,
        dir: Direction,
        payload: &[u8],
        ctx: &Ctx,
    ) -> Vec<JsonlRecord<'static>> {
        let Some(session) = self.flows.get_mut(&flow) else {
            return Vec::new();
        };
        let Ok(text) = std::str::from_utf8(payload) else {
            return Vec::new();
        };
        let Ok(v) = serde_json::from_str::<Value>(text) else {
            return Vec::new();
        };
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        match dir {
            // 其它客户端帧（response.append / response.cancel）不产生调用
            Direction::ClientToServer if kind == "response.create" => {
                session.start_turn(&v, text, payload.len() as u64, flow, ctx)
            }
            Direction::ClientToServer => Vec::new(),
            Direction::ServerToClient => session.on_event(&v, kind, payload.len() as u64, flow, ctx),
        }
    }

    /// 连接结束：在途的轮次一律按打断结案
    pub(crate) fn close(
        &mut self,
        flow: u64,
        abort_source: &str,
        ctx: &Ctx,
    ) -> Vec<JsonlRecord<'static>> {
        let Some(mut session) = self.flows.remove(&flow) else {
            return Vec::new();
        };
        std::mem::take(&mut session.in_flight)
            .into_iter()
            .map(|turn| finish(turn, Some("interrupted"), Some(abort_source), flow, ctx))
            .collect()
    }
}

impl Session {
    fn start_turn(
        &mut self,
        v: &Value,
        text: &str,
        payload_len: u64,
        flow: u64,
        ctx: &Ctx,
    ) -> Vec<JsonlRecord<'static>> {
        let blobs = BlobsDir(Some(ctx.store.blobs_dir()));
        let Some(mapped) = map_request_with_transport(PROVIDER, text, Some("ws"), &blobs) else {
            return Vec::new();
        };
        self.turns += 1;
        let runtime_key = format!("rt:{}:{flow}:ws{}", boot_tag(), self.turns);
        let stream_id = v.get("stream_id").and_then(Value::as_str).unwrap_or("");
        // 118 号：没有任何内容条目的帧不进 calls 表。codex 每条连接先发一帧 input 为空的预热，
        // 落库只会剩一个空壳：链值是空序列的常数，和库里别的空请求撞键。
        // 它照样分到响应 id、后面几轮会引用它，所以这一轮仍然留在内存里把事件消费完
        let skip_store = mapped.content_ids.is_empty();
        // 同一条流上一轮还没终态就开了新轮：旧的按打断结案
        let mut stale = Vec::new();
        if let Some(i) = self.in_flight.iter().position(|t| t.stream_id == stream_id) {
            let turn = self.in_flight.remove(i);
            tracing::warn!(flow, call_id = %turn.runtime_key,
                "WS 上一轮没有终态就开始了新一轮：旧轮按 interrupted 结案");
            stale.push(finish(turn, Some("interrupted"), Some("client_abort"), flow, ctx));
        }
        if !skip_store {
            ctx.store.send(emit::call_start_event(
                flow,
                runtime_key.clone(),
                PROVIDER,
                mapped.head.model.clone(),
                ctx.now,
                Some(&mapped),
                None,
                "",
                &ctx.meta,
            ));
        }
        self.in_flight.push(Turn {
            stream_id: stream_id.to_string(),
            runtime_key,
            ts_start: ctx.now,
            model: mapped.head.model.clone(),
            parent_response_ref: mapped.parent_response_ref,
            session_ref: mapped.session_ref,
            response_id: None,
            acc: ResponsesAccumulator::new(),
            skip_store,
            first_token_ms: None,
            first_output_ms: None,
            conn_reused: self.turns > 1,
            wire_req_bytes: payload_len,
            wire_resp_bytes: 0,
        });
        stale
    }

    fn on_event(
        &mut self,
        v: &Value,
        kind: &str,
        payload_len: u64,
        flow: u64,
        ctx: &Ctx,
    ) -> Vec<JsonlRecord<'static>> {
        // 只有一条在途时不用认（常态）
        let picked = (self.in_flight.len() == 1)
            .then_some(0)
            .or_else(|| self.pick(v));
        let Some(i) = picked else {
            tracing::debug!(flow, kind, "WS 服务端事件认不出属于哪一轮，不记");
            return Vec::new();
        };
        let turn = &mut self.in_flight[i];
        turn.wire_resp_bytes += payload_len;
        if kind == "response.created" {
            turn.response_id = v
                .pointer("/response/id")
                .and_then(Value::as_str)
                .map(String::from);
        }
        let sse_ev = SseEvent {
            event: kind.to_string(),
            data: v.clone(),
        };
        let (any_tok, out_tok) = super::tracker::classify_sse_delta(
            &llm_inspector_llm_protocol::Provider::OpenAiResponses,
            &sse_ev,
        );
        if any_tok && turn.first_token_ms.is_none() {
            turn.first_token_ms = Some(ctx.now);
        }
        if out_tok && turn.first_output_ms.is_none() {
            turn.first_output_ms = Some(ctx.now);
        }
        turn.acc.feed(&sse_ev);
        if !is_responses_terminal_event(kind) {
            return Vec::new();
        }
        // 连接级 error 事件里没有响应状态：原因直接记 error
        let reason = (kind == "error").then_some("error");
        let abort = match kind {
            "error" | "response.failed" => Some("upstream_error"),
            "response.cancelled" => Some("client_abort"),
            _ => None,
        };
        vec![finish(self.in_flight.remove(i), reason, abort, flow, ctx)]
    }

    /// 这条事件属于哪条在途轮次。只有一条在途（常态）时不用认；
    /// 多条时先对 `stream_id`，再对事件带的 `response_id`，最后是还没认领过响应的那条
    /// （`response.created` 是一轮的第一个事件，它的响应 id 之前没人知道）。
    fn pick(&self, v: &Value) -> Option<usize> {
        let field = |name: &str| v.get(name).and_then(Value::as_str);
        let hit = |x: &str, f: fn(&Turn) -> &str| self.in_flight.iter().position(|t| f(t) == x);
        field("stream_id")
            .and_then(|s| hit(s, |t| &t.stream_id))
            .or_else(|| {
                field("response_id").and_then(|r| {
                    self.in_flight
                        .iter()
                        .position(|t| t.response_id.as_deref() == Some(r))
                })
            })
            .or_else(|| self.in_flight.iter().position(|t| t.response_id.is_none()))
    }
}

/// 一轮结束：累积器收尾 → `LlmCall` 结案 + JSONL 记录。
/// `reason` 为空时用响应自己的 `status`；一条事件都没收到的轮次不落空快照。
fn finish(
    turn: Turn,
    reason: Option<&str>,
    abort_hint: Option<&str>,
    flow: u64,
    ctx: &Ctx,
) -> JsonlRecord<'static> {
    let r = turn.acc.finish();
    let response_json = r.snapshot.is_object().then(|| r.snapshot.to_string());
    let stop_reason = reason
        .map(str::to_string)
        .or_else(|| {
            r.snapshot
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(String::from)
        })
        .unwrap_or_default();
    let abort_source = abort_hint
        .map(str::to_string)
        .or_else(|| match stop_reason.as_str() {
            "error" | "failed" => Some("upstream_error".into()),
            "cancelled" | "interrupted" => Some("client_abort".into()),
            _ => None,
        });
    let metrics = llm_inspector_trace_store::CallMetrics {
        ttft_ms: turn
            .first_token_ms
            .map(|t| t.saturating_sub(turn.ts_start)),
        first_output_ms: turn
            .first_output_ms
            .map(|t| t.saturating_sub(turn.ts_start)),
        abort_source,
        conn_reused: Some(turn.conn_reused),
        connect_ms: turn.conn_reused.then_some(0),
        wire_req_bytes: Some(turn.wire_req_bytes),
        wire_resp_bytes: Some(turn.wire_resp_bytes),
    };
    let model = Some(turn.model)
        .filter(|m| !m.is_empty())
        .or_else(|| {
            r.snapshot
                .get("model")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .unwrap_or_default();
    let response_ref = response_json
        .as_deref()
        .and_then(|j| extract_response_ref(PROVIDER, j));
    let rec = JsonlRecord {
        ts_ms: ctx.now,
        flow,
        ev: JsonlEvent::LlmCall {
            provider: PROVIDER.to_string(),
            model,
            input_tokens: r.usage.input_tokens,
            output_tokens: r.usage.output_tokens,
            cache_read: r.usage.cache_read_input_tokens,
            cache_write: r.usage.cache_creation_input_tokens,
            cache_read_in_input: r.usage.cache_read_in_input,
            stop_reason,
            parser_errors: r.parser_errors,
            content_preview: content_text(&r.snapshot["output"])
                .as_str()
                .map(|c| c.chars().take(200).collect()),
            duration_ms: ctx.now.saturating_sub(turn.ts_start),
            conversation_key: None,
            call_id: turn.runtime_key,
            metrics,
        },
    };
    if !turn.skip_store {
        ctx.store.send(emit::llm_call_event(
            flow,
            &rec,
            turn.parent_response_ref,
            response_ref,
            turn.session_ref,
            response_json,
            &ctx.meta,
        ));
    }
    rec
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm_inspector_llm_protocol::{make_content_id, normalize_responses_item};
    use serde_json::json;

    const MODEL: &str = "gpt-test";

    struct Rig {
        s: Sessions,
        dir: tempfile::TempDir,
        store: llm_inspector_trace_store::remote::StoreEndpoint,
        meta: Meta,
        now: u64,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let store = llm_inspector_trace_store::remote::StoreEndpoint::Local(
            llm_inspector_trace_store::Store::open_with(dir.path(), Default::default()).unwrap(),
        );
        Rig {
            s: Sessions::default(),
            dir,
            store,
            meta: (
                Some(42),
                Some("codex".to_string()),
                "chatgpt.com".to_string(),
            ),
            now: 1_000,
        }
    }

    /// 用户消息（codex 实际发的形态：带 type）
    fn user(text: &str) -> Value {
        json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": text}]})
    }

    fn assistant(text: &str) -> Value {
        json!({"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}]})
    }

    /// 一条历史条目的 contentId（与请求映射同一把尺子）
    fn id_of(item: &Value) -> String {
        let (prefix, norm) = normalize_responses_item(item);
        make_content_id(prefix, &norm, &BlobsDir(None))
    }

    /// 服务端一轮文本回答的完整事件流（带线上会出现的瞬态字段）
    fn answer(id: &str, text: &str, tokens: u64) -> Vec<Value> {
        if text.is_empty() {
            // 预热帧的回应：没有输出，用量为零
            return vec![
                json!({"type": "response.created", "response_id": id, "sequence_number": 0,
                    "response": {"id": id, "status": "in_progress", "model": MODEL, "output": []}}),
                json!({"type": "response.completed", "response_id": id, "sequence_number": 1,
                    "response": {"id": id, "status": "completed", "model": MODEL, "output": [],
                        "usage": {"input_tokens": 0, "output_tokens": 0}}}),
            ];
        }
        let item = json!({"type": "message", "id": "msg_x", "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]});
        vec![
            json!({"type": "response.created", "response_id": id, "sequence_number": 0,
                "response": {"id": id, "status": "in_progress", "model": MODEL, "output": []}}),
            json!({"type": "response.output_item.added", "response_id": id, "output_index": 0,
                "item": {"type": "message", "id": "msg_x", "role": "assistant", "content": []}}),
            json!({"type": "response.output_text.delta", "response_id": id, "output_index": 0,
                "delta": text}),
            json!({"type": "response.output_item.done", "response_id": id, "sequence_number": 4,
                "item": item}),
            json!({"type": "response.completed", "response_id": id, "sequence_number": 4,
                "response": {"id": id, "status": "completed", "model": MODEL, "output": [item],
                    "usage": {"input_tokens": tokens, "output_tokens": 5,
                        "input_tokens_details": {"cached_tokens": 0}}}}),
        ]
    }

    #[derive(Debug)]
    struct Row {
        completeness: String,
        stop_reason: Option<String>,
        runtime_key: String,
        prev_id: Option<String>,
        delta: String,
        chain_id: String,
        response_ref: Option<String>,
        head: String,
        model: String,
        input_tokens: i64,
    }

    impl Rig {
        /// 喂一条消息（时间前进 10 毫秒）。返回因此结案的记录数
        fn frame(&mut self, flow: u64, dir: Direction, payload: &[u8]) -> usize {
            self.now += 10;
            let Rig {
                s,
                store,
                meta,
                now,
                ..
            } = self;
            s.on_frame(
                flow,
                dir,
                payload,
                &Ctx {
                    now: *now,
                    meta: meta.clone(),
                    store,
                },
            )
            .len()
        }
        fn client(&mut self, v: Value) -> usize {
            self.frame(7, Direction::ClientToServer, v.to_string().as_bytes())
        }
        fn server(&mut self, v: Value) -> usize {
            self.frame(7, Direction::ServerToClient, v.to_string().as_bytes())
        }
        fn answer(&mut self, id: &str, text: &str, tokens: u64) -> usize {
            answer(id, text, tokens)
                .into_iter()
                .map(|e| self.server(e))
                .sum()
        }
        fn close(&mut self, flow: u64) -> Vec<JsonlRecord<'static>> {
            let Rig {
                s,
                store,
                meta,
                now,
                ..
            } = self;
            s.close(
                flow,
                "client_abort",
                &Ctx {
                    now: *now,
                    meta: meta.clone(),
                    store,
                },
            )
        }
        /// 关闭写线程（排空队列）后读全表，按行序
        fn rows(self) -> (tempfile::TempDir, Vec<Row>) {
            let db = self.dir.path().join("traces.sqlite");
            drop(self.store);
            let conn = rusqlite::Connection::open(&db).unwrap();
            let rows = conn
                .prepare(
                    "SELECT completeness, stop_reason, runtime_key, prev_id, delta, chain_id,
                            response_ref, request_head_json, model, input_tokens
                     FROM calls ORDER BY id",
                )
                .unwrap()
                .query_map([], |r| {
                    Ok(Row {
                        completeness: r.get(0)?,
                        stop_reason: r.get(1)?,
                        runtime_key: r.get(2)?,
                        prev_id: r.get(3)?,
                        delta: r.get(4)?,
                        chain_id: r.get(5)?,
                        response_ref: r.get(6)?,
                        head: r.get(7)?,
                        model: r.get(8)?,
                        input_tokens: r.get(9)?,
                    })
                })
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            (self.dir, rows)
        }
    }

    /// 一帧 codex 形态的 response.create：没有顶层的 instructions / tools，store:false，带引用
    fn create(prev: Option<&str>, input: Value) -> Value {
        let mut v = json!({"type": "response.create", "model": MODEL, "stream": true,
            "input": input, "store": false, "tool_choice": "auto"});
        if let Some(p) = prev {
            v["previous_response_id"] = json!(p);
        }
        v
    }

    /// 预热帧：input 为空，没有任何内容条目
    fn warm() -> Value {
        create(None, json!([]))
    }

    /// 客户端回放历史时的工具调用。实录里它比服务端形态少一个 metadata，其余键都在
    fn custom_call() -> Value {
        json!({"type": "custom_tool_call", "call_id": "call_1", "name": "exec", "input": "ls",
            "id": "ctc_1", "status": "completed",
            "internal_chat_message_metadata_passthrough": {"k": 1}})
    }

    fn custom_output() -> Value {
        json!({"type": "custom_tool_call_output", "call_id": "call_1", "output": "README.md\nsrc\n"})
    }

    /// 一批条目当成一次全量请求算出来的链值（纯内容哈希）
    fn chain_of(input: &Value) -> String {
        llm_inspector_llm_protocol::canonical::map_request(
            PROVIDER,
            &json!({"model": MODEL, "input": input}).to_string(),
            &BlobsDir(None),
        )
        .unwrap()
        .chain_id
    }

    /// 工具调用轮：output item 是服务端形态的 custom_tool_call（多一个 metadata）
    fn custom_call_answer(id: &str) -> Vec<Value> {
        let mut item = custom_call();
        item["metadata"] = json!({"turn_id": "t"});
        vec![
            json!({"type": "response.created",
                "response": {"id": id, "status": "in_progress", "model": MODEL, "output": []}}),
            json!({"type": "response.output_item.added", "output_index": 0, "item": custom_call()}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
            json!({"type": "response.completed",
                "response": {"id": id, "status": "completed", "model": MODEL, "output": [item],
                    "usage": {"input_tokens": 90, "output_tokens": 9}}}),
        ]
    }

    /// 连接 #1（流 7）：预热 + 全量首帧（带引用）+ 两轮增量（第一轮是工具调用）
    fn connection_one(r: &mut Rig) {
        r.s.upgrade(7);
        assert_eq!(r.client(warm()), 0);
        assert_eq!(r.answer("resp_w1", "", 0), 1, "预热帧的记录照样进 jsonl");

        r.client(create(Some("resp_w1"), json!([user("把这几行改成主动语态")])));
        assert_eq!(r.answer("resp_1", "改好了。", 100), 1);

        r.client(create(Some("resp_1"), json!([user("看看目录")])));
        let closed: usize = custom_call_answer("resp_2")
            .into_iter()
            .map(|e| r.server(e))
            .sum();
        assert_eq!(closed, 1, "工具调用轮在 response.completed 结案");

        r.client(create(Some("resp_2"), json!([custom_output()])));
        assert_eq!(r.answer("resp_3", "目录里有 README 和 src。", 80), 1);
    }

    /// 118 号：codex 的帧——预热不入库；全量首帧带着引用也按全量处理，是根；
    /// 增量轮按引用续上，链值是纯内容哈希。工具调用两侧形态不同（120 号裁定不去凑），
    /// 重连后的全量帧挂回工具调用之前的那一轮
    #[test]
    fn codex_frames_full_then_incremental_then_reconnect() {
        let mut r = rig();
        connection_one(&mut r);
        assert!(r.close(7).is_empty(), "连接 #1 正常关闭：没有在途轮次");

        // 连接 #2（流 8）：先预热，再发带引用的全量历史。
        // 历史里的工具调用是客户端回放的形态（比服务端形态少一个 metadata）
        r.s.upgrade(8);
        assert_eq!(
            r.frame(8, Direction::ClientToServer, warm().to_string().as_bytes()),
            0
        );
        assert_eq!(
            r.frame(8, Direction::ServerToClient, answer("resp_w2", "", 0)[1].to_string().as_bytes()),
            1
        );
        let history = json!([
            user("把这几行改成主动语态"),
            assistant("改好了。"),
            user("看看目录"),
            custom_call(),
            custom_output(),
            assistant("目录里有 README 和 src。"),
            user("谢了，再总结一句"),
        ]);
        assert_eq!(
            r.frame(8, Direction::ClientToServer, create(Some("resp_w2"), history).to_string().as_bytes()),
            0
        );
        let closed: usize = answer("resp_4", "不客气。", 120)
            .into_iter()
            .map(|e| r.frame(8, Direction::ServerToClient, e.to_string().as_bytes()))
            .sum();
        assert_eq!(closed, 1);

        let (_dir, rows) = r.rows();
        assert_eq!(rows.len(), 4, "两帧预热不入库：全量首帧 + 两轮增量 + 重连的全量帧");
        for row in &rows {
            assert_eq!(row.completeness, "Complete");
            let head: Value = serde_json::from_str(&row.head).unwrap();
            assert_eq!(head["transport"], "ws", "传输形态如实记成 ws");
            assert_eq!(head["api"], "openai-responses");
            assert_eq!(head["params"]["store"], false);
        }

        // 首帧：引用指向预热帧，不算父行——自己是根，delta 是全部历史
        assert_eq!(rows[0].prev_id, None);
        assert_eq!(rows[0].delta, id_of(&user("把这几行改成主动语态")));
        // 增量：按引用挂在上一轮上
        assert_eq!(rows[1].prev_id.as_deref(), Some(rows[0].chain_id.as_str()));
        assert_eq!(rows[1].delta, id_of(&user("看看目录")));
        assert_eq!(rows[2].prev_id.as_deref(), Some(rows[1].chain_id.as_str()));
        assert_eq!(rows[2].delta, id_of(&custom_output()));
        // 增量轮的链值等于"它自己的逻辑历史"的纯内容哈希：首帧历史 + 两轮回答 + 两轮新输入。
        // 第二轮回答里的工具调用按服务端形态入哈希（120 号裁定：不归一化，差异照实保留）
        let echoed = json!([
            user("把这几行改成主动语态"),
            assistant("改好了。"),
            user("看看目录"),
            custom_call(),
            custom_output(),
        ]);
        let mut server_form = echoed.clone();
        server_form[3]["metadata"] = json!({"turn_id": "t"});
        assert_eq!(rows[2].chain_id, chain_of(&server_form), "增量轮的链值是纯内容哈希");
        assert_ne!(
            rows[2].chain_id,
            chain_of(&echoed),
            "客户端回放的工具调用少一个 metadata，是另一个 id"
        );
        // 重连的全量帧：引用指向新的预热帧。历史里的工具调用是客户端形态，和增量轮对不上，
        // 前缀只能命中工具调用之前的那一轮（K=0）。之后的内容都在这一帧的 delta 里，
        // 最后一轮增量成了旁支。不丢内容，只是压缩差一截
        assert_eq!(rows[3].prev_id.as_deref(), Some(rows[1].chain_id.as_str()));
        assert_eq!(
            rows[3].delta,
            [
                id_of(&custom_call()),
                id_of(&custom_output()),
                id_of(&assistant("目录里有 README 和 src。")),
                id_of(&user("谢了，再总结一句"))
            ]
            .join(","),
        );

        let refs: Vec<&str> = rows
            .iter()
            .filter_map(|r| r.response_ref.as_deref())
            .collect();
        assert_eq!(refs, ["resp_1", "resp_2", "resp_3", "resp_4"], "预热的响应 id 不在表里");
        assert_eq!(
            (rows[0].input_tokens, rows[1].input_tokens, rows[2].input_tokens),
            (100, 90, 80)
        );
        assert!(rows.iter().all(|r| r.model == MODEL));
        assert!(rows.iter().all(|r| r.stop_reason.as_deref() == Some("completed")));
        // 轮次号照常数：连接 #1 的第一帧是预热，所以首帧是 ws2
        assert!(rows[0].runtime_key.ends_with(":7:ws2"));
        assert!(rows[2].runtime_key.ends_with(":7:ws4"));
        assert!(rows[3].runtime_key.ends_with(":8:ws2"));
    }

    /// 118 号：预热帧不进 calls 表，不管它有没有等到终态；记录照样进 jsonl
    #[test]
    fn warm_up_frames_leave_no_row() {
        let mut r = rig();
        r.s.upgrade(7);
        assert_eq!(r.client(warm()), 0);
        assert_eq!(r.answer("resp_w1", "", 0), 1);
        assert!(r.close(7).is_empty());
        r.s.upgrade(8);
        assert_eq!(
            r.frame(8, Direction::ClientToServer, warm().to_string().as_bytes()),
            0
        );
        let records = r.close(8);
        assert_eq!(records.len(), 1, "没等到终态的预热轮照样按打断结案");
        let JsonlEvent::LlmCall { stop_reason, .. } = &records[0].ev else {
            panic!("应为 LlmCall 记录");
        };
        assert_eq!(stop_reason, "interrupted");

        let (_dir, rows) = r.rows();
        assert!(rows.is_empty(), "预热帧不进 calls 表：{rows:?}");
    }

    /// 验收 4：连接在终态之前断掉——在途的轮按 interrupted 结案，没有悬空 Pending
    #[test]
    fn flow_end_interrupts_in_flight_turn() {
        let mut r = rig();
        r.s.upgrade(7);
        let req = json!({"type": "response.create", "model": MODEL, "input": [user("__DROP_MID_TURN__")]});
        r.client(req);
        // 只等到 response.created，连接就断了
        let created = json!({"type": "response.created",
            "response": {"id": "resp_5", "status": "in_progress", "model": MODEL, "output": []}});
        assert_eq!(r.server(created), 0, "created 不是终态");
        let records = r.close(7);
        assert_eq!(records.len(), 1);
        let JsonlEvent::LlmCall {
            stop_reason,
            call_id,
            parser_errors,
            ..
        } = &records[0].ev
        else {
            panic!("应为 LlmCall 记录");
        };
        assert_eq!(stop_reason, "interrupted");
        assert_eq!(*parser_errors, 0);
        assert!(call_id.ends_with(":7:ws1"));
        assert!(r.close(7).is_empty(), "会话随连接清掉：再关一次什么都没有");

        let (dir, rows) = r.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].completeness, "Complete");
        assert_eq!(rows[0].stop_reason.as_deref(), Some("interrupted"));
        assert_eq!(
            rows[0].response_ref.as_deref(),
            Some("resp_5"),
            "created 里的响应 id 留下，后续轮次还能挂上",
        );
        // 没等到终态：落盘的是 created 那份进行中的快照
        let conn = rusqlite::Connection::open(dir.path().join("traces.sqlite")).unwrap();
        let blob: String = conn
            .query_row("SELECT response_blob_ref FROM calls", [], |r| r.get(0))
            .unwrap();
        let snap: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("blobs").join(blob)).unwrap(),
        )
        .unwrap();
        assert_eq!(snap["status"], "in_progress");
        assert_eq!(snap["id"], "resp_5");
    }

    /// 连接级 error 事件同样终结在途轮；其它奇怪流量都不该 panic、不该多记
    #[test]
    fn error_event_ends_turn_and_odd_traffic_is_ignored() {
        let mut r = rig();
        // 没升级过的流
        assert_eq!(r.frame(1, Direction::ClientToServer, b"{}"), 0);
        r.s.upgrade(7);
        // 坏 UTF-8、非 JSON、非对象、没有 type
        assert_eq!(r.frame(7, Direction::ClientToServer, b"\xff\xfe"), 0);
        assert_eq!(r.frame(7, Direction::ServerToClient, b"not json"), 0);
        assert_eq!(r.frame(7, Direction::ServerToClient, b"[1,2]"), 0);
        assert_eq!(r.frame(7, Direction::ClientToServer, b"[1,2]"), 0);
        assert_eq!(
            r.frame(7, Direction::ClientToServer, b"\"response.create\""),
            0
        );
        // 客户端的其它帧类型不产生调用；没有在途轮次时服务端事件认不出归属
        assert_eq!(
            r.client(json!({"type": "response.cancel", "response_id": "resp_x"})),
            0,
        );
        assert_eq!(
            r.server(json!({"type": "response.created", "response": {"id": "resp_x"}})),
            0,
        );

        // 连接级 error：终结在途轮，错误内容留在快照里
        let req = json!({"type": "response.create", "model": MODEL, "input": [user("在吗")]});
        r.client(req);
        assert_eq!(
            r.server(
                json!({"type": "error", "error": {"code": "server_error", "message": "boom"}})
            ),
            1,
        );
        let (dir, rows) = r.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].completeness, "Complete");
        assert_eq!(rows[0].stop_reason.as_deref(), Some("error"));
        let conn = rusqlite::Connection::open(dir.path().join("traces.sqlite")).unwrap();
        let blob: String = conn
            .query_row("SELECT response_blob_ref FROM calls", [], |r| r.get(0))
            .unwrap();
        let snap: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("blobs").join(blob)).unwrap(),
        )
        .unwrap();
        assert_eq!(snap["_error"]["error"]["code"], "server_error");
    }
}
