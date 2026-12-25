//! 107 号：路由表驱动的观测循环端到端。走真实的观测器（`spawn_observer_with_store`）+ 临时库，
//! 从事件口喂请求-响应交换，断言三张表里落了什么。
//!
//! - 命中 `ignore`：不建 tracker，三张表都不落
//! - 没命中规则的普通 GET：照旧按未知流量采样
//! - 方言路由独占：调用由方言产出，不再往 `unknown_samples` 双写
//! - 停用的方言路由：没有引擎，请求按 auto 处理
//! - 热重载：`routing::poll` 换掉观察者手里的表，下一条请求就按新表走

use std::sync::{Arc, RwLock};

use llm_inspector_runtime_config::{
    RouteMatch, RouteRule, RouteTarget, RoutesConfig, StandardProtocol, atomic_write, routes_path,
};
use llm_inspector_trace_model::{FlowId, FlowMeta, HttpObsEvent, ObsEvent};
use llm_inspector_trace_store::remote::StoreEndpoint;
use llm_inspector_trace_store::{Store, StoreConfig};
use llm_inspector_transport::observe::v4::{SharedV4, V4Dialect, V4Dispatcher};
use llm_inspector_transport::observe::{ObsSink, SinkEvent, spawn_observer_with_store};
use llm_inspector_transport::routing::{SharedRoutes, Watch, poll, shared_routes};

const PROBE: &str = r#"
export function createAccumulator(h) {
  let id = 0, ended = false;
  return {
    onRequest(ev) { id++; ended = false; h.emit(JSON.stringify({ type: "call_start", callId: "p-" + id,
      tsStart: ev.ts, flowId: ev.flowId, model: "probe", prompts: ["hi"] })); },
    onResponseChunk(ev) { if (ended) return; ended = true;
      h.emit(JSON.stringify({ type: "call_end", callId: "p-" + id, tsEnd: ev.ts, text: "ok" })); },
  };
}
"#;

struct Rig {
    dir: tempfile::TempDir,
    store: StoreEndpoint,
    sink: ObsSink,
    observer: tokio::task::JoinHandle<()>,
    routes: SharedRoutes,
    v4: SharedV4,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.observer.abort();
    }
}

fn rule(id: &str, enabled: bool, m: RouteMatch, target: RouteTarget) -> RouteRule {
    RouteRule {
        id: id.into(),
        enabled,
        note: None,
        r#match: m,
        target,
        conversation_key: None,
        source: None,
        provider: None,
    }
}

fn probe_rule(enabled: bool) -> RouteRule {
    RouteRule {
        provider: Some("probe".into()),
        ..rule(
            "probe",
            enabled,
            RouteMatch {
                hosts: vec!["probe.test".into()],
                methods: vec!["POST".into()],
                path_prefix: Some("/v2/chat/completions".into()),
                ..Default::default()
            },
            RouteTarget::Dialect("probe".into()),
        )
    }
}

/// 默认路由表前面插一条方言路由，按表起引擎
async fn rig(routes: RoutesConfig, with_engine: bool) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = StoreEndpoint::Local(Store::open_with(dir.path(), StoreConfig::default()).unwrap());
    let shared = shared_routes(routes.clone());
    let dialects = if with_engine {
        vec![V4Dialect::start(&probe_rule(true), PROBE).unwrap()]
    } else {
        Vec::new()
    };
    let v4: SharedV4 = Arc::new(RwLock::new(V4Dispatcher::new(dialects)));
    let (rx, sink) = ObsSink::new(4096);
    let observer = spawn_observer_with_store(
        rx,
        None,
        store.clone(),
        Some(Arc::clone(&v4)),
        Arc::clone(&shared),
        None,
    )
    .unwrap();
    Rig {
        dir,
        store,
        sink,
        observer,
        routes: shared,
        v4,
    }
}

impl Rig {
    /// 一次完整的请求-响应交换（响应是 Chat 形状的事件流）
    async fn exchange(&self, flow: u64, method: &str, host: &str, path: &str, body: &str) {
        self.exchange_with(flow, method, host, path, body, CHAT_SSE)
            .await;
    }

