//! 100 号 C、118 号：本地 Mock WS Responses 服务端 + 客户端剧本，穿过真实的
//! TLS MITM → 1:1 字节桥 → 观测 → 存储，断言 calls 表的落库与链回溯。
//! 剧本是 codex 的实测形态（113 号）：每条连接先预热，全量首帧带引用，之后增量。
//!
//! mock 与剧本都在 `scripts/mock_ws_responses.py`（纯标准库）；这里只搭管道和查库：
//! - `--server --tls-cert … --tls-key …` 当上游（LIS 对它建 TLS）
//! - `--client --url wss://localhost:<LIS 端口>/v1/responses --ca <LIS 的 CA>` 当应用

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use llm_inspector_tls_mitm::{CLIENT_ALPN, CaMaterial, DynamicCertAuthority};
use llm_inspector_trace_model::{Completeness, EndReason, FlowRecord, ObsEvent};
use llm_inspector_trace_store::remote::StoreEndpoint;
use llm_inspector_trace_store::{Query, Store, StoreConfig};
use llm_inspector_transport::forward::ProxyLeg;
use llm_inspector_transport::observe::{ObsSink, SinkEvent, spawn_observer_with_store};
use llm_inspector_transport::upstream_conn::{UpstreamSpec, connect_upstream};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
};
use rustls::pki_types::CertificateDer;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};

const U1: &str = "把这几行改成主动语态";
const U2: &str = "__TOOL__ 看看目录里有什么";
const TOOL_OUTPUT: &str = "README.md\nsrc\n";

fn user(text: &str) -> serde_json::Value {
    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
}

fn assistant(text: &str) -> serde_json::Value {
    json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]})
}

/// 一批条目当成一次全量请求算出来的链值（纯内容哈希），用的是仓库里的真实映射
fn chain_of(input: serde_json::Value) -> String {
    llm_inspector_llm_protocol::canonical::map_request(
        "OpenAiResponses",
        &json!({"model": "gpt-mock", "input": input}).to_string(),
        &llm_inspector_llm_protocol::canonical::BlobsDir(None),
    )
    .unwrap()
    .chain_id
}

/// 服务端发来的工具调用；客户端回放时少一个 metadata（实录如此）
fn tool_call(with_metadata: bool) -> serde_json::Value {
    let mut it = json!({"type": "custom_tool_call", "call_id": "call_resp_3", "name": "exec",
        "input": "ls", "id": "ctc_resp_3", "status": "completed",
        "internal_chat_message_metadata_passthrough": {"k": 1}});
    if with_metadata {
        it["metadata"] = json!({"turn_id": "resp_3"});
    }
    it
}

fn tool_output() -> serde_json::Value {
    json!({"type": "custom_tool_call_output", "call_id": "call_resp_3", "output": TOOL_OUTPUT})
}
use tokio::net::TcpListener;
use tokio_rustls::rustls::RootCertStore;

fn mock_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/mock_ws_responses.py")
}

/// 上游 mock 的 TLS 材料：测试 CA 签一张 localhost 的叶子证书
struct UpstreamTls {
    ca: CertificateDer<'static>,
    cert_pem: String,
    key_pem: String,
}

fn upstream_tls() -> UpstreamTls {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "ws-responses ca");
    ca.distinguished_name = dn;
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = Issuer::from_ca_cert_pem(&ca_cert.pem(), ca_key).unwrap();

    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "ws-responses leaf");
    leaf.distinguished_name = dn;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).unwrap();
    UpstreamTls {
        ca: ca_cert.der().clone(),
        cert_pem: leaf_cert.pem(),
        key_pem: leaf_key.serialize_pem(),
    }
}

/// 起一个 mock 进程（python3 跑纯标准库脚本）。stdout/stderr 都收进来，失败时随断言打印；
/// 测试结束（包括 panic）时进程一并被杀。
fn mock(args: &[&str]) -> tokio::process::Child {
    let script = mock_script();
    assert!(script.exists(), "找不到 {}", script.display());
    tokio::process::Command::new("python3")
        .arg(&script)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("要起 python3 mock：本机得有 python3")
}

