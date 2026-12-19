//! 107 号：路由表（routes.json）的匹配语义、序列化契约、默认规则、校验、播种。
//!
//! 这些断言对照的是 107 号之前写死在 `llm-protocol/src/detect.rs` 里的那份端点清单：
//! 默认规则得把它全覆盖到，否则拔掉硬编码就是功能回退。

use llm_inspector_runtime_config::atomic_write;
use llm_inspector_runtime_config::routes::*;

fn rule(id: &str, target: RouteTarget) -> RouteRule {
    RouteRule {
        id: id.into(),
        enabled: true,
        note: None,
        r#match: RouteMatch::default(),
        target,
        conversation_key: None,
        source: None,
        provider: None,
    }
}

/// 落盘形态契约：字符串五种写法 + 协议数组；往返一致
#[test]
fn target_serialization_contract() {
    for (json, want) in [
        (r#""ignore""#, RouteTarget::Ignore),
        (r#""auto""#, RouteTarget::Auto),
        (
            r#""dialect:web-gemini""#,
            RouteTarget::Dialect("web-gemini".into()),
        ),
        (
            r#""anthropic-messages""#,
            RouteTarget::Single(StandardProtocol::AnthropicMessages),
        ),
        (
            r#""openai-responses""#,
            RouteTarget::Single(StandardProtocol::OpenAiResponses),
        ),
        (
            r#""openai-chat""#,
            RouteTarget::Single(StandardProtocol::OpenAiChat),
        ),
        (r#""gemini""#, RouteTarget::Single(StandardProtocol::Gemini)),
        (
            r#"["anthropic-messages","openai-chat"]"#,
            RouteTarget::Candidates(vec![
                StandardProtocol::AnthropicMessages,
                StandardProtocol::OpenAiChat,
            ]),
        ),
    ] {
        let got: RouteTarget = serde_json::from_str(json).unwrap();
        assert_eq!(got, want, "{json}");
        assert_eq!(serde_json::to_string(&got).unwrap(), json, "往返一致");
    }
    for bad in [
        r#""dialect:""#,
        r#""gpt4all""#,
        r#"[]"#,
        r#"["auto"]"#,
        r#"42"#,
        r#"{"a":1}"#,
    ] {
        assert!(
            serde_json::from_str::<RouteTarget>(bad).is_err(),
            "{bad} 应被拒绝"
        );
    }
}

/// 默认规则自检、可序列化，且覆盖原来写死在代码里的官方端点
#[test]
fn builtin_defaults_cover_the_old_hardcoded_endpoints() {
    let cfg = RoutesConfig::builtin_default();
    cfg.validate().unwrap();
    let text = serde_json::to_string_pretty(&cfg).unwrap();
    let back: RoutesConfig = serde_json::from_str(&text).unwrap();
    assert_eq!(back, cfg, "落盘后原样读回");
    assert_eq!(cfg.routes.len(), 9);

    let target = |m: &str, h: &str, p: &str| cfg.resolve(m, h, p).map(|(_, r)| r.target.clone());
    let single = |p: StandardProtocol| Some(RouteTarget::Single(p));
    assert_eq!(
        target("POST", "api.anthropic.com", "/v1/messages"),
        single(StandardProtocol::AnthropicMessages)
    );
    assert_eq!(
        target("POST", "api.anthropic.com", "/v1/messages?beta=true"),
        single(StandardProtocol::AnthropicMessages)
    );
    assert_eq!(
        target("POST", "api.openai.com", "/v1/responses"),
        single(StandardProtocol::OpenAiResponses)
    );
    assert_eq!(
        target("GET", "api.openai.com", "/v1/responses"),
        single(StandardProtocol::OpenAiResponses),
        "同路径的 WS 升级"
    );
    assert_eq!(
        target("POST", "chatgpt.com", "/backend-api/codex/responses"),
        single(StandardProtocol::OpenAiResponses)
    );
    assert_eq!(
        target("POST", "api.openai.com", "/v1/chat/completions"),
        single(StandardProtocol::OpenAiChat)
    );
    assert_eq!(
        target(
            "POST",
            "daily-cloudcode-pa.googleapis.com",
            "/v1internal:generateContent"
        ),
        single(StandardProtocol::Gemini)
    );
    assert_eq!(
        target("POST", "gateway.mycompany.com", "/v1/chat/completions"),
        Some(RouteTarget::Auto),
        "兼容网关走 auto，按请求体定"
    );
    assert_eq!(
        target("GET", "chatgpt.com", "/backend-api/codex/responses"),
        single(StandardProtocol::OpenAiResponses),
        "codex 的 WS 升级"
    );
    assert_eq!(
        target("GET", "localhost", "/v1/responses"),
        single(StandardProtocol::OpenAiResponses),
        "自建网关上的 Responses WS"
    );

    // 辅助接口不记
    for (m, h, p) in [
        ("POST", "api.anthropic.com", "/v1/messages/count_tokens"),
        ("POST", "api.openai.com", "/v1/responses/resp_1/cancel"),
        (
            "POST",
            "generativelanguage.googleapis.com",
            "/v1beta/models/gemini:countTokens",
        ),
    ] {
        assert_eq!(target(m, h, p), Some(RouteTarget::Ignore), "{m} {h}{p}");
    }
    assert_eq!(
        target("GET", "aicode.googleapis.com", "/v1alpha:fetchConfig"),
        Some(RouteTarget::Ignore),
        "fetchConfig 是 GET"
    );
    // 读取单个响应不是调用
    assert_eq!(
        target("GET", "api.openai.com", "/v1/responses/resp_1"),
        None
    );
    assert_eq!(
        target("GET", "example.com", "/"),
        None,
        "普通 GET 不命中任何规则"
    );

    let dialects = cfg.dialect_routes();
    assert_eq!(dialects.len(), 1);
    assert_eq!(
        (dialects[0].0.as_str(), dialects[0].1.len()),
        ("web-gemini", 1)
    );
    let r = dialects[0].1[0].1;
    assert_eq!(r.conversation_key.as_deref(), Some("query:gsessionid"));
    assert_eq!(
        r.provider.as_deref(),
        Some("google"),
        "落库的提供方名与改名前一致"
    );
    assert!(!r.r#match.matches(
        "gemini.google.com",
        "POST",
        "/_/BardChatUi/data/batchexecute"
    ));
}

/// 匹配语义：大小写、默认端口、查询串、末尾斜杠、首条优先、停用
#[test]
fn match_semantics_and_first_wins() {
    let mut cfg = RoutesConfig {
        version: 1,
        seeded_dialects: vec![],
        routes: vec![
            rule("prefix", RouteTarget::Single(StandardProtocol::Gemini)),
            rule("exact", RouteTarget::Ignore),
            rule("suffix", RouteTarget::Auto),
            rule(
                "disabled",
                RouteTarget::Single(StandardProtocol::OpenAiChat),
            ),
        ],
    };
    cfg.routes[0].r#match = RouteMatch {
        hosts: vec!["API.Example.COM".into()],
        methods: vec!["post".into()],
        path_prefix: Some("/v1/models".into()),
        ..Default::default()
    };
    cfg.routes[1].r#match = RouteMatch {
        path: Some("/v1/messages".into()),
        ..Default::default()
    };
    cfg.routes[2].r#match = RouteMatch {
        path_suffix: vec!["/responses".into()],
        path_contains: vec!["codex".into()],
        ..Default::default()
    };
    cfg.routes[3].r#match = RouteMatch::default();
    cfg.routes[3].enabled = false;

    let id = |m: &str, h: &str, p: &str| cfg.resolve(m, h, p).map(|(_, r)| r.id.as_str());
    assert_eq!(
        id(
            "POST",
            "api.example.com:443",
            "/v1/models/g:generateContent?alt=sse"
        ),
        Some("prefix")
    );
    assert_eq!(
        id("get", "api.example.com", "/v1/models/x"),
        None,
        "方法不匹配"
    );
    assert_eq!(
        id("POST", "api.example.com", "/v1/messages"),
        Some("exact"),
        "路径等值（去末尾斜杠）"
    );
    assert_eq!(
        id("POST", "api.example.com", "/v1/messages/"),
        Some("exact")
    );
    assert_eq!(id("POST", "api.example.com", "/v1/messagesx"), None);
    assert_eq!(
        id("POST", "x.com", "/backend-api/codex/responses/"),
        Some("suffix"),
        "后缀与包含都要满足"
    );
    assert_eq!(id("POST", "x.com", "/codex/other"), None);
    assert_eq!(id("PUT", "x.com", "/anything"), None, "停用的规则不参与");
}

