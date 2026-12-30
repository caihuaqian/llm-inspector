//! 100 号 §3.3 三级 prev_id 挂载：经 Store 写入、读回断言。

use llm_inspector_llm_protocol::canonical::{BlobsDir, TYPE_USER, make_content_id, map_request};
use llm_inspector_trace_store::{Store, StoreConfig, StoreEvent};
use rusqlite::Connection;
use serde_json::json;

const SESSION: &str = "c_7854d394b1037b8f";

struct Db(Store, tempfile::TempDir);

impl Db {
    fn open() -> Db {
        let dir = tempfile::tempdir().unwrap();
        Db(
            Store::open_with(dir.path(), StoreConfig::default()).unwrap(),
            dir,
        )
    }
    fn send(&self, ev: StoreEvent) {
        self.0.send(ev);
    }
    /// 关闭写线程（排空队列）后打开只读连接
    fn conn(self) -> (tempfile::TempDir, Connection) {
        let (store, dir) = (self.0, self.1);
        drop(store);
        let conn = Connection::open(dir.path().join("traces.sqlite")).unwrap();
        (dir, conn)
    }
}

fn ur_id(dir: &std::path::Path, text: &str) -> String {
    make_content_id(TYPE_USER, &json!(text), &BlobsDir(Some(dir.join("blobs"))))
}

fn start(
    key: &str,
    ids: Vec<String>,
    parent: Option<&str>,
    session: Option<&str>,
    stateful: bool,
) -> StoreEvent {
    StoreEvent::CallStart {
        flow: 1,
        chain_id: String::new(),
        mount_candidates: vec![],
        content_ids: ids,
        chain_m1: String::new(),
        head_json: "{}".into(),
        runtime_key: key.into(),
        source: "gemini.google.com".into(),
        provider: "google".into(),
        model: "gemini-web".into(),
        ts_start: 1000,
        pid: Some(42),
        process_name: Some("Edge Helper".into()),
        destination: "geminiweb-pa.clients6.google.com".into(),
        parent_response_ref: parent.map(str::to_string),
        session_ref: session.map(str::to_string),
        is_stateful_turn: stateful,
    }
}

fn end(key: &str) -> StoreEvent {
    StoreEvent::CallEnd {
        call_id: key.into(),
        response: json!({"format": "lis-response/1", "text": "答"}).to_string(),
        response_ref: Some(format!("r_{key}")),
        session_ref: None,
        ts_end: 1900,
        stop_reason: "done".into(),
        parser_errors: 0,
        input_tokens: 0,
        output_tokens: 0,
        metrics: Default::default(),
    }
}

/// (prev_id, delta, chain_id, stop_reason, response_ref, response_blob_ref)
fn row(
    conn: &Connection,
    key: &str,
) -> (
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    conn.query_row(
        "SELECT prev_id, delta, chain_id, stop_reason, response_ref, response_blob_ref
         FROM calls WHERE runtime_key=?1",
        [key],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        },
    )
    .unwrap()
}

fn count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM calls", [], |r| r.get(0))
        .unwrap()
}

/// 100 号验收 2（存储侧）：同会话三轮，含短提问与两轮相同的"继续"。
#[test]
fn stateful_turns_chain_by_session() {
    let db = Db::open();
    for (k, prompt) in [("k1", "在不？"), ("k2", "继续"), ("k3", "继续")] {
        db.send(start(
            k,
            vec![ur_id(db.1.path(), prompt)],
            None,
            Some(SESSION),
            true,
        ));
        db.send(end(k));
    }
    let (dir, conn) = db.conn();
    assert_eq!(count(&conn), 3, "三行都在，相同输入不撞键");
    let (p1, d1, c1, s1, r1, _) = row(&conn, "k1");
    let (p2, d2, c2, _, _, _) = row(&conn, "k2");
    let (p3, d3, _, _, _, _) = row(&conn, "k3");
    assert_eq!(p1, None, "会话首轮是链首");
    assert_eq!((p2, p3), (Some(c1.clone()), Some(c2)), "逐轮相接");
    assert_eq!(
        (d1, d2.clone(), d3),
        (
            ur_id(dir.path(), "在不？"),
            ur_id(dir.path(), "继续"),
            ur_id(dir.path(), "继续")
        )
    );
    assert_eq!((s1.as_deref(), r1.as_deref()), (Some("done"), Some("r_k1")));
}

