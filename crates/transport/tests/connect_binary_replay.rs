//! 137 号 H1–H3：Connect 双向流的宿主侧回放——二进制保真、请求增量事件、请求半关。
//!
//! 用合成 Connect 帧（5 字节头 [flags:1B][len:4B BE]）走真实观察循环：
//! 请求先发 → 响应开始 → 请求继续（响应开始后的上行帧不丢）→ 请求半关 → 响应结束。
//! 覆盖跨块、同块多帧、帧级 gzip、Latin-1 字节保真；文本方言路径行为不变的回归
//! 由 routes_e2e / v4_store_e2e 既有用例承担。

use std::sync::{Arc, RwLock};

use llm_inspector_runtime_config::{RouteMatch, RouteRule, RouteTarget, RoutesConfig};
use llm_inspector_trace_model::{FlowId, FlowMeta, HttpObsEvent, ObsEvent};
use llm_inspector_trace_store::remote::StoreEndpoint;
use llm_inspector_trace_store::{Store, StoreConfig};
use llm_inspector_transport::observe::v4::{SharedV4, V4Dialect, V4Dispatcher};
use llm_inspector_transport::observe::{ObsSink, SinkEvent, spawn_observer_with_store};
use llm_inspector_transport::routing::shared_routes;

/// 探针方言：把收到的请求全文/上行增量/fin/响应帧如实 emit 出来。
/// call_start 在 fin 或首个响应帧后发（prompts=请求侧累计），call_end 在
/// EndStream（flags&2）或 FlowClose 时发。所有事件按序记进 extra 供断言。
const PROBE: &str = r#"
export function createAccumulator(h) {
  let req = "", ups = [], fins = 0, resp = [], started = false, ended = false, id = 0;
  let buf = "", lastTs = 0;
  function start(ts, flow) {
    if (started) return; started = true; id++;
    h.emit(JSON.stringify({ type: "call_start", callId: "b-" + id, tsStart: ts,
      flowId: flow, model: "probe-bin", prompts: [req],
      extra: { ups: ups, fins: fins } }));
  }
  function end(ts, reason) {
    if (!started || ended) return; ended = true;
    h.emit(JSON.stringify({ type: "call_end", callId: "b-" + id, tsEnd: ts,
      text: resp.join("|"),
      stopReason: reason, extra: { ups: ups, fins: fins } }));
  }
  function drain(ts) {
    // Connect 帧：flags(1B)+len(4B BE)；flags&2 = EndStream → 结案
    while (buf.length >= 5) {
      const len = (buf.charCodeAt(1) << 24) | (buf.charCodeAt(2) << 16) |
                  (buf.charCodeAt(3) << 8) | buf.charCodeAt(4);
      if (buf.length < 5 + len) break;
      const f = buf.slice(0, 5 + len);
      buf = buf.slice(5 + len);
      const flags = f.charCodeAt(0);
      if (flags === 2) { end(ts, "done"); return; } // EndStream 尾帧不算内容
      resp.push(f);
    }
  }
  return {
    onRequest(ev) { req = ev.body; },
    onRequestChunk(ev) {
      if (ev.chunk) ups.push(ev.chunk);
      if (ev.fin) { fins++; start(ev.ts, ev.flowId); }
    },
    onResponseChunk(ev) {
      start(ev.ts, ev.flowId);
      lastTs = ev.ts;
      buf += ev.chunk;
      drain(ev.ts);
    },
    onFlowClose(ev) { end(ev.ts, "flow_close"); },
    onTick(ev) { if (started && !ended && lastTs && ev.ts - lastTs >= 2000) end(ev.ts, "idle"); },
    onSessionEnd(ev) { end(ev.ts, "interrupted"); },
  };
}
"#;

