//! 100 号 §3.2：请求映射的三项新增能力，用集成测试钉住。
//!
//! 1. `transport` 如实化（覆盖值 / 按 `stream` 推断 / 保持默认）
//! 2. 协议级引用随映射产出（`parent_response_ref` / `session_ref`）
//! 3. 方言统一响应格式 `lis-response/1` 的读侧映射
//! 4. **核心等式**：WS 增量轮（带 `previous_response_id`）从父轮链值续算出的
//!    `chain_id`，必须出现在之后"断线重连改发全量历史"那次请求的挂载候选里。

use llm_inspector_llm_protocol::canonical::{
    BlobsDir, MappedRequest, TYPE_FILE, make_content_id, map_request, map_request_with_transport,
    map_response, map_response_in,
};
use llm_inspector_llm_protocol::{
    chain_values_with_seed, decode_chain_digest, map_responses_output_ids,
};
use serde_json::json;

const NONE: BlobsDir = BlobsDir(None);

fn responses(body: serde_json::Value) -> MappedRequest {
    map_request("OpenAiResponses", &body.to_string(), &NONE).expect("Responses 请求应可映射")
}

#[test]
fn transport_override_and_inference() {
    let body = json!({"model": "m", "stream": true, "input": "hi"});
    let m = map_request_with_transport("OpenAiResponses", &body.to_string(), Some("ws"), &NONE)
        .unwrap();
    assert_eq!(m.head.transport, "ws", "调用方给定的传输形态优先");

    let m = map_request("OpenAiResponses", &body.to_string(), &NONE).unwrap();
    assert_eq!(m.head.transport, "sse", "stream:true → sse");

    let body = json!({"model": "m", "stream": false, "input": "hi"});
    let m = map_request("OpenAiResponses", &body.to_string(), &NONE).unwrap();
    assert_eq!(m.head.transport, "http", "stream:false → http");

    // 没写 stream：保持各协议原默认值（Responses 默认 sse、Gemini 默认 http）
    let m = responses(json!({"model": "m", "input": "hi"}));
    assert_eq!(m.head.transport, "sse");
    let g = map_request(
        "Gemini",
        r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
        &NONE,
    )
    .unwrap();
    assert_eq!(g.head.transport, "http");
}

#[test]
fn refs_ride_along_with_mapping() {
    let m = responses(json!({
        "model": "m", "previous_response_id": "resp_1", "prompt_cache_key": "pc_1", "input": "hi"
    }));
    assert_eq!(m.parent_response_ref.as_deref(), Some("resp_1"));
    assert_eq!(m.session_ref.as_deref(), Some("pc_1"));

    // 引用字段不进 contents（留在 head.extra，request_head_json 可见）
    assert_eq!(m.content_ids.len(), 1);
    assert!(m.head.extra.get("previous_response_id").is_some());

    let plain = responses(json!({"model": "m", "input": "hi"}));
    assert_eq!(plain.parent_response_ref, None);
    assert_eq!(plain.session_ref, None);
}

#[test]
fn lis_response_format_maps_for_any_provider() {
    let blob = json!({
        "format": "lis-response/1", "response_ref": "r_313a5a30f3663a4e",
        "thinking": "先想一下", "text": "这是回答"
    })
    .to_string();
    let items = map_response("WebGemini", &blob);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].type_prefix, "th_");
    // content 是 canonical JSON 文本（字符串带引号）
    assert_eq!(
        items[0].content,
        serde_json::to_string(&json!("先想一下")).unwrap()
    );
    assert_eq!(items[1].type_prefix, "rs_");
    assert_eq!(
        items[1].content,
        serde_json::to_string(&json!("这是回答")).unwrap()
    );

    // 没有思维链就只有正文；两个字段都空则不产出条目
    let only_text = json!({"format": "lis-response/1", "text": "x"}).to_string();
    assert_eq!(map_response("whatever", &only_text).len(), 1);
    let empty = json!({"format": "lis-response/1", "thinking": "", "text": ""}).to_string();
    assert!(map_response("whatever", &empty).is_empty());
}

