//! 112 号：HTTP 内容编码由观测底座统一解开，上层只看明文。
//!
//! 走真实的观测器（`spawn_observer_with_store`）+ 临时库，从事件口喂压缩过的请求和响应：
//! 1. 供应商识别看的是解码后的请求体（路径不认识、请求体远大于 8KB）；
//! 2. JS 方言拿到的请求体和每个响应分块都是明文。
//!
//! 五种编码各跑一遍：不压缩、gzip、zstd、br、deflate。

use std::io::{Read, Write};

use bytes::Bytes;
use llm_inspector_dialect_js::scan_dialects_dir;
use llm_inspector_runtime_config::{RouteMatch, RouteRule, RouteTarget, RoutesConfig};
use llm_inspector_trace_model::{FlowId, FlowMeta, HttpObsEvent, ObsEvent};
use llm_inspector_trace_store::remote::StoreEndpoint;
use llm_inspector_trace_store::{Store, StoreConfig};
use llm_inspector_transport::observe::v4::SharedV4;
use llm_inspector_transport::observe::{
    ObsSink, SinkEvent, V4Dialect, V4Dispatcher, spawn_observer_with_store,
};
use rusqlite::Connection;

const FLOW: u64 = 7;
const CHUNK: usize = 1000; // 压缩字节按这个大小切块（跨压缩块边界）

#[derive(Clone, Copy, Debug, PartialEq)]
enum Enc {
    Identity,
    Gzip,
    Zstd,
    Br,
    Deflate,
}

const ALL: [Enc; 5] = [Enc::Identity, Enc::Gzip, Enc::Zstd, Enc::Br, Enc::Deflate];

impl Enc {
    fn header(self) -> Option<&'static str> {
        match self {
            Enc::Identity => None,
            Enc::Gzip => Some("gzip"),
            Enc::Zstd => Some("zstd"),
            Enc::Br => Some("br"),
            Enc::Deflate => Some("deflate"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Enc::Identity => "identity",
            Enc::Gzip => "gzip",
            Enc::Zstd => "zstd",
            Enc::Br => "br",
            Enc::Deflate => "deflate",
        }
    }

    fn compress(self, plain: &[u8]) -> Vec<u8> {
        match self {
            Enc::Identity => plain.to_vec(),
            Enc::Gzip => {
                let mut e = flate2::write::GzEncoder::new(Vec::new(), Default::default());
                e.write_all(plain).unwrap();
                e.finish().unwrap()
            }
            Enc::Deflate => {
                let mut e = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
                e.write_all(plain).unwrap();
                e.finish().unwrap()
            }
            Enc::Zstd => {
                let mut e = zstd::Encoder::new(Vec::new(), 3).unwrap();
                e.write_all(plain).unwrap();
                e.finish().unwrap()
            }
            Enc::Br => {
                let mut r = brotli::CompressorReader::new(std::io::Cursor::new(plain), 4096, 5, 22);
                let mut out = Vec::new();
                r.read_to_end(&mut out).unwrap();
                out
            }
        }
    }
}

/// 伪随机十六进制填充：压缩后仍有几十块，不会塌成几十字节
fn padding(n: usize) -> String {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut s = String::with_capacity(n);
    while s.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.push_str(&format!("{x:016x}"));
    }
    s.truncate(n);
    s
}

fn request_plain() -> String {
    // 与 Work Buddy 同形：OpenAI 兼容网关的请求体，解压后远大于 8KB
    format!(
        r#"{{"model":"m","messages":[{{"role":"system","content":"{}"}},{{"role":"user","content":"在不？"}}],"stream":true,"stream_options":{{"include_usage":true}},"tools":[{{"type":"function","function":{{"name":"f","parameters":{{}}}}}}]}}"#,
        padding(30_000)
    )
}