fn rule() -> RouteRule {
    RouteRule {
        id: "bin-probe".into(),
        enabled: true,
        note: None,
        r#match: RouteMatch {
            hosts: vec!["connect.test".into()],
            methods: vec!["POST".into()],
            path_prefix: Some("/svc/Run".into()),
            ..Default::default()
        },
        target: RouteTarget::Dialect("bin-probe".into()),
        conversation_key: Some("query:sid".into()),
        source: Some("connect.test".into()),
        provider: Some("probe".into()),
    }
}

/// 同 flow 先后两条 RPC、URL 无会话参数（Grok Run 的真实形态）的探针：
/// 按 reqSeq 分桶。onRequest / onResponseChunk 必须带 reqSeq；单请求结束
/// 必须有 onRequestComplete（EndStream 被取消/缺失时的唯一收尾信号）。
const SEQ_PROBE: &str = r#"
export function createAccumulator(h) {
  let seqs = new Map(), ended = 0, completes = [];
  function bucket(s) {
    if (!seqs.has(s)) seqs.set(s, { req: "", resp: [], ups: [], started: false, ended: false });
    return seqs.get(s);
  }
  function start(b, s, ts, flow) {
    if (b.started) return; b.started = true;
    h.emit(JSON.stringify({ type: "call_start", callId: "q-" + s, tsStart: ts,
      flowId: flow, model: "probe-seq", prompts: [b.req],
      extra: { ups: b.ups, completes: completes } }));
  }
  function end(b, s, ts, reason) {
    if (!b.started || b.ended) return; b.ended = true; ended++;
    h.emit(JSON.stringify({ type: "call_end", callId: "q-" + s, tsEnd: ts,
      text: b.resp.join("|"), stopReason: reason, extra: { ups: b.ups, completes: completes } }));
  }
  function drain(b, s, ts) {
    b.buf = (b.buf || "");
    while (b.buf.length >= 5) {
      const len = (b.buf.charCodeAt(1) << 24) | (b.buf.charCodeAt(2) << 16) |
                  (b.buf.charCodeAt(3) << 8) | b.buf.charCodeAt(4);
      if (b.buf.length < 5 + len) break;
      const f = b.buf.slice(0, 5 + len); b.buf = b.buf.slice(5 + len);
      if (f.charCodeAt(0) === 2) { end(b, s, ts, "done"); return; }
      b.resp.push(f);
    }
  }
  return {
    onRequest(ev) {
      const b = bucket(ev.reqSeq);
      b.req = ev.body;
      b.seqSeen = ev.reqSeq !== undefined;
    },
    onRequestChunk(ev) {
      const b = bucket(ev.reqSeq);
      if (ev.chunk) b.ups.push(ev.chunk);
    },
    onResponseChunk(ev) {
      const b = bucket(ev.reqSeq);
      start(b, ev.reqSeq, ev.ts, ev.flowId);
      b.buf = (b.buf || "") + ev.chunk;
      drain(b, ev.reqSeq, ev.ts);
    },
    onRequestComplete(ev) {
      completes.push(ev.reqSeq);
      const b = bucket(ev.reqSeq);
      start(b, ev.reqSeq, ev.ts, ev.flowId);
      end(b, ev.reqSeq, ev.ts, "req_complete");
    },
    onFlowClose(ev) {
      for (const [s, b] of seqs) end(b, s, ev.ts, "flow_close");
    },
    onTick(ev) {},
    onSessionEnd(ev) {
      for (const [s, b] of seqs) end(b, s, ev.ts, "interrupted");
    },
  };
}
"#;

struct Rig {
    dir: tempfile::TempDir,
    sink: ObsSink,
    observer: tokio::task::JoinHandle<()>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.observer.abort();
    }
}

async fn rig() -> Rig {
    rig_with(PROBE, "query:sid").await
}

