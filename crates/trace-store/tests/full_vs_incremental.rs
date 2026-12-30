//! 118 号：带引用不等于增量。全量帧和增量帧怎么分、同一段历史再来一次、读侧截断。
//! 经 Store 写入、读回断言。场景和 `todo/12-18/118-assets/design_sim.py` 里的仿真一一对应。

use llm_inspector_llm_protocol::canonical::{BlobsDir, map_request};
use llm_inspector_trace_store::store::chain::materialize;
use llm_inspector_trace_store::{Query, Store, StoreConfig, StoreEvent};
use rusqlite::Connection;
use serde_json::{json, Value};

fn user(text: &str) -> Value {
    json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
}

fn assistant(text: &str) -> Value {
    json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
}

/// 服务端发来的回答：带服务端自己的键
fn server(item: Value) -> Value {
    let mut it = item;
    it["id"] = json!("srv_1");
    it["status"] = json!("completed");
    it["metadata"] = json!({"turn_id": "t"});
    it
}

fn tool_call(call_id: &str) -> Value {
    json!({"type":"custom_tool_call","call_id":call_id,"name":"exec","input":"ls","id":"ctc_1",
           "status":"completed"})
}

fn tool_output(call_id: &str) -> Value {
    json!({"type":"custom_tool_call_output","call_id":call_id,"output":"ok"})
}

/// 一批条目当成一次全量请求映射出来的条目 id
fn ids_of(dir: &std::path::Path, items: &[Value]) -> Vec<String> {
    mapped(dir, items, None).content_ids
}

/// 一批条目当成一次全量请求映射出来的链值：纯内容哈希
fn plain(dir: &std::path::Path, items: &[Value]) -> String {
    mapped(dir, items, None).chain_id
}

fn mapped(dir: &std::path::Path, items: &[Value], instructions: Option<&str>) -> llm_inspector_llm_protocol::canonical::MappedRequest {
    let mut body = json!({"model":"m","input":items});
    if let Some(i) = instructions {
        body["instructions"] = json!(i);
    }
    map_request(
        "OpenAiResponses",
        &body.to_string(),
        &BlobsDir(Some(dir.join("blobs"))),
    )
    .unwrap()
}

fn id_of(dir: &std::path::Path, item: &Value) -> String {
    ids_of(dir, std::slice::from_ref(item))[0].clone()
}

/// 一次请求的 CallStart：字段都按真实映射算
fn start(dir: &std::path::Path, key: &str, body: Value) -> StoreEvent {
    let m = map_request(
        "OpenAiResponses",
        &body.to_string(),
        &BlobsDir(Some(dir.join("blobs"))),
    )
    .unwrap();
    StoreEvent::CallStart {
        flow: 1,
        chain_id: m.chain_id,
        mount_candidates: m.mount_candidates,
        content_ids: m.content_ids,
        chain_m1: m.chain_m1,
        head_json: serde_json::to_string(&m.head).unwrap(),
        runtime_key: key.into(),
        source: "test".into(),
        provider: "OpenAiResponses".into(),
        model: "m".into(),
        ts_start: 1000,
        pid: None,
        process_name: None,
        destination: String::new(),
        parent_response_ref: m.parent_response_ref,
        session_ref: None,
        is_stateful_turn: false,
    }
}

/// `store` 是请求头里的 `store` 字段，`None` 表示没写
fn request(
    dir: &std::path::Path,
    key: &str,
    items: &[Value],
    parent: Option<&str>,
    store: Option<bool>,
    instructions: Option<&str>,
) -> StoreEvent {
    let mut body = json!({"model":"m","input":items});
    if let Some(p) = parent {
        body["previous_response_id"] = json!(p);
    }
    if let Some(s) = store {
        body["store"] = json!(s);
    }
    if let Some(i) = instructions {
        body["instructions"] = json!(i);
    }
    start(dir, key, body)
}

