//! 100 号 Step 2：仓库里的真实方言 → 引擎 → 派发器 → 数据库 → 读回。
//! 事件按线上格式构造（POST 体 = 表单字段 + base64 protobuf；回答流 = 长度前缀帧）。

use base64::Engine;
use llm_inspector_dialect_js::v4::JsEvent;
use llm_inspector_llm_protocol::canonical::{
    BlobsDir, TYPE_USER, make_content_id, map_response, map_response_in,
};
use llm_inspector_runtime_config::RoutesConfig;
use llm_inspector_trace_store::remote::StoreEndpoint;
use llm_inspector_trace_store::{Query, Store, StoreConfig};
use llm_inspector_transport::observe::v4::{FlowMetas, V4Dialect, V4Dispatcher};

const SESSION: &str = "c_7854d394b1037b8f";
const URL: &str =
    "https://geminiweb-pa.clients6.google.com/v1/processSession?VER=8&gsessionid=G1&SID=S1";
const IDLE: u64 = 10 * 60 * 1000 + 2_000; // conv 回收阈值（10 分钟）+ 一拍

struct Rig {
    d: V4Dispatcher,
    store: StoreEndpoint,
    dir: tempfile::TempDir,
    ts: u64,
}

fn rig() -> Rig {
    let dialects = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dialects");
    // 125 号：官方默认路由表不再硬编码方言；测试里显式装配 web-gemini 路由
    let source = std::fs::read_to_string(dialects.join("web-gemini.js")).unwrap();
    let rule = llm_inspector_runtime_config::RouteRule {
        id: "dialect-web-gemini".into(),
        enabled: true,
        note: None,
        r#match: llm_inspector_runtime_config::RouteMatch {
            hosts: vec!["geminiweb-pa.clients6.google.com".into()],
            methods: vec!["POST".into(), "GET".into()],
            path_prefix: Some("/v1/processSession".into()),
            ..Default::default()
        },
        target: llm_inspector_runtime_config::RouteTarget::Dialect("web-gemini".into()),
        conversation_key: Some("query:gsessionid".into()),
        source: Some("gemini.google.com".into()),
        provider: Some("google".into()),
    };
    let dir = tempfile::tempdir().unwrap();
    let store = StoreEndpoint::Local(Store::open_with(dir.path(), StoreConfig::default()).unwrap());
    Rig {
        d: V4Dispatcher::new(vec![V4Dialect::start(&rule, &source).unwrap()]),
        store,
        dir,
        ts: 1_000,
    }
}

fn metas() -> FlowMetas {
    [(
        7,
        (
            Some(42),
            Some("Edge Helper".into()),
            "geminiweb-pa.clients6.google.com".into(),
        ),
    )]
    .into()
}