async fn rig_with(probe: &str, conv_key: &str) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = StoreEndpoint::Local(Store::open_with(dir.path(), StoreConfig::default()).unwrap());
    let mut rule = rule();
    rule.conversation_key = Some(conv_key.into());
    let mut routes = RoutesConfig::builtin_default();
    routes.routes.insert(0, rule.clone());
    let shared = shared_routes(routes);
    let v4: SharedV4 = Arc::new(RwLock::new(V4Dispatcher::new(vec![
        V4Dialect::start(&rule, probe).unwrap(),
    ])));
    let (rx, sink) = ObsSink::new(4096);
    let observer = spawn_observer_with_store(
        rx,
        Some(&dir.path().join("obs.jsonl")),
        store,
        Some(Arc::clone(&v4)),
        Arc::clone(&shared),
        None,
    )
    .unwrap();
    Rig {
        dir,
        sink,
        observer,
    }
}

/// Connect 帧：flags(1B) + len(4B BE) + payload
fn frame(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![flags];
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut e = flate2::write::GzEncoder::new(Vec::new(), Default::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

impl Rig {
    async fn start_req(&self, flow: u64, req: u64, ct: &str) {
        self.start_req_path(flow, req, ct, "/svc/Run").await;
    }

    async fn start_req_path(&self, flow: u64, req: u64, ct: &str, path: &str) {
        // ct 为空串 = 请求不带 Content-Type 头（139-B 场景）
        let mut headers = vec![("host".to_string(), "connect.test".to_string())];
        if !ct.is_empty() {
            headers.push(("content-type".into(), ct.into()));
        }
        self.start_req_hdrs(flow, req, headers, path).await;
    }

    async fn start_req_hdrs(
        &self,
        flow: u64,
        req: u64,
        headers: Vec<(String, String)>,
        path: &str,
    ) {
        let flow = FlowId(flow);
        self.sink
            .emit_async(SinkEvent::Flow(ObsEvent::FlowStart {
                flow: FlowMeta {
                    flow,
                    pid: Some(42),
                    process_name: Some("probe".into()),
                    destination: "connect.test:443".into(),
                    scheme: "https".into(),
                    alpn: Some("h2".into()),
                },
            }))
            .await;
        self.sink
            .emit_async(SinkEvent::Http(HttpObsEvent::RequestStart {
                flow,
                req,
                method: "POST".into(),
                path: path.into(),
                headers,
                scheme: "https".into(),
                authority: String::new(),
            }))
            .await;
    }

    async fn req_chunk(&self, flow: u64, req: u64, seq: u64, bytes: Vec<u8>, fin: bool) {
        self.sink
            .emit_async(SinkEvent::Http(HttpObsEvent::RequestChunk {
                flow: FlowId(flow),
                req,
                seq,
                bytes: bytes.into(),
                fin,
            }))
            .await;
    }

    async fn resp_start(&self, flow: u64, req: u64) {
        self.resp_start_ct(flow, req, "application/connect+proto").await;
    }

    async fn resp_start_ct(&self, flow: u64, req: u64, ct: &str) {
        self.sink
            .emit_async(SinkEvent::Http(HttpObsEvent::ResponseStart {
                flow: FlowId(flow),
                req,
                status: 200,
                headers: vec![("content-type".into(), ct.into())],
            }))
            .await;
    }

    async fn resp_chunk(&self, flow: u64, req: u64, seq: u64, bytes: Vec<u8>) {
        self.sink
            .emit_async(SinkEvent::Http(HttpObsEvent::ResponseChunk {
                flow: FlowId(flow),
                req,
                seq,
                bytes: bytes.into(),
            }))
            .await;
    }

    async fn resp_complete(&self, flow: u64, req: u64) {
        self.sink
            .emit_async(SinkEvent::Http(HttpObsEvent::RequestComplete {
                flow: FlowId(flow),
                req,
            }))
            .await;
    }

    async fn flow_end(&self, flow: u64) {
        use llm_inspector_trace_model::{Completeness, EndReason, FlowRecord};
        self.sink
            .emit_async(SinkEvent::Flow(ObsEvent::FlowEnd {
                flow: FlowId(flow),
                record: FlowRecord {
                    end_reason: EndReason::Eof,
                    completeness: Completeness::Complete,
                },
            }))
            .await;
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open_with_flags(
            self.dir.path().join("traces.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
    }

    /// 等 calls 表出现 ≥want 行且已结案（call_end 落库）
    async fn settle(&self, want: i64) {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("warn,llm_inspector_dialect_js=debug,llm_inspector_transport=debug")
            .with_test_writer()
            .try_init();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let n: i64 = self
                .db()
                .query_row(
                    "SELECT COUNT(*) FROM calls WHERE response_blob_ref IS NOT NULL AND response_blob_ref != ''",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if n >= want || std::time::Instant::now() > deadline {
                return;
            }
        }
    }

    /// (request_head_json, 响应 blob 文本, stop_reason, delta)
    fn call_rows(&self) -> Vec<(String, String, String, String)> {
        let db = self.db();
        let mut st = db
            .prepare(
                "SELECT COALESCE(request_head_json,''), response_blob_ref, COALESCE(stop_reason,''), COALESCE(delta,'')
                 FROM calls ORDER BY ts_ms, id",
            )
            .unwrap();
        let rows: Vec<(String, Option<String>, String, String)> = st
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        rows.into_iter()
            .map(|(h, blob, stop, delta)| {
                let resp = blob
                    .map(|b| {
                        std::fs::read_to_string(self.dir.path().join("blobs").join(b)).unwrap()
                    })
                    .unwrap_or_default();
                (h, resp, stop, delta)
            })
            .collect()
    }

    fn content_blob(&self, id: &str) -> String {
        // blob 文件名就是 contentId 本身（无扩展名，canonical JSON 文本）
        let p = self.dir.path().join("blobs").join(id);
        std::fs::read_to_string(p).unwrap()
    }
}

/// H1+H2 全链路：二进制保真 + 响应开始后的上行帧 + fin。
/// 请求帧含全部 256 字节值（Latin-1 往返无损）；响应两帧同块 + EndStream 尾帧跨块。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_fidelity_and_bidirectional_frames() {
    let r = rig().await;
    // 请求帧0：0..=255 全字节值（有损 UTF-8 会把 >=0x80 的非法序列变替换符）
    let payload: Vec<u8> = (0..=255u8).collect();
    let req0 = frame(0, &payload);
    r.start_req(1, 1, "application/connect+proto").await;
    // 跨块：帧头与载荷拆开喂
    r.req_chunk(1, 1, 0, req0[..3].to_vec(), false).await;
    r.req_chunk(1, 1, 1, req0[3..].to_vec(), false).await;
    r.resp_start(1, 1).await;

    // 响应开始后的上行帧（136 号实测 +14 帧的场景）：两帧 + fin
    let up1 = frame(0, b"\x01\x02up-after-response\xff");
    let up2 = frame(0, b"\x80\x81more");
    let mut ups = up1.clone();
    ups.extend_from_slice(&up2);
    r.req_chunk(1, 1, 2, ups, false).await;
    r.req_chunk(1, 1, 3, Vec::new(), true).await; // 纯 fin

    // 响应：同块两帧（其中一帧帧级 gzip）+ EndStream 尾帧跨块
    let rf1 = frame(0, b"\xfe\x00resp-one");
    let rf2 = frame(1, &gzip(b"resp-two-gz"));
    let mut resp = rf1.clone();
    resp.extend_from_slice(&rf2);
    r.resp_chunk(1, 1, 0, resp).await;
    let end = frame(2, b"{}");
    r.resp_chunk(1, 1, 1, end[..4].to_vec()).await;
    r.resp_chunk(1, 1, 2, end[4..].to_vec()).await;
    r.resp_complete(1, 1).await;
    r.settle(1).await;
    r.flow_end(1).await;

    let rows = r.call_rows();
    if rows.is_empty() || rows[0].1.is_empty() {
        panic!(
            "无记录或未结案 rows={rows:?}。jsonl:\n{}",
            std::fs::read_to_string(r.dir.path().join("obs.jsonl")).unwrap_or_default()
        );
    }
    assert_eq!(rows.len(), 1, "一条 Run 一条记录: {rows:?}");
    let (head, response, stop, delta) = &rows[0];
    let head: serde_json::Value = serde_json::from_str(head).unwrap();
    let extra = &head["extra"];
    // 上行增量：两帧原字节 Latin-1 保真到达（响应开始后的帧不丢）
    let ups = extra["ups"].as_array().unwrap();
    let to_bytes = |s: &str| -> Vec<u8> { s.chars().map(|c| c as u32 as u8).collect() };
    let mut got_up = Vec::new();
    for u in ups {
        got_up.extend_from_slice(&to_bytes(u.as_str().unwrap()));
    }
    let mut want_up = up1.clone();
    want_up.extend_from_slice(&up2);
    assert_eq!(got_up, want_up, "响应开始后的上行帧必须原字节到达");
    assert_eq!(extra["fins"], 1, "请求半关恰好一次");
    // 响应帧：EndStream 尾帧跨块重组后完整
    let resp_v: serde_json::Value = serde_json::from_str(response).unwrap();
    let frames: Vec<Vec<u8>> = resp_v["text"]
        .as_str()
        .unwrap()
        .split('|')
        .map(&to_bytes)
        .collect();
    assert!(frames.contains(&rf1), "同块第一帧");
    assert!(frames.iter().any(|f| f == &rf2), "帧级 gzip 原样交给 JS");
    assert!(!frames.contains(&end), "EndStream 尾帧驱动结案、不算内容");
    assert_eq!(stop, "done", "EndStream 尾帧驱动结案");
    // 请求 blob：帧0 的 0..=255 全字节值无损（H1 的核心断言）。
    // ur_ blob 的 canonical 内容是 JSON 字符串（带引号），解回来再按 Latin-1 还原字节
    let first_id = delta.split(',').next().unwrap();
    let blob = r.content_blob(first_id);
    let blob_v: serde_json::Value = serde_json::from_str(&blob).unwrap();
    let req_str = blob_v.as_str().unwrap();
    assert_eq!(to_bytes(req_str), req0, "请求体字节保真（Latin-1 契约）");
}

/// 同 flow 两条请求（H2 复用不串话）：各自建会话（会话键 query:sid），各结各账。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_requests_on_one_flow_do_not_mix() {
    let r = rig().await;
    r.start_req_path(7, 1, "application/connect+proto", "/svc/Run?sid=a")
        .await;
    r.req_chunk(7, 1, 0, frame(0, b"first-question"), false).await;
    r.resp_start(7, 1).await;
    r.resp_chunk(7, 1, 0, frame(2, b"{}")).await;
    r.resp_complete(7, 1).await;
    r.settle(1).await;

    r.start_req_path(7, 2, "application/connect+proto", "/svc/Run?sid=b")
        .await;
    r.req_chunk(7, 2, 0, frame(0, b"second-question"), false).await;
    r.resp_start(7, 2).await;
    r.req_chunk(7, 2, 1, frame(0, b"late-up"), false).await;
    r.req_chunk(7, 2, 2, Vec::new(), true).await;
    r.resp_chunk(7, 2, 0, frame(2, b"{}")).await;
    r.resp_complete(7, 2).await;
    r.settle(2).await;
    r.flow_end(7).await;

    let rows = r.call_rows();
    assert_eq!(rows.len(), 2, "两条请求两条记录: {}", rows.len());
    // 第二条的上行增量只属于第二条
    let h2: serde_json::Value = serde_json::from_str(&rows[1].0).unwrap();
    let ups = h2["extra"]["ups"].as_array().unwrap();
    assert_eq!(ups.len(), 1);
    assert!(ups[0].as_str().unwrap().contains("late-up"));
    let h1: serde_json::Value = serde_json::from_str(&rows[0].0).unwrap();
    assert!(
        h1["extra"]["ups"].as_array().unwrap().is_empty(),
        "第一条没有响应后上行"
    );
}

/// 文本 content-type 维持现状（回归护栏）：UTF-8 多字节字符不被 Latin-1 打散。
/// 用纯文本 NDJSON 探针——帧头的 len 是字节数，文本路径下 JS 的 .length 是
/// UTF-16 码元数，二者在含多字节字符时不相等，不能拿二进制帧探针混测文本路径。
const TEXT_PROBE: &str = r#"
export function createAccumulator(h) {
  let req = "", acc = "", resp = [], started = false, ended = false;
  function start(ts, flow) {
    if (started) return; started = true;
    h.emit(JSON.stringify({ type: "call_start", callId: "t-1", tsStart: ts,
      flowId: flow, model: "probe-text", prompts: [req] }));
  }
  function end(ts, reason) {
    if (!started || ended) return; ended = true;
    h.emit(JSON.stringify({ type: "call_end", callId: "t-1", tsEnd: ts,
      text: resp.join("|"), stopReason: reason }));
  }
  function drain(ts) {
    let i;
    while ((i = acc.indexOf("\n")) >= 0) {
      const line = acc.slice(0, i); acc = acc.slice(i + 1);
      if (line.indexOf('"done":true') >= 0) { end(ts, "done"); return; }
      resp.push(line);
    }
  }
  return {
    onRequest(ev) { req = ev.body; },
    onResponseChunk(ev) { start(ev.ts, ev.flowId); acc += ev.chunk; drain(ev.ts); },
    onFlowClose(ev) { end(ev.ts, "flow_close"); },
    onTick(ev) {},
    onSessionEnd(ev) { end(ev.ts, "interrupted"); },
  };
}
"#;

/// rig 变体：文本探针 + 会话键 flow（URL 无 query 参数的真实场景）
async fn rig_flow() -> Rig {
    rig_with(TEXT_PROBE, "flow").await
}

/// 文本路径回归：UTF-8 多字节字符不被 Latin-1 打散。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_content_type_keeps_utf8_path() {
    let r = rig_flow().await;
    r.start_req(9, 1, "application/json").await;
    r.req_chunk(9, 1, 0, "{\"q\":\"你好，记忆引擎\"}".as_bytes().to_vec(), false).await;
    r.resp_start_ct(9, 1, "application/json").await;
    r.resp_chunk(9, 1, 0, "{\"text\":\"回答✓\"}\n".as_bytes().to_vec()).await;
    r.resp_chunk(9, 1, 1, "{\"done\":true}\n".as_bytes().to_vec()).await;
    r.resp_complete(9, 1).await;
    r.settle(1).await;
    r.flow_end(9).await;

    let rows = r.call_rows();
    assert_eq!(rows.len(), 1);
    let resp: serde_json::Value = serde_json::from_str(&rows[0].1).unwrap();
    assert_eq!(
        resp["text"].as_str().unwrap(),
        "{\"text\":\"回答✓\"}",
        "文本路径 UTF-8 明文原样到达（不被 Latin-1 打散）"
    );
    assert_eq!(rows[0].2, "done");
    let blob = r.content_blob(rows[0].3.split(',').next().unwrap());
    let blob_v: serde_json::Value = serde_json::from_str(&blob).unwrap();
    assert_eq!(
        blob_v.as_str().unwrap(),
        "{\"q\":\"你好，记忆引擎\"}",
        "文本请求体不被 Latin-1 打散"
    );
}

// ――― 139 号：宿主缺口的红测试（#[ignore] 挂起，修一项摘一个）―――
// 这些用例断言的是"应有行为"，当前宿主实现不满足——按用户裁定跳过修复、
// 先把失败情形钉死成可复跑的测试。复跑：cargo test --test connect_binary_replay -- --ignored

/// 139-A（138 §3.2）：同 flow 先后两条 RPC、URL 无会话参数（Grok Run 真实形态：
/// /agent.v1.AgentService/Run 无 query）。会话键只能落 flow → 两条 RPC 共享一个
/// JS 累加器。宿主必须给 onRequest / onResponseChunk 带 reqSeq，并在单请求结束
/// （RequestComplete）时派 onRequestComplete——否则第一条的 EndStream 会把会话
/// 整个结掉，第二条无处可去；无尾帧（取消）时更是永远等不到收尾。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_flow_two_rpcs_no_query_need_reqseq() {
    let r = rig_with(SEQ_PROBE, "flow").await;
    // 第一条 RPC：完整走完（含 EndStream）
    r.start_req(11, 1, "application/connect+proto").await;
    r.req_chunk(11, 1, 0, frame(0, b"rpc-one"), false).await;
    r.resp_start(11, 1).await;
    r.resp_chunk(11, 1, 0, frame(0, b"answer-one")).await;
    r.resp_chunk(11, 1, 1, frame(2, b"{}")).await;
    r.resp_complete(11, 1).await;
    r.settle(1).await;

    // 第二条 RPC：同 flow 同 URL，无 EndStream（模拟取消），靠 RequestComplete 收尾
    r.start_req(11, 2, "application/connect+proto").await;
    r.req_chunk(11, 2, 0, frame(0, b"rpc-two"), false).await;
    r.resp_start(11, 2).await;
    r.resp_chunk(11, 2, 0, frame(0, b"answer-two")).await;
    r.resp_complete(11, 2).await;
    r.settle(2).await;
    r.flow_end(11).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let rows = r.call_rows();
    assert_eq!(rows.len(), 2, "两条 RPC 各一条记录（当前宿主做不到）: {rows:?}");
    let v1: serde_json::Value = serde_json::from_str(&rows[0].1).unwrap();
    let v2: serde_json::Value = serde_json::from_str(&rows[1].1).unwrap();
    let to_bytes = |s: &str| -> Vec<u8> { s.chars().map(|c| c as u32 as u8).collect() };
    assert_eq!(to_bytes(v1["text"].as_str().unwrap()), frame(0, b"answer-one"));
    assert_eq!(to_bytes(v2["text"].as_str().unwrap()), frame(0, b"answer-two"));
    // 第二条无 EndStream：必须由 onRequestComplete 收尾，而非 flow_close/idle
    assert_eq!(rows[1].2, "req_complete", "无尾帧的 RPC 靠单请求结束事件收尾");
    let blob = r.content_blob(rows[1].3.split(',').next().unwrap());
    let blob_v: serde_json::Value = serde_json::from_str(&blob).unwrap();
    assert_eq!(
        to_bytes(blob_v.as_str().unwrap()),
        frame(0, b"rpc-two"),
        "第二条的 prompts 不能混入第一条的请求体"
    );
}

