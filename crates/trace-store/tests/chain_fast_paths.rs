//! 119 号：落库的三处提速不改结果。经 Store 写入、读回断言。
//!
//! - 前缀索引只写挂载点之后的候选，不再出现"指错行"的条目
//! - 一行和它的前缀索引一起落库
//! - 库里没有这段历史时不逐个候选查；写线程重启后从库重建"第一步"集合
//! - 增量轮的请求开头没有 sy_/tl_ 时不回溯父链，结果不变

use llm_inspector_llm_protocol::canonical::{BlobsDir, TYPE_USER, make_content_id, map_request};
use llm_inspector_llm_protocol::chain_values;
use llm_inspector_trace_store::{Store, StoreConfig, StoreEvent};
use rusqlite::Connection;
use serde_json::json;

fn id(dir: &std::path::Path, text: &str) -> String {
    make_content_id(TYPE_USER, &json!(text), &BlobsDir(Some(dir.join("blobs"))))
}

/// 全量请求的 CallStart：链值、候选、chain_m1 都按真实映射算
fn start(dir: &std::path::Path, key: &str, texts: &[&str], parent: Option<&str>) -> StoreEvent {
    let ids: Vec<String> = texts.iter().map(|t| id(dir, t)).collect();
    let (chain_id, steps) = chain_values(&ids);
    let mut mount_candidates = steps.clone();
    mount_candidates.pop();
    mount_candidates.reverse();
    StoreEvent::CallStart {
        flow: 1,
        chain_id,
        mount_candidates,
        content_ids: ids,
        chain_m1: if steps.len() >= 2 {
            steps[steps.len() - 2].clone()
        } else {
            String::new()
        },
        head_json: "{}".into(),
        runtime_key: key.into(),
        source: "test".into(),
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

fn open(dir: &std::path::Path) -> Store {
    Store::open_with(dir, StoreConfig::default()).unwrap()
}

/// 关掉写线程（排空队列）后打开只读连接
fn settled(dir: &std::path::Path) -> Connection {
    Connection::open(dir.join("traces.sqlite")).unwrap()
}

/// (prev_id, delta 的项数, chain_id)
fn call(conn: &Connection, key: &str) -> (Option<String>, usize, String) {
    conn.query_row(
        "SELECT prev_id, delta, chain_id FROM calls WHERE runtime_key=?1",
        [key],
        |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?
                    .map(|d| d.split(',').filter(|s| !s.is_empty()).count())
                    .unwrap_or(0),
                r.get(2)?,
            ))
        },
    )
    .unwrap()
}

fn index(conn: &Connection) -> Vec<(String, i64)> {
    conn.prepare("SELECT chain_value, row_id FROM chain_prefixes ORDER BY chain_value")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

/// 值等于某行的 chain_id、却指向另一行的条目数
fn mispointed(conn: &Connection) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM chain_prefixes p JOIN calls o ON o.chain_id = p.chain_value
         WHERE o.id != p.row_id",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn prefix_index_holds_only_steps_after_the_mount() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    let (a, b, c, d, e, f, g, x) = ("a", "b", "c", "d", "e", "f", "g", "x");
    s.send(start(dir.path(), "r1", &[a, b, c], None));
    s.send(start(dir.path(), "r2", &[a, b, c, d, e], None));
    s.send(start(dir.path(), "r3", &[a, b, c, d, e, f, g], None));
    s.send(start(dir.path(), "f1", &[a, b, x], None)); // 退回到 r1 的最后一项之前
    drop(s);
    let conn = settled(dir.path());

    let chain = |texts: &[&str]| chain_values(&texts.iter().map(|t| id(dir.path(), t)).collect::<Vec<_>>()).0;
    assert_eq!(call(&conn, "r1"), (None, 3, chain(&[a, b, c])));
    assert_eq!(call(&conn, "r2"), (Some(chain(&[a, b, c])), 2, chain(&[a, b, c, d, e])));
    assert_eq!(call(&conn, "r3"), (Some(chain(&[a, b, c, d, e])), 2, chain(&[a, b, c, d, e, f, g])));
    // K=1：prev_id 是 r1 的 chain_m1
    let (_, steps) = chain_values(&[id(dir.path(), a), id(dir.path(), b), id(dir.path(), c)]);
    assert_eq!(call(&conn, "f1").0, Some(steps[1].clone()));
    assert_eq!(call(&conn, "f1").1, 1);

    // 索引里只有各行 delta 里面的前缀：r1 两步，r2 一步，r3 一步。
    // f1 的 delta 只有一项，没有中间前缀，不写
    assert_eq!(index(&conn).len(), 4, "{:?}", index(&conn));
    assert_eq!(mispointed(&conn), 0, "不再有指错行的条目");
}