// ―― protobuf 小工具：path 从外到内的字段号 ――
fn varint(mut n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while n >= 0x80 {
        out.push((n & 0x7f) as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
    out
}

/// 叶子消息依次包进 path（最外层在前）；标签与长度都按变长整数编码
fn msg(path: &[u8], leaf: &[u8]) -> Vec<u8> {
    let mut m = leaf.to_vec();
    for no in path.iter().rev() {
        let mut f = varint((*no as usize) << 3 | 2);
        f.extend(varint(m.len()));
        f.extend(m);
        m = f;
    }
    m
}

/// 回答附带的生成文件（候选下的字段 31）：10 文件名、5 正文、14.5 类型
fn file(name: &str, content: &str) -> Vec<u8> {
    [
        msg(&[10], name.as_bytes()),
        msg(&[5], content.as_bytes()),
        msg(&[14], &msg(&[5], b"markdown")),
    ]
    .concat()
}

/// 一帧快照里候选 [4,4,5] 的内容：正文在 [2,1]，可带一个生成文件
fn cand(text: &str, file: Option<&[u8]>) -> Vec<u8> {
    let mut c = msg(&[2, 1], text.as_bytes());
    if let Some(f) = file {
        c.extend(msg(&[31], f));
    }
    c
}

fn form(payload: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(payload);
    format!(
        "count=1&req0___data__={}",
        b64.replace('+', "%2B")
            .replace('/', "%2F")
            .replace('=', "%3D")
    )
}

fn ur_id(text: &str) -> String {
    make_content_id(TYPE_USER, &serde_json::json!(text), &BlobsDir(None))
}

impl Rig {
    fn post(&mut self, payload: &[u8]) {
        let ts = self.ts;
        self.d.on_request(0, 7, URL, "POST", &form(payload), ts);
    }
    /// 回答流：带正文的快照帧，前后夹 noop 心跳；整段切成两个 chunk（跨 chunk 缓冲）
    fn answer(&mut self, text: &str) {
        self.answer_at(&[2, 1], text);
    }

    /// `text_path`：正文在候选 [4,4,5] 之下的路径（线上换过位置）
    fn answer_at(&mut self, text_path: &[u8], text: &str) {
        self.snapshots(&[msg(text_path, text.as_bytes())]);
    }

    /// 回答流：`candidates` 每个元素是一帧快照里候选 [4,4,5] 的内容（每帧一个到此刻为止的快照）；
    /// 前后夹 noop 心跳；整段切成两个 chunk（跨 chunk 缓冲）
    fn snapshots(&mut self, candidates: &[Vec<u8>]) {
        // 一棵树：2{7{1{2{1:响应 id} 4{4{5{…候选}}}}}}}
        let frames: String = candidates
            .iter()
            .enumerate()
            .map(|(i, cand)| {
                let inner = [msg(&[2, 1], b"r_313a5a30f3663a4e"), msg(&[4, 4, 5], cand)].concat();
                let payload = msg(&[2], &msg(&[7], &msg(&[1], &inner)));
                let b64 = base64::engine::general_purpose::STANDARD.encode(payload);
                let json = format!("[[{},[\"{b64}\"]]]", i + 4);
                format!("{}\n{json}", json.len())
            })
            .collect();
        let stream = format!("14\n[[1,[\"noop\"]]]{frames}14\n[[9,[\"noop\"]]]");
        let (a, b) = stream.split_at(stream.len() / 2);
        for part in [a, b] {
            self.ts += 100;
            let ts = self.ts;
            self.d.dispatch(
                0,
                "G1",
                JsEvent::ResponseChunk {
                    ts,
                    flow: 7,
                    chunk: part.into(),
                },
            );
        }
    }
    /// 引擎线程是异步的：派发一拍后等它处理完，再收一次 emit
    fn tick(&mut self, ms: u64) {
        self.ts += ms;
        for _ in 0..2 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            self.d.on_tick(self.ts, &self.store, &metas());
        }
    }
    fn terminate(&mut self) {
        let ts = self.ts;
        self.d
            .on_request(0, 7, &format!("{URL}&TYPE=terminate"), "POST", "", ts);
    }

    /// 一轮：头部包（会话 id；`in_header` 时提问和自动标题也在这里）+ 可选新输入包 + 回答 + 收尾
    fn turn(&mut self, prompt: &str, in_header: bool, text: &str) {
        let mut inner = msg(&[72, 1], SESSION.as_bytes());
        if in_header {
            inner.extend(msg(&[1, 1], prompt.as_bytes()));
            inner.extend(msg(&[85, 2], "自动起的标题".as_bytes()));
        }
        self.post(&msg(&[1, 8, 5, 1], &inner));
        if !in_header {
            self.post(&msg(&[2, 9, 1], prompt.as_bytes()));
        }
        self.answer(text);
        self.terminate();
    }

    /// 写线程还在跑时偷看一眼库（WAL 只读连接）
    fn peek(&self) -> rusqlite::Connection {
        rusqlite::Connection::open_with_flags(
            self.dir.path().join("traces.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
    }
    /// 关闭写线程（排空队列）后打开只读连接
    fn conn(self) -> (tempfile::TempDir, rusqlite::Connection) {
        let db = self.dir.path().join("traces.sqlite");
        drop(self.store);
        let conn = rusqlite::Connection::open(db).unwrap();
        (self.dir, conn)
    }
}

type Row = (
    Option<String>,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

/// (prev_id, delta, chain_id, stop_reason, completeness, response_ref, session_ref, response_blob_ref, pid)，按行序
fn rows(conn: &rusqlite::Connection) -> Vec<Row> {
    conn.prepare("SELECT prev_id, delta, chain_id, stop_reason, completeness, response_ref, session_ref, response_blob_ref, pid
                  FROM calls ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn blob(dir: &tempfile::TempDir, r: &Row) -> String {
    std::fs::read_to_string(dir.path().join("blobs").join(r.7.as_ref().unwrap())).unwrap()
}

#[test]
fn turn_with_prompt_in_input_packet() {
    let mut r = rig();
    r.turn("在不？", false, "在的，请说！");
    r.tick(10_000);
    let (dir, conn) = r.conn();
    let rows = rows(&conn);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (row.3.as_deref(), row.4.as_str()),
        (Some("done"), "Complete")
    );
    assert_eq!(
        row.1,
        ur_id("在不？"),
        "短提问（base64 不足 64 字符）不能丢"
    );
    assert_eq!(
        (row.5.as_deref(), row.6.as_deref()),
        (Some("r_313a5a30f3663a4e"), Some(SESSION))
    );
    assert_eq!(row.8, Some(42), "归属由宿主按 flow 补齐");
    let json = blob(&dir, row);
    let response = serde_json::from_str::<serde_json::Value>(&json).unwrap();
    assert_eq!(response["text"], "在的，请说！");
    assert!(
        response.get("files").is_none(),
        "不带文件的轮次：响应 blob 没有 files"
    );
    let items = map_response("google", &json);
    assert_eq!((items.len(), items[0].type_prefix.as_str()), (1, "rs_"));
}

/// 13:38 那轮的形态：提问在头部包里，旁边还有一个自动起的标题（不能当成提问）。
#[test]
fn turn_with_prompt_in_header_packet() {
    let mut r = rig();
    r.turn("eBPF 是什么？", true, "一项内核技术");
    r.tick(10_000);
    let (_dir, conn) = r.conn();
    let rows = rows(&conn);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, ur_id("eBPF 是什么？"));
    assert_eq!(rows[0].3.as_deref(), Some("done"));
}

/// 12-06 的实录里正文在候选下的 [38,1,1]（后来才挪到 [2,1]）。
#[test]
fn answer_text_in_legacy_path() {
    let mut r = rig();
    r.post(&msg(&[1, 8, 5, 1], &msg(&[72, 1], SESSION.as_bytes())));
    r.post(&msg(&[2, 9, 1], "在不？".as_bytes()));
    r.answer_at(&[38, 1, 1], "旧格式的回答");
    r.terminate();
    r.tick(1_000);
    let (dir, conn) = r.conn();
    let rows = rows(&conn);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&blob(&dir, &rows[0])).unwrap()["text"],
        "旧格式的回答"
    );
}

/// 108 号：回答附带的生成文件（候选下字段 31，流式生成）落成 gf_ blob。
/// 收尾包到达时文件还在长 → 先不结案，等它 2 秒不变再结，晚于收尾包的尾部不丢。
#[test]
fn generated_file_recorded_whole() {
    let mut r = rig();
    r.post(&msg(&[1, 8, 5, 1], &msg(&[72, 1], SESSION.as_bytes())));
    r.post(&msg(&[2, 9, 1], "给我一份说明".as_bytes()));
    let whole = format!("标题\n{}", "正文。".repeat(400));
    let part = |n: usize| whole.chars().take(n).collect::<String>();
    r.snapshots(&[
        cand("正在生成…", Some(&file("notes.md", &part(40)))),
        cand("正在生成…", Some(&file("notes.md", &part(900)))),
        cand("正文写完了", Some(&file("notes.md", &part(1500)))),
    ]);
    r.terminate(); // 文件刚变过：先不结案
    r.snapshots(&[cand("正文写完了", Some(&file("notes.md", &whole)))]);
    r.tick(1_000);
    assert_eq!(
        rows(&r.peek())[0].4,
        "Pending",
        "文件静默不满 2 秒，不能拿截断的内容结案"
    );
    r.tick(1_500);

    let (dir, conn) = r.conn();
    let rows = rows(&conn);
    assert_eq!(
        (rows[0].3.as_deref(), rows[0].4.as_str()),
        (Some("done"), "Complete")
    );
    let json = blob(&dir, &rows[0]);
    let response = serde_json::from_str::<serde_json::Value>(&json).unwrap();
    assert_eq!(response["text"], "正文写完了");
    let id = response["files"][0]
        .as_str()
        .expect("响应 blob 应记下文件 id");
    let stored = std::fs::read_to_string(dir.path().join("blobs").join(id)).unwrap();
    let gf: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        (gf["name"].as_str(), gf["type"].as_str()),
        (Some("notes.md"), Some("markdown"))
    );
    assert_eq!(
        gf["content"].as_str(),
        Some(whole.as_str()),
        "要的是收尾包之后才到的那份完整内容"
    );
    // 读侧：按 id 取 blob 展开成 gf_ 条目（思维链、正文、文件）
    let items = map_response_in("google", &json, &BlobsDir(Some(dir.path().join("blobs"))));
    assert_eq!(
        items
            .iter()
            .map(|i| i.type_prefix.as_str())
            .collect::<Vec<_>>(),
        ["rs_", "gf_"]
    );
    assert_eq!(
        (items[1].id.as_str(), items[1].content.as_str()),
        (id, stored.as_str())
    );
}

/// 108 号验收：两轮带了同一份文件 → blob 只有一份（内容寻址）。
/// 文件早就停了的轮次照旧在收尾包上立即结案。
#[test]
fn same_file_in_two_turns_is_one_blob() {
    let mut r = rig();
    for prompt in ["第一问", "第二问"] {
        r.post(&msg(&[2, 9, 1], prompt.as_bytes()));
        r.snapshots(&[cand("给", Some(&file("a.md", "# 同一份")))]);
        r.tick(2_100);
        r.terminate();
    }
    r.tick(10); // 引擎线程是异步的：等它把最后一个收尾包处理完
    let (dir, conn) = r.conn();
    let rows = rows(&conn);
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| (r.3.as_deref(), r.4.as_str()) == (Some("done"), "Complete")),
        "文件静默满 2 秒后收尾：不等、立即结案"
    );
    let ids: Vec<String> = rows
        .iter()
        .map(|row| {
            serde_json::from_str::<serde_json::Value>(&blob(&dir, row)).unwrap()["files"][0]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(ids[0], ids[1], "同一份文件同一个 id");
    assert_eq!(
        std::fs::read_dir(dir.path().join("blobs"))
            .unwrap()
            .filter(|e| e
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("gf_"))
            .count(),
        1
    );
}

/// 只有文件、没有正文的回答：承载它的连接关闭即结案，文件不丢。
#[test]
fn file_only_answer_closes_with_flow() {
    let mut r = rig();
    r.post(&msg(&[2, 9, 1], "只给文件".as_bytes()));
    r.snapshots(&[cand("", Some(&file("only.txt", "只有文件")))]);
    let ts = r.ts;
    r.d.dispatch(0, "G1", JsEvent::FlowClose { ts, flow: 7 });
    r.tick(10_000);
    let (dir, conn) = r.conn();
    let rows = rows(&conn);
    assert_eq!(
        (rows[0].3.as_deref(), rows[0].4.as_str()),
        (Some("done"), "Complete")
    );
    let response = serde_json::from_str::<serde_json::Value>(&blob(&dir, &rows[0])).unwrap();
    assert_eq!(response["files"].as_array().map(Vec::len), Some(1));
}

/// 100 号验收 2：同会话三轮（短提问 + 两轮"继续"），三行都在、逐轮相接、可回溯。
#[test]
fn three_turns_same_session_chain_up() {
    let mut r = rig();
    for prompt in ["在不？", "继续", "继续"] {
        r.turn(prompt, false, "答");
    }
    r.tick(10_000);
    let (dir, conn) = r.conn();
    let rows = rows(&conn);
    assert_eq!(rows.len(), 3, "两轮相同的「继续」不能撞键");
    assert_eq!(rows[0].0, None);
    assert_eq!(rows[1].0.as_deref(), Some(rows[0].2.as_str()));
    assert_eq!(rows[2].0.as_deref(), Some(rows[1].2.as_str()));
    assert_eq!(
        (rows[1].1.as_str(), rows[2].1.as_str()),
        (ur_id("继续").as_str(), ur_id("继续").as_str())
    );
    // 读侧：沿 prev 从第 3 轮回溯到第 1 轮
    let q = Query::open(&dir.path().join("traces.sqlite")).unwrap();
    let p2 = q.chain_prev(3).unwrap().expect("第 3 轮应有上一轮");
    assert_eq!((p2.row_id, p2.via.as_str()), (2, "chain_id"));
    assert_eq!(q.chain_prev(p2.row_id).unwrap().unwrap().row_id, 1);
    assert!(q.chain_prev(1).unwrap().is_none(), "第 1 轮是链首");
}

#[test]
fn new_question_supersedes_open_turn() {
    let mut r = rig();
    r.post(&msg(&[1, 8, 5, 1], &msg(&[72, 1], SESSION.as_bytes())));
    r.post(&msg(&[2, 9, 1], "第一问".as_bytes()));
    r.answer("答到一半"); // 不发 terminate：下一问到来时它还没结案
    r.post(&msg(&[2, 9, 1], "第二问".as_bytes()));
    r.answer("第二个回答");
    r.terminate();
    r.tick(10_000);
    let (_dir, conn) = r.conn();
    let rows = rows(&conn);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        (rows[0].3.as_deref(), rows[1].3.as_deref()),
        (Some("superseded"), Some("done"))
    );
}