/// 新对话第 1 轮在 CallStart 时还没有会话 id，由 CallEnd 回填后第 2 轮即可按会话接上；
/// 原有非空 session_ref 不会被 CallEnd 覆盖。
#[test]
fn call_end_backfills_session_ref_for_turn_one() {
    let db = Db::open();
    db.send(start("t1", vec![ur_id(db.1.path(), "你好")], None, None, true));
    db.send(StoreEvent::CallEnd {
        call_id: "t1".into(),
        response: json!({"format": "lis-response/1", "text": "你好呀"}).to_string(),
        response_ref: Some("r_t1".into()),
        session_ref: Some("c_new_conv".into()),
        ts_end: 1500,
        stop_reason: "done".into(),
        parser_errors: 0,
        input_tokens: 0,
        output_tokens: 0,
        metrics: Default::default(),
    });
    db.send(start(
        "t2",
        vec![ur_id(db.1.path(), "继续")],
        None,
        Some("c_new_conv"),
        true,
    ));
    db.send(StoreEvent::CallEnd {
        call_id: "t2".into(),
        response: json!({"format": "lis-response/1", "text": "好的"}).to_string(),
        response_ref: Some("r_t2".into()),
        session_ref: Some("c_should_not_override".into()),
        ts_end: 2500,
        stop_reason: "done".into(),
        parser_errors: 0,
        input_tokens: 0,
        output_tokens: 0,
        metrics: Default::default(),
    });
    let (_dir, conn) = db.conn();
    let (p1, _, c1, _, _, _) = row(&conn, "t1");
    let (p2, _, _, _, _, _) = row(&conn, "t2");
    assert_eq!(p1, None);
    assert_eq!(p2, Some(c1), "第 2 轮应挂到 CallEnd 回填会话 id 的第 1 轮上");
    let sr1: Option<String> = conn
        .query_row("SELECT session_ref FROM calls WHERE runtime_key='t1'", [], |r| r.get(0))
        .unwrap();
    let sr2: Option<String> = conn
        .query_row("SELECT session_ref FROM calls WHERE runtime_key='t2'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(sr1.as_deref(), Some("c_new_conv"));
    assert_eq!(sr2.as_deref(), Some("c_new_conv"), "非空 session_ref 不得被覆盖");
}

/// 标准协议一轮（第 ①/② 级）：input 经 map_request 得到链字段。
fn std_start(
    dir: &std::path::Path,
    key: &str,
    input: serde_json::Value,
    parent: Option<&str>,
) -> StoreEvent {
    let m = map_request(
        "OpenAiResponses",
        &json!({"model":"m","instructions":"sys","input":input}).to_string(),
        &BlobsDir(Some(dir.join("blobs"))),
    )
    .unwrap();
    StoreEvent::CallStart {
        flow: 1,
        chain_id: m.chain_id,
        mount_candidates: m.mount_candidates,
        content_ids: m.content_ids,
        chain_m1: m.chain_m1,
        head_json: "{}".into(),
        runtime_key: key.into(),
        source: "codex".into(),
        provider: "OpenAiResponses".into(),
        model: "m".into(),
        ts_start: 1000,
        pid: None,
        process_name: None,
        destination: String::new(),
        parent_response_ref: parent.map(str::to_string),
        session_ref: None,
        is_stateful_turn: false,
    }
}

fn std_end(key: &str, resp: &str) -> StoreEvent {
    StoreEvent::CallEnd {
        call_id: key.into(),
        response: json!({"id": resp, "output": [
            {"type":"message","id":"msg_1","status":"completed","role":"assistant",
             "content":[{"type":"output_text","text":"好","annotations":[]}]},
            {"type":"function_call","id":"fc_1","status":"completed","call_id":"c1","name":"shell","arguments":"{}"}
        ]})
        .to_string(),
        response_ref: Some(resp.into()),
        session_ref: None,
        ts_end: 2000,
        stop_reason: "completed".into(),
        parser_errors: 0,
        input_tokens: 1,
        output_tokens: 1,
        metrics: Default::default(),
    }
}

/// 100 号验收 3（存储侧）：全量 → 增量（previous_response_id）→ 断线重连后改发全量，
/// 回显里不带服务端的 id/status 瞬态字段。
#[test]
fn full_history_then_incremental_then_full_history() {
    let db = Db::open();
    let dir = db.1.path().to_path_buf();
    let user =
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"查"}]});
    let tool_out = json!({"type":"function_call_output","call_id":"c1","output":"ok"});
    db.send(std_start(&dir, "t1", json!([user]), None));
    db.send(std_end("t1", "resp_1"));
    db.send(std_start(&dir, "t2", json!([tool_out]), Some("resp_1")));
    db.send(std_end("t2", "resp_2"));
    db.send(std_start(
        &dir,
        "t3",
        json!([
            user,
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"好"}]},
            {"type":"function_call","call_id":"c1","name":"shell","arguments":"{}"},
            tool_out,
            {"type":"message","role":"user","content":[{"type":"input_text","text":"继续"}]}
        ]),
        None,
    ));
    db.send(std_end("t3", "resp_3"));

    let (_dir, conn) = db.conn();
    assert_eq!(count(&conn), 3);
    let (p1, _, c1, _, _, _) = row(&conn, "t1");
    let (p2, d2, c2, _, r2, _) = row(&conn, "t2");
    let (p3, _, _, _, _, _) = row(&conn, "t3");
    assert_eq!(p1, None);
    assert_eq!(
        p2.as_deref(),
        Some(c1.as_str()),
        "增量轮按 response_ref 接到父行"
    );
    assert_eq!(r2.as_deref(), Some("resp_2"));
    let d3 = row(&conn, "t3").1;
    assert!(
        d3.starts_with("ur_"),
        "全量历史挂载后 delta 只剩本轮新输入：{d3}"
    );
    assert_eq!(
        p3.as_deref(),
        Some(c2.as_str()),
        "全量历史的前缀挂载精确命中增量轮"
    );
}