#[test]
fn first_steps_are_rebuilt_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b, c, d, e, q, x, z) = ("a", "b", "c", "d", "e", "q", "x", "z");
    let id = |t: &str| id(dir.path(), t);
    let chain = |texts: &[&str]| chain_values(&texts.iter().map(|t| id(t)).collect::<Vec<_>>()).0;
    {
        let s = open(dir.path());
        s.send(start(dir.path(), "r1", &[a, b, c], None));
        s.send(start(dir.path(), "r2", &[a, b, c, d], None));
    }
    // 重启：写线程换了一个，"第一步"集合只能从库里重建
    let s = open(dir.path());
    s.send(start(dir.path(), "r3", &[a, b, c, d, e], None));
    s.send(start(dir.path(), "n1", &[z], None)); // 库里没有以 z 开头的历史
    s.send(start(dir.path(), "s1", &[a, q], None)); // 只和别人共用第一项
    s.send(start(dir.path(), "k1", &[a, b, x], None)); // 挂在 r1 的 chain_m1 上
    drop(s);
    let conn = settled(dir.path());

    assert_eq!(call(&conn, "r3"), (Some(chain(&[a, b, c, d])), 1, chain(&[a, b, c, d, e])));
    assert_eq!(call(&conn, "n1"), (None, 1, chain(&[z])));
    assert_eq!(call(&conn, "s1").0, Some(chain(&[a])), "第一步在库里，照常逐个候选查");
    assert_eq!(call(&conn, "s1").1, 1);
    let (_, steps) = chain_values(&[id(a), id(b), id(c)]);
    assert_eq!(call(&conn, "k1").0, Some(steps[1].clone()));
    assert_eq!(mispointed(&conn), 0);
}

#[test]
fn new_history_in_the_same_process_is_known_after_it_lands() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.send(start(dir.path(), "r1", &["a", "b"], None));
    s.send(start(dir.path(), "r2", &["a", "b", "c"], None));
    drop(s);
    let conn = settled(dir.path());
    let chain = |texts: &[&str]| chain_values(&texts.iter().map(|t| id(dir.path(), t)).collect::<Vec<_>>()).0;
    assert_eq!(call(&conn, "r2"), (Some(chain(&["a", "b"])), 1, chain(&["a", "b", "c"])));
}

/// 只有一项的请求没有候选。"第一步"必须照样算出来、登记上，
/// 否则这段对话的下一轮会被当成全新对话（119 号实施时测试抓到的 bug）
#[test]
fn a_single_item_root_is_known_to_the_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let chain = |texts: &[&str]| chain_values(&texts.iter().map(|t| id(dir.path(), t)).collect::<Vec<_>>()).0;
    {
        let s = open(dir.path());
        s.send(start(dir.path(), "r1", &["a"], None));
        s.send(start(dir.path(), "r2", &["a", "b"], None));
    }
    let s = open(dir.path());
    s.send(start(dir.path(), "r3", &["a", "b", "c"], None));
    drop(s);
    let conn = settled(dir.path());
    assert_eq!(call(&conn, "r1"), (None, 1, chain(&["a"])));
    assert_eq!(call(&conn, "r2"), (Some(chain(&["a"])), 1, chain(&["a", "b"])), "同一个写线程里");
    assert_eq!(call(&conn, "r3"), (Some(chain(&["a", "b"])), 1, chain(&["a", "b", "c"])), "重启之后");
}

/// 正常只有一个写进程，但别的进程也可能往同一个库写（比如开发用的 proxy 命令）。
/// 对方写的根行，这一边的"库里有哪些历史"必须跟上，否则接着那段历史往下聊会被当成新对话
#[test]
fn roots_written_by_another_store_become_known() {
    let dir = tempfile::tempdir().unwrap();
    let chain = |texts: &[&str]| chain_values(&texts.iter().map(|t| id(dir.path(), t)).collect::<Vec<_>>()).0;
    let a = open(dir.path());
    a.send(start(dir.path(), "a1", &["a", "b"], None));
    {
        let b = open(dir.path()); // 第二个写进程
        b.send(start(dir.path(), "b1", &["x", "y"], None));
    } // b 先写完、关掉
    a.send(start(dir.path(), "a2", &["x", "y", "z"], None)); // 接着 b 写的那段历史
    drop(a);
    let conn = settled(dir.path());
    assert_eq!(call(&conn, "a2"), (Some(chain(&["x", "y"])), 1, chain(&["x", "y", "z"])));
}