#[test]
fn validation_rejects_duplicates_and_misplaced_fields() {
    let mut cfg = RoutesConfig {
        version: 1,
        seeded_dialects: vec![],
        routes: vec![rule("a", RouteTarget::Auto)],
    };
    cfg.routes.push(rule("a", RouteTarget::Auto));
    assert!(cfg.validate().unwrap_err().contains("重复"));

    let cfg = RoutesConfig {
        version: 1,
        seeded_dialects: vec![],
        routes: vec![RouteRule {
            conversation_key: Some("flow".into()),
            ..rule("b", RouteTarget::Single(StandardProtocol::Gemini))
        }],
    };
    assert!(cfg.validate().unwrap_err().contains("只给方言路由用"));

    let mut cfg = RoutesConfig {
        version: 1,
        seeded_dialects: vec![],
        routes: vec![rule("", RouteTarget::Auto)],
    };
    assert!(cfg.validate().unwrap_err().contains("缺 id"));
    cfg.routes[0].id = "ok".into();
    cfg.validate().unwrap();
}

/// 文件不在就生成默认；在的话（哪怕被用户删过规则）原样读回
#[test]
fn ensure_creates_once_then_leaves_user_edits_alone() {
    let dir = tempfile::tempdir().unwrap();
    let first = ensure_routes(dir.path()).unwrap();
    assert_eq!(first, RoutesConfig::builtin_default());
    let text = std::fs::read_to_string(routes_path(dir.path())).unwrap();
    assert!(
        text.contains("\"match\"") && !text.contains("r#match"),
        "字段名落盘是 match：{text}"
    );

    let mut edited = first.clone();
    edited.routes.remove(0);
    edited.version = 5;
    atomic_write(
        &routes_path(dir.path()),
        &serde_json::to_string(&edited).unwrap(),
    )
    .unwrap();
    assert_eq!(
        ensure_routes(dir.path()).unwrap(),
        edited,
        "不把删掉的规则塞回去"
    );

    atomic_write(&routes_path(dir.path()), "{ broken").unwrap();
    let err = ensure_routes(dir.path()).unwrap_err().to_string();
    assert!(err.contains("routes.json"), "{err}");
}