/// noop 心跳不算活动：回答停了 8 秒即按 idle 结案。
#[test]
fn idle_after_answer_despite_heartbeat() {
    let mut r = rig();
    r.post(&msg(&[1, 8, 5, 1, 72, 1], SESSION.as_bytes()));
    r.post(&msg(&[2, 9, 1], "在不？".as_bytes()));
    r.answer("在的");
    for _ in 0..5 {
        r.tick(1_500);
        let ts = r.ts;
        r.d.dispatch(
            0,
            "G1",
            JsEvent::ResponseChunk {
                ts,
                flow: 7,
                chunk: "14\n[[1,[\"noop\"]]]".into(),
            },
        );
    }
    r.tick(10_000);
    let (_dir, conn) = r.conn();
    assert_eq!(rows(&conn)[0].3.as_deref(), Some("idle"));
}

/// 会话回收：问了没答的行如实标 interrupted，不留悬空的 Pending。
#[test]
fn expired_session_closes_dangling_turn() {
    let mut r = rig();
    r.post(&msg(&[1, 8, 5, 1, 72, 1], SESSION.as_bytes()));
    r.post(&msg(&[2, 9, 1], "问了没人答".as_bytes()));
    r.tick(IDLE);
    r.tick(2_000);
    let (_dir, conn) = r.conn();
    let rows = rows(&conn);
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].3.as_deref(), rows[0].4.as_str()),
        (Some("interrupted"), "Complete")
    );
}