/// 带引用的增量轮，请求里没有 sy_/tl_（codex 的帧都是这样）：不去头部，也不回溯父链。
/// 结果必须和以前一样：挂在父行上，delta 只有新输入，之后的全量能挂回来。
#[test]
fn incremental_turn_without_instructions_mounts_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let blobs = BlobsDir(Some(dir.path().join("blobs")));
    let req = |input: serde_json::Value, parent: Option<&str>| {
        let m = map_request(
            "OpenAiResponses",
            &json!({"model":"m","input":input}).to_string(),
            &blobs,
        )
        .unwrap();
        StoreEvent::CallStart {
            flow: 1,
            chain_id: m.chain_id,
            mount_candidates: m.mount_candidates,
            content_ids: m.content_ids,
            chain_m1: m.chain_m1,
            head_json: "{}".into(),
            runtime_key: String::new(),
            source: "test".into(),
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
    };
    let with_key = |mut ev: StoreEvent, key: &str| {
        if let StoreEvent::CallStart { runtime_key, .. } = &mut ev {
            *runtime_key = key.into();
        }
        ev
    };
    let end = |key: &str, resp: &str| StoreEvent::CallEnd {
        call_id: key.into(),
        response: json!({"id": resp, "output": [
            {"type":"message","id":"msg","status":"completed","role":"assistant",
             "content":[{"type":"output_text","text":"好"}]},
            {"type":"function_call","id":"fc","status":"completed","call_id":"c1","name":"shell","arguments":"{}"}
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
    };
    let user = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"查"}]});
    let tool_out = json!({"type":"function_call_output","call_id":"c1","output":"ok"});

    let s = open(dir.path());
    s.send(with_key(req(json!([user]), None), "t1"));
    s.send(end("t1", "resp_1"));
    s.send(with_key(req(json!([tool_out]), Some("resp_1")), "t2"));
    s.send(end("t2", "resp_2"));
    s.send(with_key(
        req(
            json!([
                user,
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"好"}]},
                {"type":"function_call","call_id":"c1","name":"shell","arguments":"{}"},
                tool_out,
                {"type":"message","role":"user","content":[{"type":"input_text","text":"继续"}]}
            ]),
            None,
        ),
        "t3",
    ));
    drop(s);
    let conn = settled(dir.path());

    let (p1, _, c1) = call(&conn, "t1");
    let (p2, n2, c2) = call(&conn, "t2");
    assert_eq!(p1, None);
    assert_eq!(p2.as_deref(), Some(c1.as_str()), "增量轮按引用接到父行");
    assert_eq!(n2, 1, "delta 只有新输入");
    let (p3, n3, _) = call(&conn, "t3");
    assert_eq!(p3.as_deref(), Some(c2.as_str()), "之后的全量精确挂到增量轮上");
    assert_eq!(n3, 1, "全量只多存本轮新输入");
}

/// 同一段历史再来一次（118 号）：不再被唯一约束挡掉，而是多留一行，挂在第一行上，delta 为空。
/// 第一行和它的索引原样不动；再来一次的那一行不写索引
#[test]
fn same_history_again_adds_a_row_and_leaves_the_index_intact() {
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path());
    s.send(start(dir.path(), "r1a", &["a", "b", "c"], None));
    s.send(start(dir.path(), "r1b", &["a", "b", "c"], None));
    drop(s);
    let conn = settled(dir.path());
    let n: i64 = conn.query_row("SELECT count(*) FROM calls", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 2, "两次都在");
    let (first, second) = (call(&conn, "r1a"), call(&conn, "r1b"));
    assert_eq!(second.0.as_deref(), Some(first.2.as_str()), "再来一次的那一行挂在第一行上");
    assert_eq!(second.1, 0, "它一项也不多");
    assert!(second.2.starts_with(&format!("{}_retry:", first.2)));
    assert_eq!(index(&conn).len(), 2, "根行两步；再来一次的那一行不写索引");
}