/// 108 号：响应 blob 里只记了 id 的生成文件，读侧按 id 取 blob 展开成 `gf_` 条目。
#[test]
fn generated_files_expand_from_blobs() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("blobs")).unwrap(); // blob 目录要先存在，写入才会落盘
    let blobs = BlobsDir(Some(dir.path().join("blobs")));
    let file = json!({"name": "notes.md", "type": "markdown", "content": "# 标题\n正文"});
    let id = make_content_id(TYPE_FILE, &file, &blobs);
    assert!(id.starts_with("gf_"));
    let body = json!({"format": "lis-response/1", "text": "见附件", "files": [id]}).to_string();

    let items = map_response_in("WebGemini", &body, &blobs);
    assert_eq!(
        items
            .iter()
            .map(|i| i.type_prefix.as_str())
            .collect::<Vec<_>>(),
        ["rs_", "gf_"]
    );
    // 条目 id 就是 blob 名；内容是 blob 原文（不重新包装）
    assert_eq!(items[1].id, id);
    assert_eq!(
        items[1].content,
        std::fs::read_to_string(dir.path().join("blobs").join(&id)).unwrap()
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&items[1].content).unwrap(),
        file
    );

    // 读不到 blob（没给目录）：条目还在，内容退化成提示
    let blind = map_response_in("WebGemini", &body, &NONE);
    assert_eq!((blind.len(), blind[1].type_prefix.as_str()), (2, "gf_"));
    assert!(
        blind[1].content.contains("读取失败"),
        "{}",
        blind[1].content
    );

    // 不像 gf_ 的 id 不去读盘
    let odd =
        json!({"format": "lis-response/1", "text": "x", "files": ["../../etc/passwd"]}).to_string();
    let items = map_response_in("WebGemini", &odd, &blobs);
    assert!(
        items[1].content.contains("读取失败"),
        "{}",
        items[1].content
    );
}

/// 预热与首轮：全量 [instructions, tools, ur_1]
fn full_request(input: serde_json::Value) -> serde_json::Value {
    json!({
        "model": "m", "instructions": "be terse", "stream": true,
        "tools": [{"type": "function", "name": "shell", "parameters": {"type": "object"}}],
        "input": input
    })
}

#[test]
fn incremental_chain_lands_in_full_history_prefix_candidates() {
    // ── 第 1 轮：全量 ──
    let t1 = responses(full_request(json!([{"type": "message", "role": "user",
                                             "content": [{"type": "input_text", "text": "查一下"}]}])));
    let c1 = t1.chain_id.clone();

    // ── 服务端第 1 轮响应：output[] 带瞬态字段 ──
    let resp1 = json!({
        "id": "resp_1", "output": [
            {"type": "reasoning", "id": "rs_1", "summary": []},
            {"type": "message", "id": "msg_1", "status": "completed", "role": "assistant",
             "content": [{"type": "output_text", "text": "好的", "annotations": []}]},
            {"type": "function_call", "id": "fc_1", "status": "completed", "call_id": "call_1",
             "name": "shell", "arguments": "{\"cmd\":\"ls\"}"}
        ]
    });
    let out1 = map_responses_output_ids(&resp1.to_string(), &NONE);

    // ── 第 2 轮：增量（只带 previous_response_id + 工具结果）──
    let t2 = responses(json!({
        "model": "m", "previous_response_id": "resp_1",
        "input": [{"type": "function_call_output", "call_id": "call_1", "output": "a.txt"}]
    }));
    assert_eq!(t2.parent_response_ref.as_deref(), Some("resp_1"));
    let seed = decode_chain_digest(&c1).unwrap();
    let all: Vec<String> = [out1, t2.content_ids.clone()].concat();
    let (c2, steps2) = chain_values_with_seed(Some(seed), &all);
    // th_ 跳过：rs、tc、tr 三步
    assert_eq!(steps2.len(), 3);
    assert_eq!(steps2.last().unwrap(), &c2);

    // ── 第 3 轮：断线重连，客户端改发全量历史（回显里**没有** id/status）──
    let t3 = responses(full_request(json!([
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "查一下"}]},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "好的"}]},
        {"type": "function_call", "call_id": "call_1", "name": "shell", "arguments": "{\"cmd\":\"ls\"}"},
        {"type": "function_call_output", "call_id": "call_1", "output": "a.txt"},
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "继续"}]}
    ])));
    assert!(
        t3.mount_candidates.contains(&c2),
        "全量历史的挂载候选里必须有增量轮的链值：\n  c2={c2}\n  candidates={:?}",
        t3.mount_candidates
    );
    // 全量序列自己的每一步，与增量续算的各步逐一相同：
    // [sy, tl, ur_1, rs, tc, tr, ur_3] 里第 3～5 步（rs/tc/tr）就是续算的三步
    let (_, full_steps) = llm_inspector_llm_protocol::chain_values(&t3.content_ids);
    assert_eq!(full_steps.len(), 7);
    assert_eq!(&full_steps[3..6], steps2.as_slice());
}
