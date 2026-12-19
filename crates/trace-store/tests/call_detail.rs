//! 100 号 Step 4：调用详情带出协议级会话标识与响应标识。
//!
//! `CallDetail` 是 `/api/calls/<id>` 直接序列化的结构——字段名就是前端读的名字。
//! 这个用例原先写在 `store/query.rs` 里；那个文件早已超过行数红线，挪出来不再往里堆。

use llm_inspector_trace_store::{Query, Store, StoreConfig};

#[test]
fn call_detail_carries_session_and_response_refs() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("traces.sqlite");
    // 建库建表
    Store::open_with(dir.path(), StoreConfig::default()).unwrap();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "INSERT INTO calls (ts_ms, runtime_key, chain_id, provider, completeness, session_ref, response_ref)
             VALUES (1, 'rt:1', 'ar:1', 'test', 'Complete', 'c_abc', 'resp_1'),
                    (2, 'rt:2', 'ar:2', 'test', 'Complete', NULL, NULL)",
            [],
        )
        .unwrap();

    let q = Query::open(&db).unwrap();
    let d = q.get_call(1).unwrap().unwrap();
    assert_eq!(
        (d.session_ref.as_deref(), d.response_ref.as_deref()),
        (Some("c_abc"), Some("resp_1"))
    );
    // 接口直接序列化这个结构：字段名就是前端读的名字
    let json = serde_json::to_value(&d).unwrap();
    assert_eq!(
        (json["session_ref"].as_str(), json["response_ref"].as_str()),
        (Some("c_abc"), Some("resp_1"))
    );
    // 没有这两个标识的行是 None（序列化成 null），不是空串
    let d = q.get_call(2).unwrap().unwrap();
    let json = serde_json::to_value(&d).unwrap();
    assert_eq!((d.session_ref, d.response_ref), (None, None));
    assert!(json["session_ref"].is_null() && json["response_ref"].is_null());
}