/// 139-B（138 §3.3 前半）：请求不带 Content-Type（或标错成文本），只有响应头是
/// application/connect+proto。binary_body 只看请求头 → 响应二进制走有损 UTF-8，
/// 帧头/载荷字节被打成 U+FFFD，Latin-1 契约破坏。应按响应自己的 CT 判二进制。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn binary_response_without_request_content_type() {
    let r = rig().await;
    r.start_req_path(13, 1, "", "/svc/Run?sid=nc").await; // 无 Content-Type 头
    let payload: Vec<u8> = (0..=255u8).collect();
    r.req_chunk(13, 1, 0, frame(0, &payload), false).await;
    r.resp_start(13, 1).await; // 响应头 connect+proto（rig 默认）
    let rf = frame(0, &payload);
    r.resp_chunk(13, 1, 0, rf.clone()).await;
    r.resp_chunk(13, 1, 1, frame(2, b"{}")).await;
    r.resp_complete(13, 1).await;
    r.settle(1).await;
    r.flow_end(13).await;

    let rows = r.call_rows();
    assert_eq!(rows.len(), 1, "应有一条结案记录: {rows:?}");
    let resp: serde_json::Value = serde_json::from_str(&rows[0].1).unwrap();
    let to_bytes = |s: &str| -> Vec<u8> { s.chars().map(|c| c as u32 as u8).collect() };
    // payload 含 0..=255（包括 '|' = 0x7c），不能用 split('|')；本用例只有 1 帧数据帧，直接比全量字节
    assert_eq!(
        to_bytes(resp["text"].as_str().unwrap()),
        rf,
        "响应二进制必须 Latin-1 保真（当前被 UTF-8 打散）"
    );
}