fn response_plain() -> String {
    let chunk = |delta: &str, finish: Option<&str>| {
        let finish = finish.unwrap_or("null");
        format!(
            "data: {{\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"system_fingerprint\":\"{}\",\"choices\":[{{\"index\":0,\"delta\":{delta},\"finish_reason\":{finish}}}]}}\n\n",
            padding(3000)
        )
    };
    let usage = "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n";
    format!(
        "{}{}{}data: [DONE]\n\n",
        chunk(r#"{"role":"assistant","content":"在的"}"#, None),
        chunk("{}", Some("\"stop\"")),
        usage
    )
}

fn hdr(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn chunks(bytes: &[u8]) -> Vec<Bytes> {
    bytes.chunks(CHUNK).map(Bytes::copy_from_slice).collect()
}

/// 方言用例的路由：probe.test 上的请求交给方言 probe（身份信息由路由给）
fn probe_routes() -> RoutesConfig {
    let mut routes = RoutesConfig::builtin_default();
    routes.routes.insert(
        0,
        RouteRule {
            id: "probe".into(),
            enabled: true,
            note: None,
            r#match: RouteMatch {
                hosts: vec!["probe.test".into()],
                methods: vec!["POST".into()],
                path_prefix: Some("/v2/chat/completions".into()),
                ..Default::default()
            },
            target: RouteTarget::Dialect("probe".into()),
            conversation_key: None,
            source: Some("probe.test".into()),
            provider: Some("probe".into()),
        },
    );
    routes
}

/// 一次完整的请求-响应交换：喂进观测器，等库里出现 `want` 行后收尾并返回只读连接。
async fn exchange(
    v4: Option<SharedV4>,
    routes: llm_inspector_transport::routing::SharedRoutes,
    host: &str,
    req_enc: Enc,
    resp_enc: Enc,
    want: usize,
) -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let store = StoreEndpoint::Local(Store::open_with(dir.path(), StoreConfig::default()).unwrap());
    let (rx, sink) = ObsSink::new(4096);
    let observer = spawn_observer_with_store(rx, None, store.clone(), v4, routes, None).unwrap();
    let flow = FlowId(FLOW);
    let http = |ev: HttpObsEvent| SinkEvent::Http(ev);

    let mut req_headers = hdr(&[("host", host), ("content-type", "application/json")]);
    if let Some(v) = req_enc.header() {
        req_headers.extend(hdr(&[("content-encoding", v)]));
    }
    sink.emit_async(SinkEvent::Flow(ObsEvent::FlowStart {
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
    sink.emit_async(http(HttpObsEvent::RequestStart {
        flow,
        req: 1,
        method: "POST".into(),
        path: "/v2/chat/completions".into(),
        headers: req_headers,
        scheme: "https".into(),
        authority: String::new(),
    }))
    .await;
    for (seq, c) in chunks(&req_enc.compress(request_plain().as_bytes()))
        .into_iter()
        .enumerate()
    {
        sink.emit_async(http(HttpObsEvent::RequestChunk {
            flow,
            req: 1,
            seq: seq as u64,
            bytes: c,
            fin: false,
        }))
        .await;
    }
    let mut resp_headers = hdr(&[("content-type", "text/event-stream")]);
    if let Some(v) = resp_enc.header() {
        resp_headers.extend(hdr(&[("content-encoding", v)]));
    }
    sink.emit_async(http(HttpObsEvent::ResponseStart {
        flow,
        req: 1,
        status: 200,
        headers: resp_headers,
    }))
    .await;
    for (seq, c) in chunks(&resp_enc.compress(response_plain().as_bytes()))
        .into_iter()
        .enumerate()
    {
        sink.emit_async(http(HttpObsEvent::ResponseChunk {
            flow,
            req: 1,
            seq: seq as u64,
            bytes: c,
        }))
        .await;
    }
    sink.emit_async(http(HttpObsEvent::RequestComplete { flow, req: 1 }))
        .await;

    // JS 引擎是异步的：emit 要等下一次 tick 才被消费。轮询到目标行数**都结案**再收尾——
    // 方言是两段写，call_start 先落一行 Pending，call_end 晚一拍；只等"有行"会在
    // 两拍之间读库（偶发读到没有回答的半截行）。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let n = count_calls(dir.path());
        if n >= want || std::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // 观察者的节拍是 200ms：收尾前再留一拍半，排在后面的 emit（错误计数、收尾）都消费掉
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    drop(sink);
    let _ = observer.await;
    drop(store);
    let conn = Connection::open(dir.path().join("traces.sqlite")).unwrap();
    (dir, conn)
}

/// 已结案的行数（Pending 不算——两段写的第一段落的就是 Pending）
fn count_calls(dir: &std::path::Path) -> usize {
    let Ok(conn) = Connection::open(dir.join("traces.sqlite")) else {
        return 0;
    };
    conn.query_row(
        "SELECT COUNT(*) FROM calls WHERE completeness = 'Complete' AND response_blob_ref IS NOT NULL",
        [],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0) as usize
}

/// (provider, model, delta, response_blob_ref)，按行序
fn rows(conn: &Connection) -> Vec<(String, String, Option<String>, Option<String>)> {
    conn.prepare("SELECT provider, model, delta, response_blob_ref FROM calls ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn blob(dir: &tempfile::TempDir, id: &str) -> String {
    std::fs::read_to_string(dir.path().join("blobs").join(id)).unwrap()
}

/// 回答正文，按界面读接口的方式取（标准管道的 chat 快照、方言的统一格式都认）
fn response_text(dir: &tempfile::TempDir, provider: &str, id: &str) -> String {
    use llm_inspector_llm_protocol::canonical::map_response;
    let text = map_response(provider, &blob(dir, id))
        .into_iter()
        .find(|it| it.type_prefix == "rs_")
        .expect("应有回答正文条目")
        .content;
    serde_json::from_str::<String>(&text).unwrap()
}

/// 112 号 Step A：路径不认识（/v2/，层 2 只认 /v1/），靠请求体形状识别。
/// 识别必须看解码后的完整请求体——旧实现读原始字节的前 8KB，五种编码全都认不出来。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_path_detected_after_decoding() {
    for enc in ALL {
        let (dir, conn) = exchange(
            None,
            llm_inspector_transport::routing::shared_routes(RoutesConfig::builtin_default()),
            "wb.test",
            enc,
            enc,
            1,
        )
        .await;
        let rows = rows(&conn);
        assert_eq!(rows.len(), 1, "{}：应识别成模型调用并落一行", enc.name());
        let (provider, model, _, resp) = &rows[0];
        assert_eq!(
            (provider.as_str(), model.as_str()),
            ("OpenAiChatCompletions", "m"),
            "{}",
            enc.name()
        );
        assert_eq!(
            response_text(&dir, provider, resp.as_deref().unwrap()),
            "在的",
            "{}",
            enc.name()
        );
    }
}

/// 112 号 Step B：JS 方言只看明文——它收到的请求体（原样回传落 blob）和拼起来的响应分块，
/// 对四种压缩都必须等于压缩前的原文。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dialect_receives_plaintext_for_every_encoding() {
    let src = tempfile::tempdir().unwrap();
    std::fs::write(
        src.path().join("probe.js"),
        r#"
// 把收到的原样交回宿主：请求体 → rawRequest（落 blob），响应分块拼起来 → text
export function createAccumulator(h) {
  let id = 0, buf = "";
  return {
    onRequest(ev) { id++; buf = ""; h.emit(JSON.stringify({ type: "call_start", callId: "p-" + id, tsStart: ev.ts, flowId: ev.flowId, model: "probe", rawRequest: ev.body })); },
    onResponseChunk(ev) { buf += ev.chunk; if (buf.includes("[DONE]")) h.emit(JSON.stringify({ type: "call_end", callId: "p-" + id, tsEnd: ev.ts, text: buf })); },
  };
}
"#,
    )
    .unwrap();
    // 107 号：URL 规则与落库用的身份都在路由表里，脚本本身不声明
    let routes = probe_routes();
    let source = scan_dialects_dir(src.path()).remove(0).source;
    let v4: SharedV4 = std::sync::Arc::new(std::sync::RwLock::new(V4Dispatcher::new(vec![
        V4Dialect::start(&routes.routes[0], &source).unwrap(),
    ])));
    let routes = llm_inspector_transport::routing::shared_routes(routes);

    for enc in ALL {
        let (dir, conn) =
            exchange(Some(v4.clone()), routes.clone(), "probe.test", enc, enc, 1).await;
        let rows = rows(&conn);
        assert_eq!(rows.len(), 1, "{}：方言应产出一次调用", enc.name());
        let (provider, _, delta, resp) = &rows[0];
        assert_eq!(provider, "probe", "{}", enc.name());
        // 请求：方言拿到的字符串 = 压缩前的请求体（blob 里存的是它的 JSON 字符串字面量）
        let seen = delta.as_deref().unwrap();
        assert!(seen.starts_with("rw_"), "{}", enc.name());
        assert_eq!(
            blob(&dir, seen),
            serde_json::to_string(&request_plain()).unwrap(),
            "{}：方言收到的请求体应是明文",
            enc.name()
        );
        // 响应：方言逐块拼起来的 = 压缩前的响应体
        assert_eq!(
            response_text(&dir, provider, resp.as_deref().unwrap()),
            response_plain(),
            "{}：方言收到的响应分块应是明文",
            enc.name()
        );
    }
}

/// 实录回放（开发机；没有样本则跳过）：Work Buddy 的 gzip 请求（线上 134KB，解压后 443KB）。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "读 ~/.llm-inspector/samples 里的 Work Buddy 样本"]
async fn workbuddy_sample_becomes_a_call() {
    let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join(".llm-inspector/samples");
    let Some(sample) = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.to_string_lossy().contains("www.workbuddy.ai-d12cc981"))
        .max()
    else {
        return;
    };
    let d: serde_json::Value = serde_json::from_slice(&std::fs::read(sample).unwrap()).unwrap();
    // 样本里的头是键值对列表（重名的头会重复出现，比如两条 set-cookie）
    let headers = |v: &serde_json::Value| -> Vec<(String, String)> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| {
                        let p = p.as_array()?;
                        Some((
                            p.first()?.as_str()?.to_string(),
                            p.get(1)?.as_str().unwrap_or_default().to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let decode = |k: &str| -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(d[k]["body_b64"].as_str().unwrap_or_default())
            .unwrap_or_default()
    };

    let tmp = tempfile::tempdir().unwrap();
    let store = StoreEndpoint::Local(Store::open_with(tmp.path(), StoreConfig::default()).unwrap());
    let (rx, sink) = ObsSink::new(8192);
    let observer = spawn_observer_with_store(
        rx,
        None,
        store.clone(),
        None,
        llm_inspector_transport::routing::shared_routes(RoutesConfig::builtin_default()),
        None,
    )
    .unwrap();
    let flow = FlowId(FLOW);
    sink.emit_async(SinkEvent::Http(HttpObsEvent::RequestStart {
        flow,
        req: 1,
        method: "POST".into(),
        path: "/v2/chat/completions".into(),
        headers: headers(&d["request"]["headers"]),
        scheme: "https".into(),
        authority: String::new(),
    }))
    .await;
    for (seq, c) in chunks(&decode("request")).into_iter().enumerate() {
        sink.emit_async(SinkEvent::Http(HttpObsEvent::RequestChunk {
            flow,
            req: 1,
            seq: seq as u64,
            bytes: c,
            fin: false,
        }))
        .await;
    }
    sink.emit_async(SinkEvent::Http(HttpObsEvent::ResponseStart {
        flow,
        req: 1,
        status: d["response"]["status"].as_u64().unwrap_or(200) as u16,
        headers: headers(&d["response"]["headers"]),
    }))
    .await;
    for (seq, c) in chunks(&decode("response")).into_iter().enumerate() {
        sink.emit_async(SinkEvent::Http(HttpObsEvent::ResponseChunk {
            flow,
            req: 1,
            seq: seq as u64,
            bytes: c,
        }))
        .await;
    }
    sink.emit_async(SinkEvent::Http(HttpObsEvent::RequestComplete {
        flow,
        req: 1,
    }))
    .await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while count_calls(tmp.path()) < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    drop(sink);
    let _ = observer.await;
    drop(store);
    let conn = Connection::open(tmp.path().join("traces.sqlite")).unwrap();
    let rows = rows(&conn);
    assert_eq!(rows.len(), 1, "Work Buddy 的模型请求应落一行");
    assert_eq!(rows[0].0, "OpenAiChatCompletions");
    assert_eq!(rows[0].1, "auto", "请求里的 model 原样记录");
    let text = response_text(&tmp, &rows[0].0, rows[0].3.as_deref().unwrap());
    assert!(!text.is_empty(), "回答正文不应为空");
    let head: String = text.chars().take(120).collect();
    println!(
        "Work Buddy 回答（{} 字）开头：{}",
        text.chars().count(),
        head
    );
}