fn answer(key: &str, resp: &str, output: Vec<Value>) -> StoreEvent {
    StoreEvent::CallEnd {
        call_id: key.into(),
        response: json!({"id": resp, "output": output}).to_string(),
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

fn open(dir: &std::path::Path) -> Store {
    Store::open_with(dir, StoreConfig::default()).unwrap()
}

/// 关掉写线程后打开只读连接
fn settled(dir: &std::path::Path) -> Connection {
    Connection::open(dir.join("traces.sqlite")).unwrap()
}

/// (prev_id, delta 的项数, chain_id, response_ref)
fn call(conn: &Connection, key: &str) -> (Option<String>, usize, String, Option<String>) {
    conn.query_row(
        "SELECT prev_id, delta, chain_id, response_ref FROM calls WHERE runtime_key=?1",
        [key],
        |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?
                    .map(|d| d.split(',').filter(|s| !s.is_empty()).count())
                    .unwrap_or(0),
                r.get(2)?,
                r.get(3)?,
            ))
        },
    )
    .unwrap()
}

fn count(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM calls", [], |r| r.get(0)).unwrap()
}

/// codex 的 WebSocket：每条连接先预热，第一条正式帧带引用、带全量历史（store:false），
/// 之后增量。带引用的首帧按全量处理；增量轮按引用续上，链值是纯内容哈希。
/// 工具调用两种形态是两个 id（120 号裁定），所以重连后的全量帧挂不到最后一轮增量上，
/// 退回去挂在工具调用之前的那一行：不丢内容，多一个旁支
#[test]
fn codex_full_frame_with_reference_mounts_like_full_history() {
    let dir = tempfile::tempdir().unwrap();
    let ctx: Vec<Value> = (0..3).map(|i| user(&format!("上下文{i}"))).collect();
    let (q1, a1, tc, tr, a2) = (user("问1"), assistant("答1"), tool_call("c1"), tool_output("c1"), assistant("答2"));
    let (q3, a4, q4, q4b, a4b, q5) = (user("问3"), assistant("答4"), user("问4"), user("问4改"), assistant("答4改"), user("问5"));
    let ids = |items: &[Value]| ids_of(dir.path(), items);
    let one = |item: &Value| id_of(dir.path(), item);
    let concat = |base: Vec<Value>, tail: &[Value]| {
        let mut v = base;
        v.extend(tail.iter().cloned());
        v
    };
    let h_f1 = concat(ctx.clone(), std::slice::from_ref(&q1));
    // 客户端回放的历史：工具调用是客户端形态
    let h_x = concat(h_f1.clone(), &[a1.clone(), tc.clone(), tr.clone(), a2.clone(), q3.clone()]);
    let h_i3 = concat(h_x.clone(), &[a4.clone(), q4.clone()]);
    let h_i3b = concat(h_x.clone(), &[a4.clone(), q4b.clone()]);
    let h_f3 = concat(h_i3b.clone(), &[a4b.clone(), q5.clone()]);
    // 增量轮的逻辑历史：工具调用是服务端形态
    let tc_server = server(tc.clone());
    let plain = |items: &[Value]| plain(dir.path(), items);

    let s = open(dir.path());
    // 连接一
    s.send(request(dir.path(), "F1", &h_f1, Some("warm_1"), Some(false), None));
    s.send(answer("F1", "r1", vec![server(a1.clone()), tc_server.clone()]));
    s.send(request(dir.path(), "I1", std::slice::from_ref(&tr), Some("r1"), Some(false), None));
    s.send(answer("I1", "r2", vec![server(a2.clone())]));
    // 这一轮没等到回答，连接断了
    s.send(request(dir.path(), "X", std::slice::from_ref(&q3), Some("r2"), Some(false), None));
    // 连接二：预热之后把这段历史带回来（工具调用换成了客户端形态）
    s.send(request(dir.path(), "F2", &h_x, Some("warm_2"), Some(false), None));
    s.send(answer("F2", "r4", vec![server(a4.clone())]));
    s.send(request(dir.path(), "I3", std::slice::from_ref(&q4), Some("r4"), Some(false), None));
    s.send(answer("I3", "r5", vec![]));
    // 连接内退回：引用更早的一轮
    s.send(request(dir.path(), "I3b", std::slice::from_ref(&q4b), Some("r4"), Some(false), None));
    s.send(answer("I3b", "r5b", vec![server(a4b.clone())]));
    // 连接三：预热之后发全量历史
    s.send(request(dir.path(), "F3", &h_f3, Some("warm_3"), Some(false), None));
    drop(s);
    let conn = settled(dir.path());

    let f1 = call(&conn, "F1");
    assert_eq!(f1.0, None, "引用指向预热帧，不算父行：这一帧是根");
    assert_eq!((f1.1, f1.2.clone()), (4, plain(&h_f1)), "链值是纯内容哈希");
    let i1 = call(&conn, "I1");
    let logical_i1 = concat(h_f1.clone(), &[a1.clone(), tc_server.clone(), tr.clone()]);
    assert_eq!(
        (i1.0.as_deref(), i1.1, i1.2.clone()),
        (Some(f1.2.as_str()), 1, plain(&logical_i1)),
        "增量轮按引用挂在首帧上，链值是纯内容哈希"
    );
    let logical_x = concat(logical_i1.clone(), &[a2.clone(), q3.clone()]);
    let x = call(&conn, "X");
    assert_eq!((x.0.as_deref(), x.1, x.2.clone()), (Some(i1.2.as_str()), 1, plain(&logical_x)));
    // 重连的全量帧：工具调用是客户端形态，和增量轮的链值对不上。最长公共前缀到首帧的回答为止
    // （回答是同一个 id），分叉点落在增量轮 I1 的内部：回答之后、工具调用之前
    let f2 = call(&conn, "F2");
    let fork_point = plain(&concat(h_f1.clone(), std::slice::from_ref(&a1)));
    assert_eq!(f2.0.as_deref(), Some(fork_point.as_str()), "挂在工具调用之前");
    assert_eq!(f2.1, 4, "工具调用、工具结果、之后的回答和新提问都在这一帧里");
    assert_eq!(f2.2, plain(&h_x));
    let q = Query::open(&dir.path().join("traces.sqlite")).unwrap();
    let prev = q.chain_prev(row_id(&conn, "F2")).unwrap().unwrap();
    assert_eq!((prev.row_id, prev.item_count, prev.via.as_str()), (row_id(&conn, "I1"), 0, "prefix"), "I1 在这个分叉上一项都不贡献");
    let i3 = call(&conn, "I3");
    assert_eq!(
        (i3.0.as_deref(), i3.1, i3.2.clone()),
        (Some(f2.2.as_str()), 1, plain(&h_i3)),
        "新连接里的增量轮接着这一帧往下，链值仍是纯内容哈希"
    );
    let i3b = call(&conn, "I3b");
    assert_eq!((i3b.0.as_deref(), i3b.2.clone()), (Some(f2.2.as_str()), plain(&h_i3b)));
    let f3 = call(&conn, "F3");
    assert_eq!((f3.0.as_deref(), f3.1), (Some(i3b.2.as_str()), 2), "再重连的全量帧挂在最新的一轮上，只多存 2 项");

    // 读侧：从最后一行往回走，收集请求侧的条目（各行的 delta；回答在各自的响应 blob 里）
    let walk = materialize(&conn, &dir.path().join("blobs"), &f3.2).unwrap();
    let mut expect = ids(&h_f1);
    expect.extend(ids(&[tc.clone(), tr.clone(), a2.clone(), q3.clone()]));
    expect.extend([one(&q4b), one(&a4b), one(&q5)]);
    assert_eq!(walk, expect, "请求侧：首帧的历史，然后是分叉点之后的条目（首帧的回答在它的响应 blob 里）");
    assert_eq!(q.chain_prev(row_id(&conn, "F3")).unwrap().unwrap().via, "chain_id");
    assert_eq!(q.chain_prev(row_id(&conn, "I3")).unwrap().unwrap().row_id, row_id(&conn, "F2"));
    assert_eq!(count(&conn), 7, "三帧预热不在这里：那是观测侧的事");
}