/// 真 `store:true`：每一轮都是"引用 + 新输入"，从头到尾没有全量历史。
/// 中途才开始捕获，第一轮是局部链首；之后逐轮相接；引用更早的一轮形成分叉；
/// 写线程重启不影响。请求头里每轮都带着同样的 instructions（SDK 的常见写法），
/// 另有一个开头相同的对话，不得因此挂到它上面。
#[test]
fn store_true_turns_chain_by_reference_only() {
    let db = Db::open();
    let dir = db.1.path().to_path_buf();
    let user = |t: &str| json!({"type":"message","role":"user","content":[{"type":"input_text","text":t}]});
    db.send(std_start(&dir, "u1", json!([user("别的对话")]), None));
    db.send(std_start(&dir, "s1", json!([user("问1")]), Some("resp_gone"))); // 父响应不在库里
    db.send(std_end("s1", "r_s1"));
    db.send(std_start(&dir, "s2", json!([{"type":"function_call_output","call_id":"c1","output":"ok"}]), Some("r_s1")));
    db.send(std_end("s2", "r_s2"));
    db.send(std_start(&dir, "s3", json!([user("问3")]), Some("r_s2")));
    db.send(std_end("s3", "r_s3"));
    db.send(std_start(&dir, "s3b", json!([user("问3改")]), Some("r_s2"))); // 引用更早的一轮：分叉
    db.send(std_end("s3b", "r_s3b"));
    let Db(store, dir) = db;
    drop(store); // 写线程关掉；临时目录留着

    // 写线程重启后接着聊
    let store = Store::open_with(dir.path(), StoreConfig::default()).unwrap();
    store.send(std_start(dir.path(), "s4", json!([user("问4")]), Some("r_s3")));
    store.send(std_end("s4", "r_s4"));
    store.send(std_start(dir.path(), "s5", json!([user("问5")]), Some("r_s3b"))); // 走分叉那一支
    drop(store);
    let conn = Connection::open(dir.path().join("traces.sqlite")).unwrap();

    let (p1, d1, c1, _, _, _) = row(&conn, "s1");
    assert_eq!(p1, None, "中途开始捕获：第一轮是局部链首");
    // 第一轮把请求原样存下：instructions 一项 + 本轮新输入一项
    let items: Vec<&str> = d1.split(',').collect();
    assert_eq!(items.len(), 2);
    assert_eq!(items[1], id_of_input(dir.path(), &user("问1")));
    let (pu, _, cu, _, _, _) = row(&conn, "u1");
    assert_eq!(pu, None);
    assert_ne!(c1, cu, "没有挂到开头相同的那个对话上");

    let (p2, d2, c2, _, _, _) = row(&conn, "s2");
    assert_eq!((p2.as_deref(), d2.split(',').count()), (Some(c1.as_str()), 1), "之后每轮的 delta 只有新输入，头部的 instructions 不重复存");
    let (p3, _, c3, _, _, _) = row(&conn, "s3");
    assert_eq!(p3.as_deref(), Some(c2.as_str()));
    let (p3b, _, c3b, _, _, _) = row(&conn, "s3b");
    assert_eq!(p3b.as_deref(), Some(c2.as_str()), "分叉：引用同一轮的两行都挂在它下面");
    assert_ne!(c3, c3b);
    let (p4, _, _, _, _, _) = row(&conn, "s4");
    assert_eq!(p4.as_deref(), Some(c3.as_str()), "重启之后照样按引用接上");
    let (p5, _, _, _, _, _) = row(&conn, "s5");
    assert_eq!(p5.as_deref(), Some(c3b.as_str()));
    assert_eq!(count(&conn), 7);
}