/// 脚本头的 @default-route：只播种一次，插在 auto 之前；已有路由的不重复
#[test]
fn seeding_dialect_routes_once() {
    let mut cfg = RoutesConfig::builtin_default();
    let fragment =
        serde_json::json!({"match": {"hosts": ["chat.example.com"], "pathPrefix": "/api/chat"}});
    let sources = vec![
        ("my-chat".to_string(), Some(fragment.clone())),
        ("web-gemini".to_string(), Some(fragment.clone())),
        ("no-header".to_string(), None),
    ];
    assert!(seed_dialect_routes(&mut cfg, &sources));
    assert_eq!(cfg.seeded_dialects, ["my-chat"]);
    let at = cfg
        .routes
        .iter()
        .position(|r| r.id == "my-chat-default")
        .unwrap();
    assert_eq!(
        cfg.routes[at].target,
        RouteTarget::Dialect("my-chat".into())
    );
    assert_eq!(
        cfg.routes[at + 1].target,
        RouteTarget::Auto,
        "插在 auto 之前"
    );
    assert_eq!(
        cfg.resolve("POST", "chat.example.com", "/api/chat")
            .map(|(_, r)| r.id.as_str()),
        Some("my-chat-default")
    );
    cfg.validate().unwrap();
    // 再跑一次：不再加
    assert!(!seed_dialect_routes(&mut cfg, &sources));
    assert_eq!(cfg.routes.len(), 10);
}