/// 引用指向有内容的行，请求里又把历史带了一遍（114 号决策表第 5 行）：按全量处理，
/// 挂到被引用的那一行上，只多存回答和新提问；不当成增量把整段历史重复存
#[test]
fn reference_plus_full_history_is_treated_as_full() {
    let dir = tempfile::tempdir().unwrap();
    let (q1, a1, q2) = (user("问1"), assistant("答1"), user("问2"));
    let s = open(dir.path());
    s.send(request(dir.path(), "r1", std::slice::from_ref(&q1), None, Some(false), None));
    s.send(answer("r1", "x1", vec![server(a1.clone())]));
    s.send(request(dir.path(), "r2", &[q1, a1.clone(), q2.clone()], Some("x1"), Some(false), None));
    drop(s);
    let conn = settled(dir.path());
    let (r1, r2) = (call(&conn, "r1"), call(&conn, "r2"));
    assert_eq!((r2.0.as_deref(), r2.1), (Some(r1.2.as_str()), 2));
    assert_eq!(r2.2, plain(dir.path(), &[user("问1"), a1, q2]), "链值是纯内容哈希");
}

/// 同上，但上一轮的回答是空的：请求里没有上一轮的回答可认，靠"上一轮自己的提问又在、
/// 后面还跟着新的提问"认出来
#[test]
fn full_history_with_a_reference_is_full_even_if_the_answer_was_empty() {
    let dir = tempfile::tempdir().unwrap();
    let (q1, q2) = (user("问1"), user("问2"));
    let s = open(dir.path());
    s.send(request(dir.path(), "r1", std::slice::from_ref(&q1), None, Some(false), None));
    s.send(answer("r1", "x1", vec![]));
    s.send(request(dir.path(), "r2", &[q1.clone(), q2.clone()], Some("x1"), Some(false), None));
    drop(s);
    let conn = settled(dir.path());
    let (r1, r2) = (call(&conn, "r1"), call(&conn, "r2"));
    assert_eq!((r2.0.as_deref(), r2.1), (Some(r1.2.as_str()), 1), "按全量挂到上一轮上，只多存新提问");
    assert_eq!(r2.2, plain(dir.path(), &[q1, q2]));
}