/// 跑到进程结束。只有退出码 0 算成功；其它情况带着全部输出返回。
async fn finish(child: tokio::process::Child, what: &str) -> Result<(), String> {
    let out = tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .map_err(|_| format!("{what} 60 秒内没有结束"))?
        .map_err(|e| format!("{what} 等待进程出错：{e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!(
        "{what} 退出码 {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    ))
}

/// 与产品 TLS 分支同构的管道，接受任意多条连接：peek → 上游先行 → 延迟
/// ServerHello → serve。每条连接一个流号（从 `first_flow` 起），观测与存储共用。
/// 返回 (LIS 端口, LIS 的 CA 证书 PEM——客户端要信任它)。
async fn spawn_pipeline(
    up: &UpstreamTls,
    upstream_port: u16,
    obs: ObsSink,
    first_flow: u64,
) -> (u16, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let material = CaMaterial::generate().unwrap();
    let ca_pem = material.cert_pem.clone();
    let authority = Arc::new(DynamicCertAuthority::new(material, CLIENT_ALPN));
    let mut roots = RootCertStore::empty();
    roots.add(up.ca.clone()).unwrap();
    tokio::spawn(async move {
        for n in 0u64.. {
            let Ok((sock, _)) = listener.accept().await else {
                return;
            };
            let authority = Arc::clone(&authority);
            let obs = obs.clone();
            let roots = roots.clone();
            tokio::spawn(async move {
                let flow = llm_inspector_trace_model::FlowId(first_flow + n);
                let Ok(hello) = llm_inspector_tls_mitm::peek_hello(sock).await else {
                    return;
                };
                let Ok((upstream, chosen)) = connect_upstream(UpstreamSpec {
                    scheme: "https".into(),
                    host: "localhost".into(),
                    port: upstream_port,
                    leg: ProxyLeg::Direct,
                    pin: None,
                    alpn_offers: hello.alpn_offers.clone(),
                    roots: Some(roots),
                    pre: None,
                })
                .await
                else {
                    return;
                };
                let offer = chosen.map(|c| vec![c.into_bytes()]).unwrap_or_default();
                let Ok(intercepted) = llm_inspector_tls_mitm::complete_tls(
                    &authority,
                    hello,
                    Some("localhost"),
                    &offer,
                )
                .await
                else {
                    return;
                };
                let _ = llm_inspector_transport::forward::serve_observed(
                    intercepted.stream,
                    "https",
                    format!("localhost:{upstream_port}"),
                    ProxyLeg::Direct,
                    upstream,
                    flow,
                    obs.clone(),
                    None,
                    None,
                )
                .await;
                // 产品里是 handle_captured 在管线返回后发 FlowEnd（连接真正结束）；
                // 这里直接调 serve_observed，照样发
                obs.emit_async(SinkEvent::Flow(ObsEvent::FlowEnd {
                    flow,
                    record: FlowRecord {
                        end_reason: EndReason::Eof,
                        completeness: Completeness::Complete,
                    },
                }))
                .await;
            });
        }
    });
    (port, ca_pem)
}

/// 等 mock 服务端报出它监听的端口（stdout 第一行 `LISTENING <port>`）
async fn wait_listening(server: &mut tokio::process::Child) -> u16 {
    let stdout = server.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let line = tokio::time::timeout(Duration::from_secs(15), lines.next_line())
        .await
        .expect("mock 服务端 15 秒内没有报告端口")
        .expect("读 mock 服务端 stdout 出错")
        .expect("mock 服务端没有输出就退出了");
    line.strip_prefix("LISTENING ")
        .unwrap_or_else(|| panic!("mock 服务端的第一行应当是 LISTENING，实际：{line}"))
        .parse()
        .expect("端口不是数字")
}

fn open(db: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

#[derive(Debug)]
struct Row {
    id: i64,
    flow_id: i64,
    completeness: String,
    stop_reason: Option<String>,
    prev_id: Option<String>,
    chain_id: String,
    response_ref: Option<String>,
    head: String,
    delta: String,
    input_tokens: i64,
    response_blob_ref: Option<String>,
}

/// calls 表全量，按行序（写线程还在跑时也能读：WAL 只读连接）
fn rows(db: &Path) -> Vec<Row> {
    open(db)
        .prepare(
            "SELECT id, flow_id, completeness, stop_reason, prev_id, chain_id, response_ref,
                    request_head_json, delta, input_tokens, response_blob_ref
             FROM calls ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| {
            Ok(Row {
                id: r.get(0)?,
                flow_id: r.get(1)?,
                completeness: r.get(2)?,
                stop_reason: r.get(3)?,
                prev_id: r.get(4)?,
                chain_id: r.get(5)?,
                response_ref: r.get(6)?,
                head: r.get(7)?,
                delta: r.get(8)?,
                input_tokens: r.get(9)?,
                response_blob_ref: r.get(10)?,
            })
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn blob(dir: &Path, r: &Row) -> serde_json::Value {
    let path = dir
        .join("blobs")
        .join(r.response_blob_ref.as_ref().unwrap());
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mock_script_through_lis_lands_in_calls_and_chains() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("traces.sqlite");
    let up = upstream_tls();
    let cert = dir.path().join("mock-cert.pem");
    let key = dir.path().join("mock-key.pem");
    std::fs::write(&cert, &up.cert_pem).unwrap();
    std::fs::write(&key, &up.key_pem).unwrap();

    let mut server = mock(&[
        "--server",
        "--port",
        "0",
        "--tls-cert",
        cert.to_str().unwrap(),
        "--tls-key",
        key.to_str().unwrap(),
    ]);
    let upstream_port = wait_listening(&mut server).await;

    let store = StoreEndpoint::Local(Store::open_with(dir.path(), StoreConfig::default()).unwrap());
    let jsonl = dir.path().join("trace.jsonl");
    let (rx, obs) = ObsSink::new(256);
    let observer = spawn_observer_with_store(
        rx,
        Some(&jsonl),
        store.clone(),
        None,
        llm_inspector_transport::routing::shared_routes(
            llm_inspector_runtime_config::RoutesConfig::builtin_default(),
        ),
        None,
    )
    .unwrap();
    let (port, ca) = spawn_pipeline(&up, upstream_port, obs, 900).await;
    let ca_file = dir.path().join("lis-ca.pem");
    std::fs::write(&ca_file, ca).unwrap();

    let client = mock(&[
        "--client",
        "--url",
        &format!("wss://localhost:{port}/v1/responses"),
        "--ca",
        ca_file.to_str().unwrap(),
    ]);
    finish(client, "mock 客户端")
        .await
        .expect("mock 客户端剧本没有跑完");

    // 最后一条连接是被服务端掐断的：等观测把 FlowEnd 落完。
    // 三段连接共 5 行（三帧预热不入库）。
    for _ in 0..100 {
        if rows(&db).len() >= 5 && rows(&db).iter().all(|r| r.completeness == "Complete") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // 管道任务一直持有观测 sink，观测任务不会自己退出；它手里还有一份 store 的克隆，
    // 不先让它退出，写线程收不了尾（Store::close 要 join 写线程）
    observer.abort();
    let _ = observer.await;
    drop(store);

    let rows = rows(&db);
    // 恰好 5 行，全部 Complete——101 握手不多出行，预热帧不入库，断流不留悬空 Pending
    assert_eq!(
        rows.len(),
        5,
        "全量首帧 + 两轮增量 + 重连的全量帧 + 断流，预热帧和 101 握手都不该多出行：\n{rows:#?}",
    );
    assert!(
        rows.iter().all(|r| r.completeness == "Complete"),
        "有行没结案：\n{rows:#?}",
    );
    for (table, _) in [
        ("generic_calls", "不认识的 LLM 请求"),
        ("unknown_samples", "采样"),
    ] {
        let n: i64 = open(&db)
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "WS 握手不该落进 {table}");
    }

    // 每行：传输形态如实是 ws；请求头里 store:false（codex 每一帧都写，包括增量轮）；
    // 响应 id 跳过三个预热的（resp_1、resp_5、resp_7）
    let refs = ["resp_2", "resp_3", "resp_4", "resp_6", "resp_8"];
    for (i, r) in rows.iter().enumerate() {
        let head: serde_json::Value = serde_json::from_str(&r.head)
            .unwrap_or_else(|e| panic!("第 {i} 行 request_head_json 不是 JSON：{e}：{}", r.head));
        assert_eq!(head["transport"], "ws", "第 {i} 行");
        assert_eq!(head["api"], "openai-responses", "第 {i} 行");
        assert_eq!(head["model"], "gpt-mock", "第 {i} 行");
        assert_eq!(head["params"]["store"], false, "第 {i} 行");
        assert_eq!(
            r.response_ref.as_deref(),
            Some(refs[i]),
            "第 {i} 行的响应 id",
        );
    }

    // 连接归属：#1 三轮同一个流；#2、#3 各一个流
    assert_eq!(rows[1].flow_id, rows[0].flow_id);
    assert_eq!(rows[2].flow_id, rows[0].flow_id);
    assert_ne!(rows[3].flow_id, rows[0].flow_id, "重连是新连接");
    assert_ne!(rows[4].flow_id, rows[3].flow_id, "断流是第三条连接");

    // 首帧带着引用（指向预热帧）：按全量处理，是根
    assert_eq!(rows[0].prev_id, None, "Turn 1");
    // 增量轮：按 previous_response_id 找到父行
    assert_eq!(
        rows[1].prev_id.as_deref(),
        Some(rows[0].chain_id.as_str()),
        "Turn 2 应挂在 Turn 1 上",
    );
    assert_eq!(
        rows[2].prev_id.as_deref(),
        Some(rows[1].chain_id.as_str()),
        "Turn 3 应挂在 Turn 2 上",
    );
    // 重连的全量帧：引用指向预热帧。历史里的工具调用是客户端回放的形态，和增量轮里
    // 服务端形态是两个 id（120 号裁定不归一化），前缀只命中工具调用之前的那一轮
    assert_eq!(
        rows[3].prev_id.as_deref(),
        Some(rows[1].chain_id.as_str()),
        "重连的全量帧挂回工具调用之前的那一轮",
    );
    // 新任务的第一帧不带引用：是新根
    assert_eq!(rows[4].prev_id, None, "新任务的第一帧");

    // 每行只存本轮新增的条目；上一轮的回答在上一行的 response blob 里
    let n = |r: &Row| r.delta.split(',').count();
    assert_eq!((n(&rows[0]), n(&rows[1]), n(&rows[2])), (1, 1, 1));
    assert_eq!(
        n(&rows[3]),
        4,
        "重连的全量帧：工具调用、工具结果、回答回显、新提问：{}",
        rows[3].delta
    );
    assert!(
        rows[3].delta.contains(&rows[2].delta),
        "重连的全量帧里带着工具结果（工具调用那一项形态不同，是另一个 id）"
    );
    assert_eq!(n(&rows[4]), 1, "断流轮只存它自己那一句：{}", rows[4].delta);
    assert!(
        rows[2].delta.starts_with("rw_"),
        "工具结果条目原样：{}",
        rows[2].delta
    );

    // 增量轮的链值是纯内容哈希：等于"它自己的逻辑历史"从头算的值。
    // 逻辑历史里的工具调用是服务端形态（它来自父行的回答）
    let reply = format!("收到：{U1}");
    let logical = json!([
        user(U1),
        assistant(&reply),
        user(U2),
        tool_call(true),
        tool_output()
    ]);
    assert_eq!(rows[2].chain_id, chain_of(logical.clone()), "增量轮的链值是纯内容哈希");
    let echoed = json!([
        user(U1),
        assistant(&reply),
        user(U2),
        tool_call(false),
        tool_output()
    ]);
    assert_ne!(
        rows[2].chain_id,
        chain_of(echoed),
        "客户端回放的工具调用少一个 metadata，是另一个 id：两侧不凑成一个"
    );

    // 结案原因与用量
    assert_eq!(
        rows.iter()
            .map(|r| r.stop_reason.clone())
            .collect::<Vec<_>>(),
        [
            "completed",
            "completed",
            "completed",
            "completed",
            "interrupted"
        ]
        .iter()
        .map(|s| Some(s.to_string()))
        .collect::<Vec<_>>(),
    );
    assert_eq!((rows[0].input_tokens, rows[1].input_tokens), (120, 90));

    // 回答内容：文本 / 工具调用（服务端形态，带 metadata）/ 断流轮停在 created
    let text = |i: usize| {
        blob(dir.path(), &rows[i])["output"][0]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    assert_eq!(text(0), "收到：把这几行改成主动语态");
    let call = &blob(dir.path(), &rows[1])["output"][0];
    assert_eq!(
        (
            call["type"].as_str(),
            call["input"].as_str(),
            call["status"].as_str(),
            call["metadata"]["turn_id"].as_str(),
        ),
        (
            Some("custom_tool_call"),
            Some("ls"),
            Some("completed"),
            Some("resp_3")
        ),
        "回答的原始快照原样存，服务端的键都在",
    );
    assert_eq!(
        blob(dir.path(), &rows[4])["status"],
        "in_progress",
        "断流轮只等到 created"
    );

    // 读面：从重连的全量帧一路回溯到起点（前端「加载上一节点」走的就是这条查询）
    let q = Query::open(&db).unwrap();
    let mut walk = Vec::new();
    let mut cur = Some(rows[3].id);
    while let Some(id) = cur {
        let prev = q.chain_prev(id).unwrap();
        cur = prev.as_ref().map(|p| p.row_id);
        if let Some(p) = &prev {
            walk.push((p.row_id, p.via.clone(), p.item_count));
        }
    }
    assert_eq!(
        walk,
        [
            (rows[1].id, "chain_id".to_string(), 1),
            (rows[0].id, "chain_id".to_string(), 1),
        ],
        "逐级都是精确命中，每一级贡献它自己的新输入",
    );

    // 预热帧不进 calls 表，记录照样进 jsonl：三条，都是各连接的第一帧，用量为零
    let all = std::fs::read_to_string(&jsonl).unwrap();
    let warmups = all
        .lines()
        .filter(|l| l.contains("\"LlmCall\"") && l.contains("\"input_tokens\":0") && l.contains(":ws1\""))
        .count();
    assert_eq!(warmups, 3, "三帧预热各一条记录");

    // 握手本身：三次 101 各记成一条 ResponseStart 事件，不是一条调用
    let lines = all
        .lines()
        .filter(|l| l.contains("\"ResponseStart\"") && l.contains("\"status\":101"))
        .count();
    assert_eq!(lines, 3, "三段连接各一次 101 握手");
}

/// mock 自己的健康检查：不经过 LIS，服务端 + 客户端直连跑整段剧本
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mock_script_self_test() {
    finish(mock(&["--self-test"]), "mock 自检")
        .await
        .expect("mock 自检失败");
}