fn id_of_input(dir: &std::path::Path, input: &serde_json::Value) -> String {
    let m = map_request("OpenAiResponses", &json!({"model":"m","input":[input]}).to_string(),
        &BlobsDir(Some(dir.join("blobs")))).unwrap();
    m.content_ids[0].clone()
}

/// 父行不在本机库：作为链首；相同内容的孤儿轮不撞键。
#[test]
fn missing_parent_is_a_local_root() {
    let db = Db::open();
    let id = ur_id(db.1.path(), "继续");
    db.send(start(
        "o1",
        vec![id.clone()],
        Some("resp_gone"),
        None,
        false,
    ));
    db.send(start("o2", vec![id], Some("resp_gone"), None, false));
    let (_dir, conn) = db.conn();
    assert_eq!(
        (count(&conn), row(&conn, "o1").0, row(&conn, "o2").0),
        (2, None, None)
    );
}

#[test]
fn session_end_closes_only_dangling_rows() {
    let db = Db::open();
    let id = ur_id(db.1.path(), "问");
    db.send(start("open", vec![id.clone()], None, Some(SESSION), true));
    db.send(start("done", vec![id], None, Some(SESSION), true));
    db.send(end("done"));
    db.send(StoreEvent::SessionEnd {
        runtime_keys: vec!["open".into(), "done".into()],
        ts_end: 9999,
    });
    let (_dir, conn) = db.conn();
    assert_eq!(row(&conn, "open").3.as_deref(), Some("interrupted"));
    assert_eq!(
        row(&conn, "done").3.as_deref(),
        Some("done"),
        "已结案的行不改写"
    );
}

/// 同一 runtime_key 重复投递只留一行；响应落 blob、response_ref 落列。
#[test]
fn duplicate_start_deduped_and_response_in_blob() {
    let db = Db::open();
    let id = ur_id(db.1.path(), "hi");
    db.send(start("k", vec![id.clone()], None, Some(SESSION), true));
    db.send(start("k", vec![id], None, Some(SESSION), true));
    db.send(end("k"));
    let (dir, conn) = db.conn();
    assert_eq!(count(&conn), 1);
    let r = row(&conn, "k");
    assert_eq!(r.4.as_deref(), Some("r_k"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("blobs").join(r.5.unwrap())).unwrap(),
        json!({"format":"lis-response/1","text":"答"}).to_string()
    );
}

