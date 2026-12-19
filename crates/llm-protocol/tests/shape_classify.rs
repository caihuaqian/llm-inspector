//! 69 号：形状淘汰赛 × 真实黄金夹具（从归档库提取的四家请求体）。
//! 夹具先行：判别必须对真实 wire 形状成立，不是对手编 JSON 成立。
//! 107 号起判别入口是仲裁器（不看 URL，只看请求体形状）。

use llm_inspector_llm_protocol::{Hints, Outcome, Provider, arbitrate_llm_provider};

fn fixture(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/tests/fixtures/{}.json",
        env!("CARGO_MANIFEST_DIR"),
        name
    );
    std::fs::read(p).unwrap()
}

#[test]
fn real_fixtures_classified() {
    let cases = [
        ("AnthropicMessages", Provider::AnthropicMessages),
        ("OpenAiResponses", Provider::OpenAiResponses),
        ("OpenAiChatCompletions", Provider::OpenAiChatCompletions),
        ("Gemini", Provider::Gemini),
    ];
    for (name, want) in cases {
        let body = fixture(name);
        // 不给任何 URL 线索：四家真实夹具都得靠请求体形状分中
        let got = arbitrate_llm_provider(&body, &Hints::default());
        assert_eq!(
            got,
            Outcome::Provider(want.clone()),
            "{name} 真实夹具应分中 {want:?}"
        );
    }
}

#[test]
fn gemini_envelope_fixture_classified() {
    // agy 信封：{"model":…,"request":{systemInstruction/contents}}
    let inner = r#"{"systemInstruction":{"parts":[{"text":"s"}]},"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#;
    let envelope = format!(r#"{{"model":"gemini-x","project":"p","request":{inner}}}"#);
    assert_eq!(
        arbitrate_llm_provider(envelope.as_bytes(), &Hints::default()),
        Outcome::Provider(Provider::Gemini),
        "信封拆包后按内层形状分中 Gemini"
    );
}

#[test]
fn unrecognized_llm_shape() {
    // 六键命中但形状贫血（千问网页版 /api/v2/chat 的现场类别）
    assert_eq!(
        arbitrate_llm_provider(
            br#"{"system":"only","metadata":{"x":1}}"#,
            &Hints::default()
        ),
        Outcome::Generic
    );
}

#[test]
fn chatgpt_web_private_messages_not_misclassified_as_openai_chat() {
    // ChatGPT 网页版 /backend-api/f/conversation：messages 元素用 author.role，无顶层 role；
    // 卸载 web-chatgpt 方言落到 auto 时应归 Generic，不能误判为 OpenAiChatCompletions 产生悬空 Pending 行。
    let body = br#"{
        "action": "next",
        "model": "gpt-6.3-astra-wm",
        "messages": [
            {
                "id": "m1",
                "author": { "role": "user" },
                "content": { "content_type": "text", "parts": ["hello"] }
            }
        ]
    }"#;
    assert_eq!(
        arbitrate_llm_provider(body, &Hints::default()),
        Outcome::Generic
    );
}