/// 断线后原样重发，中间没有工具调用：这一帧的历史和断掉的那一轮逐项相同，
/// 认出来是"同一段历史再来一次"，挂到它上面、delta 为空；之后的增量轮照常续上
#[test]
fn resent_history_without_tool_calls_is_a_retry_row() {
    let dir = tempfile::tempdir().unwrap();
    let (q1, a1, q2, a2, q3, a3, q4) = (
        user("问1"), assistant("答1"), user("问2"), assistant("答2"), user("问3"), assistant("答3"), user("问4"),
    );
    let items = |v: &[Value]| v.to_vec();
    let h1 = items(std::slice::from_ref(&q1));
    let h2 = items(&[q1.clone(), a1.clone(), q2.clone()]);
    let h3 = items(&[q1.clone(), a1.clone(), q2.clone(), a2.clone(), q3.clone()]);
    let h4 = items(&[q1.clone(), a1.clone(), q2.clone(), a2.clone(), q3.clone(), a3.clone(), q4.clone()]);
    let s = open(dir.path());
    let f = |key: &str, hist: &[Value], parent: Option<&str>| request(dir.path(), key, hist, parent, Some(false), None);
    s.send(f("F1", &h1, Some("warm_1")));
    s.send(answer("F1", "r1", vec![server(a1.clone())]));
    s.send(f("F2", std::slice::from_ref(&q2), Some("r1")));         // 增量轮
    s.send(answer("F2", "r2", vec![server(a2.clone())]));
    s.send(f("X", std::slice::from_ref(&q3), Some("r2")));          // 增量轮；没等到回答，连接断了
    s.send(f("again", &h3, Some("warm_2")));            // 重连后原样重发
    s.send(answer("again", "r3", vec![server(a3.clone())]));
    s.send(f("F4", &[q4], Some("r3")));                // 增量轮，引用的是重试行的回答
    drop(s);
    let conn = settled(dir.path());
    let (f1, f2, x, again, f4) = (
        call(&conn, "F1"), call(&conn, "F2"), call(&conn, "X"), call(&conn, "again"), call(&conn, "F4"),
    );
    let plain = |v: &[Value]| plain(dir.path(), v);
    assert_eq!((f1.0, f1.1, f1.2.clone()), (None, 1, plain(&h1)));
    assert_eq!((f2.0.as_deref(), f2.1, f2.2.clone()), (Some(f1.2.as_str()), 1, plain(&h2)));
    assert_eq!((x.0.as_deref(), x.1, x.2.clone()), (Some(f2.2.as_str()), 1, plain(&h3)), "增量轮的链值是纯内容哈希");
    assert_eq!((again.0.as_deref(), again.1), (Some(x.2.as_str()), 0), "原样重发：挂在断掉的那一轮上，一项也不多");
    assert!(again.2.starts_with(&format!("{}_retry:", x.2)), "链值让开唯一约束");
    assert_eq!(
        (f4.0.as_deref(), f4.1, f4.2.clone()),
        (Some(again.2.as_str()), 1, plain(&h4)),
        "重试成功之后的增量轮挂在重试行上；链值取后缀前面的摘要，算出来仍是纯内容哈希"
    );
}