/// 真实样本回放（开发机；没有样本则跳过）：按 gsessionid 分轮喂实录。
/// 既有提问包又有回答流的轮次，每轮恰好一行 Complete。
/// 调试构建下的 JS 解释器处理多 MB 回答流会超过单条命令 200ms 预算，所以只在 release 下跑：
/// `cargo test --release -p llm-inspector-transport --test v4_store_e2e -- --ignored`
#[test]
#[ignore = "读全部样本、跑多 MB 回答流；release 下跑"]
fn replay_recorded_samples() {
    let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join(".llm-inspector/samples");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    // gsessionid → [(ts, 0=请求 / 1=回答流, url, 正文)]
    let mut turns: std::collections::HashMap<String, Vec<(u64, u8, String, String)>> =
        Default::default();
    for e in entries.flatten() {
        let Ok(d) = serde_json::from_slice::<serde_json::Value>(
            &std::fs::read(e.path()).unwrap_or_default(),
        ) else {
            continue;
        };
        let url = d["request"]["url"].as_str().unwrap_or_default().to_string();
        let Some(gs) = url
            .split("gsessionid=")
            .nth(1)
            .map(|s| s.split('&').next().unwrap_or("").to_string())
        else {
            continue;
        };
        if !url.contains("geminiweb-pa.clients6.google.com") {
            continue;
        }
        let ts = d["ts_ms"].as_u64().unwrap_or(0);
        if d["request"]["method"] == "POST" {
            let raw = d["request"]["body_b64"]
                .as_str()
                .map(|b| {
                    base64::engine::general_purpose::STANDARD
                        .decode(b)
                        .unwrap_or_default()
                })
                .unwrap_or_default();
            turns.entry(gs).or_default().push((
                ts,
                0,
                url,
                String::from_utf8_lossy(&raw).into_owned(),
            ));
        } else if let Some(text) = d["response"]["body_text"].as_str() {
            turns
                .entry(gs)
                .or_default()
                .push((ts + 1, 1, url, text.to_string()));
        }
    }
    let mut r = rig();
    let mut expected = 0;
    for (gs, mut events) in turns {
        events.sort_by_key(|e| e.0);
        let is_terminate =
            |e: &(u64, u8, String, String)| e.1 == 0 && e.2.contains("TYPE=terminate");
        let has_prompt = events.iter().any(|e| {
            e.1 == 0 && !is_terminate(e) && e.3.len() > 100 && e.3.contains("req0___data__=")
        });
        let has_answer = events.iter().any(|e| e.1 == 1 && e.3.len() > 2000);
        if !(has_prompt && has_answer) {
            continue;
        }
        expected += 1;
        // 线上时序：提问包 → 回答流 → 收尾包。样本时间戳是"响应结束"的时刻，直接按它排
        // 会把回答流排到收尾之后，所以收尾包固定放在最后
        let mut terminates = Vec::new();
        for (ts, kind, url, body) in events {
            r.ts = 1_000 + ts % 100_000_000; // 保留轮内相对时序
            if kind == 0 {
                if url.contains("TYPE=terminate") {
                    terminates.push((url, body));
                    continue;
                }
                r.d.on_request(0, 7, &url, "POST", &body, r.ts);
            } else {
                let chars: Vec<char> = body.chars().collect();
                for chunk in chars.chunks(8192) {
                    r.ts += 20;
                    r.d.dispatch(
                        0,
                        &gs,
                        JsEvent::ResponseChunk {
                            ts: r.ts,
                            flow: 7,
                            chunk: chunk.iter().collect(),
                        },
                    );
                }
            }
        }
        for (url, body) in terminates {
            r.ts += 50;
            r.d.on_request(0, 7, &url, "POST", &body, r.ts);
        }
        for _ in 0..12 {
            r.tick(1_000)
        }
    }
    let (dir, conn) = r.conn();
    let rows = rows(&conn);
    assert!(expected > 0, "样本目录里应有带提问和回答的轮次");
    assert_eq!(rows.len(), expected, "每个带提问和回答的轮次恰好一行");
    for row in &rows {
        assert_eq!(row.4, "Complete");
        assert!(row.1.starts_with("ur_"), "提问应落成 ur_ 条目：{}", row.1);
        assert!(
            row.3.as_deref().is_some_and(|s| s != "interrupted"),
            "不应有中断：{:?}",
            row.3
        );
        let text = serde_json::from_str::<serde_json::Value>(&blob(&dir, row)).unwrap()["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!text.is_empty(), "回答正文不应为空");
    }
    // 108 号：19:27 那轮回答里附带的生成文件（实录里正文 267 字、文件 1801 字）
    let mut found = None;
    for row in &rows {
        let response: serde_json::Value = serde_json::from_str(&blob(&dir, row)).unwrap();
        for id in response["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
        {
            let gf: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(dir.path().join("blobs").join(id)).unwrap(),
            )
            .unwrap();
            found = Some((response["text"].as_str().unwrap().to_string(), gf));
        }
    }
    let (text, gf) = found.expect("实录里带生成文件的那轮应记下文件");
    assert_eq!(
        (gf["name"].as_str(), gf["type"].as_str()),
        (Some("agy_issue_submission.md"), Some("markdown"))
    );
    assert_eq!(text.chars().count(), 267);
    assert_eq!(gf["content"].as_str().unwrap().chars().count(), 1801);
}

#[test]
fn first_turn_backfills_session_ref_from_response_and_links_second_turn() {
    let mut r = rig();
    // 第 1 轮：新对话 POST 不带会话 id，服务端在 GET 回答流的 [2,7,1,4,4,2,1] 返回 c_...
    r.post(&msg(&[2, 9, 1], "第1轮".as_bytes()));
    let inner = [
        msg(&[2, 1], b"r_turn1"),
        msg(
            &[4, 4],
            &[
                msg(&[2, 1], SESSION.as_bytes()),
                msg(&[5, 2, 1], "答1".as_bytes()),
            ]
            .concat(),
        ),
    ]
    .concat();
    let payload = msg(&[2], &msg(&[7], &msg(&[1], &inner)));
    let b64 = base64::engine::general_purpose::STANDARD.encode(payload);
    let json = format!("[[4,[\"{b64}\"]]]");
    let stream = format!("{}\n{json}", json.len());
    r.ts += 100;
    r.d.dispatch(
        0,
        "G1",
        JsEvent::ResponseChunk {
            ts: r.ts,
            flow: 7,
            chunk: stream,
        },
    );
    r.terminate();
    r.tick(1_000);

    // 第 2 轮：换新 gsessionid，POST 携带第 1 轮服务端下发的会话 id
    let url2 = "https://geminiweb-pa.clients6.google.com/v1/processSession?VER=8&gsessionid=G2&SID=S2";
    r.ts += 100;
    r.d.on_request(
        0,
        8,
        url2,
        "POST",
        &form(&msg(&[1, 8, 5, 1, 72, 1], SESSION.as_bytes())),
        r.ts,
    );
    r.ts += 50;
    r.d.on_request(
        0,
        8,
        url2,
        "POST",
        &form(&msg(&[2, 9, 1], "第2轮".as_bytes())),
        r.ts,
    );
    let inner2 = [
        msg(&[2, 1], b"r_turn2"),
        msg(&[4, 4, 5, 2, 1], "答2".as_bytes()),
    ]
    .concat();
    let b64_2 = base64::engine::general_purpose::STANDARD.encode(msg(&[2], &msg(&[7], &msg(&[1], &inner2))));
    let json2 = format!("[[4,[\"{b64_2}\"]]]");
    r.ts += 100;
    r.d.dispatch(
        0,
        "G2",
        JsEvent::ResponseChunk {
            ts: r.ts,
            flow: 8,
            chunk: format!("{}\n{json2}", json2.len()),
        },
    );
    r.ts += 50;
    r.d.on_request(0, 8, &format!("{url2}&TYPE=terminate"), "POST", "", r.ts);
    r.tick(1_000);

    let (_dir, conn) = r.conn();
    let rows = rows(&conn);
    assert_eq!(rows.len(), 2, "两轮都应落库");
    assert_eq!(rows[0].6.as_deref(), Some(SESSION), "第 1 轮应从 GET 响应回填 session_ref");
    assert_eq!(rows[1].6.as_deref(), Some(SESSION));
    assert_eq!(rows[0].0, None, "第 1 轮是链首");
    assert_eq!(
        rows[1].0.as_deref(),
        Some(rows[0].2.as_str()),
        "第 2 轮应挂到第 1 轮上"
    );
}