    /// `resp`：响应体（事件流）；空 = 不发响应体
    async fn exchange_with(
        &self,
        flow: u64,
        method: &str,
        host: &str,
        path: &str,
        body: &str,
        resp: &str,
    ) {
        let flow = FlowId(flow);
        let http = |ev: HttpObsEvent| SinkEvent::Http(ev);
        let headers = vec![
            ("host".to_string(), host.to_string()),
            ("content-type".to_string(), "application/json".to_string()),
        ];
        self.sink
            .emit_async(SinkEvent::Flow(ObsEvent::FlowStart {
                flow: FlowMeta {
                    flow,
                    pid: Some(42),
                    process_name: Some("/Applications/Probe.app/Contents/MacOS/Probe".into()),
                    destination: host.into(),
                    scheme: "https".into(),
                    alpn: None,
                },
            }))
            .await;
        self.sink
            .emit_async(http(HttpObsEvent::RequestStart {
                flow,
                req: 1,
                method: method.into(),
                path: path.into(),
                headers,
                scheme: "https".into(),
                authority: String::new(),
            }))
            .await;
        if !body.is_empty() {
            self.sink
                .emit_async(http(HttpObsEvent::RequestChunk {
                    flow,
                    req: 1,
                    seq: 0,
                    bytes: bytes::Bytes::copy_from_slice(body.as_bytes()),
                    fin: false,
                }))
                .await;
        }
        self.sink
            .emit_async(http(HttpObsEvent::ResponseStart {
                flow,
                req: 1,
                status: 200,
                headers: vec![("content-type".to_string(), "text/event-stream".into())],
            }))
            .await;
        if !resp.is_empty() {
            self.sink
                .emit_async(http(HttpObsEvent::ResponseChunk {
                    flow,
                    req: 1,
                    seq: 0,
                    bytes: bytes::Bytes::copy_from_slice(resp.as_bytes()),
                }))
                .await;
        }
        self.sink
            .emit_async(http(HttpObsEvent::RequestComplete { flow, req: 1 }))
            .await;
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open_with_flags(
            self.dir.path().join("traces.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
    }

    /// 三张表的行数：(calls, generic_calls, unknown_samples)
    fn counts(&self) -> (i64, i64, i64) {
        let db = self.db();
        let n = |t: &str| -> i64 {
            db.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
                .unwrap_or(0)
        };
        (n("calls"), n("generic_calls"), n("unknown_samples"))
    }

    /// 等到 calls 表达到 `want` 行（或超时）；要断言"什么都不落"时传 0 只等一小会儿
    async fn settle(&self, want: i64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        loop {
            let idle = std::time::Instant::now() + std::time::Duration::from_millis(350);
            while std::time::Instant::now() < idle {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            if self.counts().0 >= want || std::time::Instant::now() > deadline {
                return;
            }
        }
    }
}

fn chat_body() -> &'static str {
    r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"stream":true}"#
}

const CHAT: &str = "OpenAiChatCompletions";
const CHAT_SSE: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";
const RESPONSES_SSE: &str = "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\",\"status\":\"in_progress\"}}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"output\":[]}}\n\n";
const ANTHROPIC_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"role\":\"assistant\",\"content\":[]}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ignore_rule_skips_tracking_entirely() {
    let r = rig(RoutesConfig::builtin_default(), false).await;
    // 数 token 的辅助接口：路径命中 ignore，请求体是合法的 Chat 形状也不记
    r.exchange(
        1,
        "POST",
        "api.anthropic.com",
        "/v1/messages/count_tokens",
        chat_body(),
    )
    .await;
    r.exchange(
        2,
        "POST",
        "api.openai.com",
        "/v1/responses/resp_1/cancel",
        "{}",
    )
    .await;
    r.settle(0).await;
    assert_eq!(r.counts(), (0, 0, 0), "ignore：不建 tracker，三张表都不落");
    // 同一个主机上的正常调用照记
    r.exchange(
        3,
        "POST",
        "api.openai.com",
        "/v1/chat/completions",
        chat_body(),
    )
    .await;
    r.settle(1).await;
    let (calls, _, unknown) = r.counts();
    assert_eq!((calls, unknown), (1, 0));
    let provider: String = r
        .db()
        .query_row("SELECT provider FROM calls", [], |x| x.get(0))
        .unwrap();
    assert_eq!(provider, CHAT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unmatched_requests_are_sampled_as_before() {
    let r = rig(RoutesConfig::builtin_default(), false).await;
    r.exchange(1, "GET", "example.com", "/index.html", "").await;
    r.settle(0).await;
    assert_eq!(
        r.counts(),
        (0, 0, 1),
        "没命中规则的普通 GET：按未知流量采样"
    );
    // 命中了 auto 但请求体不像 LLM：同样归未知
    r.exchange(
        2,
        "POST",
        "portal.example.com",
        "/api/login",
        r#"{"username":"a","password":"b"}"#,
    )
    .await;
    r.settle(0).await;
    assert_eq!(r.counts(), (0, 0, 2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dialect_route_is_exclusive_and_not_double_written() {
    let mut routes = RoutesConfig::builtin_default();
    routes.routes.insert(0, probe_rule(true));
    let r = rig(routes, true).await;
    r.exchange(
        1,
        "POST",
        "probe.test",
        "/v2/chat/completions",
        "opaque=probe-payload",
    )
    .await;
    r.settle(1).await;
    let (calls, generic, unknown) = r.counts();
    assert_eq!(
        (calls, generic, unknown),
        (1, 0, 0),
        "方言独占：调用由方言产出，不再往 unknown_samples 双写"
    );
    let db = r.db();
    let (provider, source, api): (String, String, String) = db
        .query_row(
            "SELECT c.provider, c.source, json_extract(c.request_head_json, '$.api') FROM calls c",
            [],
            |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (provider.as_str(), source.as_str(), api.as_str()),
        ("probe", "", "dialect:probe")
    );
    // 它后面的 auto 规则没机会接手：否则同一次请求会再落一行标准调用
    assert_eq!(calls, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_dialect_route_has_no_engine() {
    let mut routes = RoutesConfig::builtin_default();
    routes.routes.insert(0, probe_rule(false));
    // 停用的路由不起引擎——装配出来的转发器是空的
    let r = rig(routes, false).await;
    assert!(r.v4.read().unwrap().is_empty());
    // 这条请求落到后面的 auto：请求体是 Chat 形状，按标准协议记
    r.exchange(1, "POST", "probe.test", "/v2/chat/completions", chat_body())
        .await;
    r.settle(1).await;
    let (calls, _, unknown) = r.counts();
    assert_eq!((calls, unknown), (1, 0));
    let provider: String = r
        .db()
        .query_row("SELECT provider FROM calls", [], |x| x.get(0))
        .unwrap();
    assert_eq!(provider, CHAT, "没有方言引擎，不会落成方言调用");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poll_swaps_the_table_under_the_observer() {
    // 开局：这个网关被忽略
    let mut routes = RoutesConfig::builtin_default();
    routes.routes.insert(
        0,
        rule(
            "mute-gw",
            true,
            RouteMatch {
                hosts: vec!["gw.example.com".into()],
                ..Default::default()
            },
            RouteTarget::Ignore,
        ),
    );
    let r = rig(routes, false).await;
    r.exchange(
        1,
        "POST",
        "gw.example.com",
        "/v1/chat/completions",
        chat_body(),
    )
    .await;
    r.settle(0).await;
    assert_eq!(r.counts(), (0, 0, 0), "开局被 ignore");

    // 用户把这条规则停用并落盘 → poll 应用新表 → 下一条请求就按新表走
    let mut edited = (**r.routes.read().unwrap()).clone();
    edited.version += 1;
    edited.routes[0].enabled = false;
    atomic_write(
        &routes_path(r.dir.path()),
        &serde_json::to_string(&edited).unwrap(),
    )
    .unwrap();
    let mut watch = Watch::default();
    assert!(
        poll(r.dir.path(), &r.routes, &r.v4, &mut watch),
        "文件变了：重新应用"
    );
    assert!(
        !poll(r.dir.path(), &r.routes, &r.v4, &mut watch),
        "没再变：不动"
    );

    r.exchange(
        2,
        "POST",
        "gw.example.com",
        "/v1/chat/completions",
        chat_body(),
    )
    .await;
    r.settle(1).await;
    let (calls, _, unknown) = r.counts();
    assert_eq!((calls, unknown), (1, 0));
    let provider: String = r
        .db()
        .query_row("SELECT provider FROM calls", [], |x| x.get(0))
        .unwrap();
    assert_eq!(provider, CHAT);

    // 回执写给 UI：版本号与方言状态
    let applied: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(llm_inspector_runtime_config::routes_applied_path(
            r.dir.path(),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(applied["version"], edited.version);
    assert!(applied["dialects"].is_array());
    // 配置文件被改坏：内存里维持上一版
    std::fs::write(routes_path(r.dir.path()), "{ broken").unwrap();
    assert!(poll(r.dir.path(), &r.routes, &r.v4, &mut watch));
    assert_eq!(r.routes.read().unwrap().version, edited.version);
}

/// 路由写明单一协议时，多态网关上的请求仍按请求体的硬结构纠偏
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_protocol_route_follows_request_hard_structure() {
    let mut routes = RoutesConfig::builtin_default();
    routes.routes.insert(
        0,
        rule(
            "gw-chat",
            true,
            RouteMatch {
                hosts: vec!["poly.example.com".into()],
                methods: vec!["POST".into()],
                ..Default::default()
            },
            RouteTarget::Single(StandardProtocol::OpenAiChat),
        ),
    );
    let r = rig(routes, false).await;
    // 同一个 URL 上发的是 Responses 形状：路由说是 chat，以请求体为准，input 整块不丢
    r.exchange_with(
        1,
        "POST",
        "poly.example.com",
        "/v1/anything",
        r#"{"model":"o","input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]}]}"#,
        RESPONSES_SSE,
    )
    .await;
    r.settle(1).await;
    let (provider, api): (String, String) = r
        .db()
        .query_row(
            "SELECT provider, json_extract(request_head_json, '$.api') FROM calls",
            [],
            |x| Ok((x.get(0)?, x.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (provider.as_str(), api.as_str()),
        ("OpenAiResponses", "openai-responses")
    );
}

/// 自愈：请求侧线索全无、路由把协议配错（Anthropic 兼容网关配成了 chat），
/// 响应的头几个字节认得出真协议 → 换解析器，回答不被喂错，落库的提供方一并改正
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn response_head_heals_a_misconfigured_route() {
    let mut routes = RoutesConfig::builtin_default();
    routes.routes.insert(
        0,
        rule(
            "gw-wrong",
            true,
            RouteMatch {
                hosts: vec!["legacy.example.com".into()],
                methods: vec!["POST".into()],
                ..Default::default()
            },
            RouteTarget::Single(StandardProtocol::OpenAiChat),
        ),
    );
    let r = rig(routes, false).await;
    r.exchange_with(
        1,
        "POST",
        "legacy.example.com",
        "/api/v4/chat",
        // 模型名不带 claude、没有 anthropic 头、路径也没有倾向：请求侧只能听路由的（chat）
        r#"{"model":"legacy-x","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#,
        ANTHROPIC_SSE,
    )
    .await;
    r.settle(1).await;
    let (provider, stop): (String, Option<String>) = r
        .db()
        .query_row("SELECT provider, stop_reason FROM calls", [], |x| {
            Ok((x.get(0)?, x.get(1)?))
        })
        .unwrap();
    assert_eq!(provider, "AnthropicMessages", "以响应为准");
    assert_eq!(stop.as_deref(), Some("end_turn"), "回答由对的解析器解出来");
}