fn row_id(conn: &Connection, key: &str) -> i64 {
    conn.query_row("SELECT id FROM calls WHERE runtime_key=?1", [key], |r| r.get(0))
        .unwrap()
}

/// 真 store:true：每轮都是引用 + 新输入。中途开始捕获时引用找不到，这时不能去查前缀——
/// 这类请求每轮带着同样的 instructions，前缀查找会命中别的对话的开头
#[test]
fn store_true_turn_whose_parent_is_unknown_stays_a_local_root() {
    let dir = tempfile::tempdir().unwrap();
    let (q1, tc, tr) = (user("问1"), tool_call("c1"), tool_output("c1"));
    let s = open(dir.path());
    // 开头相同的另一个对话
    s.send(request(dir.path(), "other", &[user("别的对话")], None, None, Some("系统提示")));
    for (key, store) in [("s1", None), ("s1b", Some(true)), ("s1dup", None)] {
        s.send(request(dir.path(), key, std::slice::from_ref(&q1), Some("resp_gone"), store, Some("系统提示")));
        s.send(answer(key, &format!("r_{key}"), vec![server(tc.clone())]));
    }
    s.send(request(dir.path(), "s2", &[tr], Some("r_s1"), None, Some("系统提示")));
    drop(s);
    let conn = settled(dir.path());

    let head = |items: &[Value]| mapped(dir.path(), items, Some("系统提示")).content_ids;
    assert_eq!(head(&[user("别的对话")])[..1], head(std::slice::from_ref(&q1))[..1], "前提：这些请求的 instructions 相同");
    for key in ["s1", "s1b", "s1dup"] {
        let r = call(&conn, key);
        assert_eq!(r.0, None, "{key}：引用找不到，是局部链首，不挂到别的对话上");
        assert!(r.2.starts_with("ar_") && !r.2.contains("_retry:"), "{key}：不是重试行");
    }
    assert_ne!(call(&conn, "s1").2, call(&conn, "s1dup").2, "内容完全相同的两段对话各自一行，不撞键");
    let s2 = call(&conn, "s2");
    assert_eq!((s2.0.as_deref(), s2.1), (Some(call(&conn, "s1").2.as_str()), 1), "之后按引用续上");
}