/// 139-C（138 §3.3 后半）：请求带 HTTP Content-Encoding: gzip 的双向流。
/// ResponseStart 时 dialect_req_dec 新建空解码器，未喂入此前已收到的 gzip 头
/// → 响应开始后的上行增量解码必失败（缺魔数），后续上行帧全部丢失。
/// 修法：新建请求解码器时先 replay 已收的 request_body 压缩字节。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gzipped_request_bidi_upstream_after_response() {
    let r = rig().await;
    let head = frame(0, b"gz-head");
    let up = frame(0, b"gz-up-after-response");
    let mut plain = head.clone();
    plain.extend_from_slice(&up);
    // 整个请求体是一条 gzip 流：响应开始前发前半，响应开始后发后半
    let comp = gzip(&plain);
    let cut = comp.len() / 2;
    r.start_req_hdrs(
        15,
        1,
        vec![
            ("host".into(), "connect.test".into()),
            ("content-type".into(), "application/connect+proto".into()),
            ("content-encoding".into(), "gzip".into()),
        ],
        "/svc/Run?sid=gz",
    )
    .await;
    r.req_chunk(15, 1, 0, comp[..cut].to_vec(), false).await;
    r.resp_start(15, 1).await;
    r.req_chunk(15, 1, 1, comp[cut..].to_vec(), false).await;
    r.req_chunk(15, 1, 2, Vec::new(), true).await;
    r.resp_chunk(15, 1, 0, frame(2, b"{}")).await;
    r.resp_complete(15, 1).await;
    r.settle(1).await;
    r.flow_end(15).await;

    let rows = r.call_rows();
    assert_eq!(rows.len(), 1, "应有一条结案记录: {rows:?}");
    let head_v: serde_json::Value = serde_json::from_str(&rows[0].0).unwrap();
    let to_bytes = |s: &str| -> Vec<u8> { s.chars().map(|c| c as u32 as u8).collect() };
    let ups = head_v["extra"]["ups"].as_array().unwrap();
    let mut got_up = Vec::new();
    for u in ups {
        got_up.extend_from_slice(&to_bytes(u.as_str().unwrap()));
    }
    assert!(!got_up.is_empty(), "响应开始后的上行 gzip 分块必须正常解码到达");
    // 整个请求体是一条 gzip 流，comp[..cut] 的 deflate 块边界可能已经包含第二帧头，
    // 因此验证 onRequest(blob) + onRequestChunk(ups) 拼回后逐字节等于 plain (head + up)
    let blob = r.content_blob(rows[0].3.split(',').next().unwrap());
    let blob_v: serde_json::Value = serde_json::from_str(&blob).unwrap();
    let mut combined = to_bytes(blob_v.as_str().unwrap());
    combined.extend_from_slice(&got_up);
    assert_eq!(combined, plain, "gzip 请求流在响应开始前后的明文拼接必须无损");
    assert_eq!(head_v["extra"]["fins"], 1);
}