/// 没有 Pending 行的 LlmCall 走回退 INSERT（一段路径；agy → Gemini 实测走过）。
/// 回归：100 号给这条 INSERT 加 session_ref 列时漏了占位符，整条路径写入失败。
#[test]
fn llm_call_without_pending_row_falls_back_to_insert() {
    let db = Db::open();
    db.send(StoreEvent::LlmCall {
        flow: 7,
        source: "agy".into(),
        call_id: "rt:one-phase:1".into(),
        ts_ms: 5000,
        pid: Some(9),
        process_name: Some("/usr/local/bin/agy".into()),
        destination: "cloudcode-pa.googleapis.com".into(),
        provider: "Gemini".into(),
        model: "gemini-4-carbon-high".into(),
        input_tokens: 11,
        output_tokens: 22,
        cache_read: 0,
        cache_write: 0,
        cache_read_in_input: false,
        stop_reason: "STOP".into(),
        parser_errors: 0,
        duration_ms: 900,
        request_json: None,
        response_json: Some(json!({"responseId": "r_one"}).to_string()),
        parent_response_ref: None,
        response_ref: Some("r_one".into()),
        session_ref: Some("c_one".into()),
        metrics: Default::default(),
    });
    let (dir, conn) = db.conn();
    assert_eq!(count(&conn), 1, "回退 INSERT 应写入一行");
    // 回退行没有 delta（请求侧不在一条路径上），共用助手 row() 读不了它
    let (chain, stop, resp_ref, session, blob_ref): (
        String,
        String,
        Option<String>,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT chain_id, stop_reason, response_ref, session_ref, response_blob_ref FROM calls",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(
        (
            chain.as_str(),
            stop.as_str(),
            resp_ref.as_deref(),
            session.as_deref()
        ),
        (
            "ar:fallback:rt:one-phase:1",
            "STOP",
            Some("r_one"),
            Some("c_one")
        )
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("blobs").join(blob_ref)).unwrap(),
        json!({"responseId":"r_one"}).to_string()
    );
}

/// 124 号：有状态单轮方言（如网页版 ChatGPT）若上一轮记录的 response_ref 与本轮
/// parent_response_ref 对不上（例如上一轮提前结案），按同 session_ref 最近一行兜底挂载，
/// 不让同一对话断链成 orphan。
#[test]
fn stateful_dialect_falls_back_to_session_when_parent_ref_misses() {
    let db = Db::open();
    let dir = db.1.path().to_path_buf();
    let mut s1 = std_start(
        &dir,
        "cg-1",
        json!([{"type":"message","role":"user","content":[{"type":"input_text","text":"第一问"}]}]),
        None,
    );
    if let StoreEvent::CallStart {
        ref mut provider,
        ref mut session_ref,
        ref mut is_stateful_turn,
        ..
    } = s1
    {
        *provider = "openai-web".into();
        *session_ref = Some("conv-web-1".into());
        *is_stateful_turn = true;
    }
    db.send(s1);
    db.send(std_end("cg-1", "msg-preamble-id"));

    let mut s2 = std_start(
        &dir,
        "cg-2",
        json!([{"type":"message","role":"user","content":[{"type":"input_text","text":"第二问"}]}]),
        Some("msg-final-id-missing"),
    );
    if let StoreEvent::CallStart {
        ref mut provider,
        ref mut session_ref,
        ref mut is_stateful_turn,
        ..
    } = s2
    {
        *provider = "openai-web".into();
        *session_ref = Some("conv-web-1".into());
        *is_stateful_turn = true;
    }
    db.send(s2);
    db.send(std_end("cg-2", "msg-turn2-id"));

    let (_dir, conn) = db.conn();
    let (_, _, c1, _, _, _) = row(&conn, "cg-1");
    let (p2, _, _, _, _, _) = row(&conn, "cg-2");
    assert_eq!(
        p2.as_deref(),
        Some(c1.as_str()),
        "父响应 id 失配时，有状态方言应回退挂到同 session_ref 最近一行"
    );
}