/// 头部的 instructions、tools 每轮都带，不是历史：按引用的增量轮不能因此被当成"又带了全量历史"
#[test]
fn request_head_is_not_history() {
    let dir = tempfile::tempdir().unwrap();
    let (q1, a1, q2) = (user("问1"), assistant("答1"), user("问2"));
    let body = |items: &[Value], parent: Option<&str>| {
        let mut b = json!({"model":"m", "store":false, "instructions":"系统提示",
                           "tools":[{"type":"function","name":"shell","parameters":{"type":"object"}}], "input":items});
        if let Some(p) = parent {
            b["previous_response_id"] = json!(p);
        }
        b
    };
    let chain_of = |b: &Value| {
        map_request("OpenAiResponses", &b.to_string(), &BlobsDir(Some(dir.path().join("blobs"))))
            .unwrap()
            .chain_id
    };
    let s = open(dir.path());
    s.send(start(dir.path(), "F1", body(std::slice::from_ref(&q1), Some("warm_1"))));
    s.send(answer("F1", "r1", vec![server(a1.clone())]));
    s.send(start(dir.path(), "I1", body(std::slice::from_ref(&q2), Some("r1"))));
    drop(s);
    let conn = settled(dir.path());
    let (f1, i1) = (call(&conn, "F1"), call(&conn, "I1"));
    assert_eq!((f1.0, f1.1), (None, 3), "首帧：instructions、tools、新提问");
    assert_eq!(
        (i1.0.as_deref(), i1.1, i1.2.clone()),
        (Some(f1.2.as_str()), 1, chain_of(&body(&[q1, a1, q2], None))),
        "增量轮按引用接上，只存新提问；链值等于当初全量发时的值"
    );
}

/// 没写 store（历史在服务端）的请求按引用续算，不看请求里带了什么：
/// 这类请求查前缀会命中别的对话的开头
#[test]
fn store_true_by_reference_never_looks_up_prefixes() {
    let dir = tempfile::tempdir().unwrap();
    let (q1, a1, q2) = (user("问1"), assistant("答1"), user("问2"));
    let s = open(dir.path());
    s.send(request(dir.path(), "s1", std::slice::from_ref(&q1), Some("resp_gone"), None, None));
    s.send(answer("s1", "r1", vec![server(a1.clone())]));
    s.send(request(dir.path(), "s2", &[a1, q2], Some("r1"), None, None));
    drop(s);
    let conn = settled(dir.path());
    let (s1, s2) = (call(&conn, "s1"), call(&conn, "s2"));
    assert_eq!((s2.0.as_deref(), s2.1), (Some(s1.2.as_str()), 2), "带着上一轮的回答，也按引用挂在它下面");
}

/// 引用指向一个没有内容的行（预热帧留下的空壳），请求头写着 store:false：按全量处理
#[test]
fn reference_to_an_empty_row_with_store_false_is_full_history() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, q) = (user("a"), user("b"), user("问"));
    drop(open(dir.path())); // 建库
    let conn = settled(dir.path());
    conn.execute(
        "INSERT INTO calls (ts_ms, runtime_key, chain_id, provider, completeness, response_ref)
         VALUES (1, 'rt:warm', 'ar:fallback:rt:warm', 'OpenAiResponses', 'Complete', 'warm')",
        [],
    )
    .unwrap();
    drop(conn);
    let s = open(dir.path());
    s.send(request(dir.path(), "ctx", &[a.clone(), b.clone()], None, Some(false), None));
    s.send(request(dir.path(), "F", &[a, b, q.clone()], Some("warm"), Some(false), None));
    drop(s);
    let conn = settled(dir.path());
    let f = call(&conn, "F");
    assert_eq!((f.0.as_deref(), f.1), (Some(call(&conn, "ctx").2.as_str()), 1), "按全量挂到已有的历史上，不挂到空壳上");
    assert_eq!(f.2, plain(dir.path(), &[user("a"), user("b"), q]));
}

/// 普通 HTTP 客户端把同一段历史又发了一次（重新生成）：两行都留，之后的请求挂在最新的那行上
#[test]
fn http_history_sent_twice_keeps_both_rows() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, a1, q2) = (user("a"), user("b"), assistant("答"), user("问2"));
    let s = open(dir.path());
    s.send(request(dir.path(), "r1", &[a.clone(), b.clone()], None, Some(false), None));
    s.send(answer("r1", "x1", vec![server(a1.clone())]));
    s.send(request(dir.path(), "r1b", &[a.clone(), b.clone()], None, Some(false), None));
    s.send(answer("r1b", "x1b", vec![server(a1.clone())]));
    s.send(request(dir.path(), "r2", &[a, b, a1, q2], None, Some(false), None));
    drop(s);
    let conn = settled(dir.path());
    let (r1, r1b, r2) = (call(&conn, "r1"), call(&conn, "r1b"), call(&conn, "r2"));
    assert_eq!(r1b.0.as_deref(), Some(r1.2.as_str()));
    assert_eq!(r1b.1, 0);
    assert_eq!(r2.0.as_deref(), Some(r1b.2.as_str()), "精确命中 r1 的链值时，认的是再来一次的那一行");
    assert_eq!(r2.1, 2, "上一轮的回答是新条目，连同新提问一起存");
    let q = Query::open(&dir.path().join("traces.sqlite")).unwrap();
    let prev = q.chain_prev(row_id(&conn, "r2")).unwrap().unwrap();
    assert_eq!((prev.row_id, prev.via.as_str()), (row_id(&conn, "r1b"), "chain_id"));
}

/// 读侧截断：分叉点落在一条多条目的增量行中间。
/// 增量行的链值在挂载点和 delta 之间还有父行的回答，截断要把回答先算进去
#[test]
fn fork_inside_an_incremental_row_truncates_correctly() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, c, a1) = (user("a"), user("b"), user("c"), assistant("答"));
    let (d, e, f, z) = (user("d"), user("e"), user("f"), user("z"));
    let s = open(dir.path());
    s.send(request(dir.path(), "t1", &[a.clone(), b.clone(), c.clone()], None, Some(false), None));
    s.send(answer("t1", "rt1", vec![server(a1.clone())]));
    s.send(request(dir.path(), "t2", &[d.clone(), e, f], Some("rt1"), Some(false), None));
    // 回到 d 之后改了一句
    let fork = request(dir.path(), "fork", &[a.clone(), b.clone(), c.clone(), a1.clone(), d.clone(), z.clone()], None, Some(false), None);
    let fork_chain = match &fork {
        StoreEvent::CallStart { chain_id, .. } => chain_id.clone(),
        _ => unreachable!(),
    };
    s.send(fork);
    drop(s);
    let conn = settled(dir.path());

    let t2 = call(&conn, "t2");
    assert_eq!((t2.1, t2.0.is_some()), (3, true));
    let fr = call(&conn, "fork");
    assert_eq!((fr.1, fr.2.clone()), (1, fork_chain.clone()), "只多存改的那一句");
    let q = Query::open(&dir.path().join("traces.sqlite")).unwrap();
    let prev = q.chain_prev(row_id(&conn, "fork")).unwrap().unwrap();
    assert_eq!((prev.row_id, prev.item_count, prev.via.as_str()), (row_id(&conn, "t2"), 1, "prefix"), "父节点只贡献 d 这一项");
    let walk = materialize(&conn, &dir.path().join("blobs"), &fork_chain).unwrap();
    assert_eq!(walk, ids_of(dir.path(), &[a.clone(), b.clone(), c.clone(), d.clone(), z.clone()]), "请求侧：a b c d z（回答在 t1 的响应 blob 里）");
}
