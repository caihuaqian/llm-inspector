//! 107 号：响应开始处的一次性裁决。
//!
//! 这一刻请求体已经收齐。解压一次、解析一次，按"路由 × 请求体形状"定下协议；是四家
//! 之一就直接写第一段（Pending 行）。同一棵解析好的树接着交给映射，不再解析第二遍。
//!
//! 整段是同步 IO（读溢写盘的请求体、解压、解析、写 blob），所以整体放进阻塞线程，
//! 大包小包同一条路——多模态大图请求几 MB 的 Base64 不会卡住转发的网络线程。

use llm_inspector_llm_protocol::{Hints, Outcome, Provider, arbitrate_llm_value};
use llm_inspector_runtime_config::{RouteTarget, StandardProtocol};

use super::tracker::{CallStartEmit, FlowTracker, acc_for};

/// 路由里的标准协议名 → 协议
pub(crate) fn protocol(p: StandardProtocol) -> Provider {
    match p {
        StandardProtocol::AnthropicMessages => Provider::AnthropicMessages,
        StandardProtocol::OpenAiResponses => Provider::OpenAiResponses,
        StandardProtocol::OpenAiChat => Provider::OpenAiChatCompletions,
        StandardProtocol::Gemini => Provider::Gemini,
    }
}

impl FlowTracker {
    /// 定协议并写第一段。返回第一段数据；不是四家之一（未知流量 / 不认识的 LLM 请求）
    /// 时为 None，tracker 的 `provider` 如实留着。
    pub(crate) fn arbitrate_and_start(&mut self, flow: u64, req: u64) -> Option<CallStartEmit> {
        self.pending_body_check = false;
        let value = self.request_value();
        let (tendency, candidates): (Option<Provider>, Vec<Provider>) = match &self.route {
            Some(RouteTarget::Single(p)) => (Some(protocol(*p)), Vec::new()),
            Some(RouteTarget::Candidates(list)) => {
                (None, list.iter().map(|p| protocol(*p)).collect())
            }
            _ => (None, Vec::new()),
        };
        // URL 线索只看路径，不带查询串
        let path = self.path.split('?').next().unwrap_or("");
        let outcome = match &value {
            Some(v) => arbitrate_llm_value(
                v,
                &Hints {
                    tendency: tendency.as_ref(),
                    candidates: &candidates,
                    path,
                    anthropic_headers: self.anthropic_headers,
                },
            ),
            None => Outcome::NotLlm,
        };
        self.provider = match outcome {
            Outcome::NotLlm => Provider::Unknown,
            Outcome::Generic => Provider::LlmGeneric,
            Outcome::Provider(p) => p,
        };
        if matches!(self.provider, Provider::Unknown | Provider::LlmGeneric) {
            return None;
        }
        self.acc = acc_for(self.provider.clone());
        self.call_start_from(flow, req, value.as_ref())
    }
}

/// 把裁决挪到阻塞线程。调用期间观察者循环不处理别的事件（都在通道里排着），
/// 所以 tracker 取出来、放回去是安全的。
pub(crate) async fn arbitrate_offload(
    tracker: FlowTracker,
    flow: u64,
    req: u64,
) -> Option<(FlowTracker, Option<CallStartEmit>)> {
    tokio::task::spawn_blocking(move || {
        let mut tracker = tracker;
        let first = tracker.arbitrate_and_start(flow, req);
        (tracker, first)
    })
    .await
    .ok()
}

/// 路由目标允不允许按 OpenAI Responses 的 WebSocket 来处理升级请求。
/// 方言和 ignore 不算；auto 没有请求体可看，升级之后的帧自己说话。
pub(crate) fn allows_responses_ws(target: Option<&RouteTarget>) -> bool {
    target.is_some_and(|t| t.protocols().contains(&StandardProtocol::OpenAiResponses))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::Encoding;
    use llm_inspector_llm_protocol::Provider as P;

    fn tracker(path: &str, headers: &[(&str, &str)]) -> FlowTracker {
        let headers: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let mut t = FlowTracker::new("gw.test", "https", path, "POST", &headers, 1000);
        t.response_headers = vec![("content-type".to_string(), "text/event-stream".into())];
        t
    }

    /// 走一遍默认路由表：URL 查表
    fn route_for(method: &str, host: &str, path: &str) -> Option<RouteTarget> {
        llm_inspector_runtime_config::RoutesConfig::builtin_default()
            .resolve(method, host, path)
            .map(|(_, r)| r.target.clone())
    }

    #[test]
    fn protocol_names_match_between_route_and_provider() {
        assert_eq!(
            protocol(StandardProtocol::AnthropicMessages),
            P::AnthropicMessages
        );
        assert_eq!(
            protocol(StandardProtocol::OpenAiResponses),
            P::OpenAiResponses
        );
        assert_eq!(
            protocol(StandardProtocol::OpenAiChat),
            P::OpenAiChatCompletions
        );
        assert_eq!(protocol(StandardProtocol::Gemini), P::Gemini);
    }

    #[test]
    fn responses_ws_is_allowed_by_responses_routes() {
        let single = RouteTarget::Single(StandardProtocol::OpenAiResponses);
        assert!(allows_responses_ws(Some(&single)));
        assert!(
            allows_responses_ws(Some(&RouteTarget::Auto)),
            "没有请求体可看：升级之后的帧自己说话"
        );
        assert!(!allows_responses_ws(Some(&RouteTarget::Single(
            StandardProtocol::OpenAiChat
        ))));
        assert!(!allows_responses_ws(Some(&RouteTarget::Dialect(
            "d".into()
        ))));
        assert!(!allows_responses_ws(Some(&RouteTarget::Ignore)));
        assert!(!allows_responses_ws(None));
    }

    fn enc_name(enc: Encoding) -> &'static str {
        match enc {
            Encoding::Gzip => "gzip",
            Encoding::Zstd => "zstd",
            Encoding::Br => "br",
            _ => "",
        }
    }

    fn gzip(plain: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut e = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        e.write_all(plain).unwrap();
        e.finish().unwrap()
    }

    fn zstd_pack(plain: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut e = zstd::Encoder::new(Vec::new(), 3).unwrap();
        e.write_all(plain).unwrap();
        e.finish().unwrap()
    }

    fn brotli_pack(plain: &[u8]) -> Vec<u8> {
        use std::io::Read as _;
        let mut r = brotli::CompressorReader::new(std::io::Cursor::new(plain), 4096, 5, 22);
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        out
    }

    /// 非标准路径上的大请求体（压不压缩都一样）：走 auto 路由，解压后按形状认出来并写第一段。
    /// 112 号只对"路径没认出来"的请求做这一步；现在对所有非方言路由统一做。
    #[test]
    fn auto_route_detects_large_bodies_of_every_encoding() {
        let mut plain = br#"{"model":"m","messages":[{"role":"user","content":""#.to_vec();
        plain.extend(std::iter::repeat_n(b'x', 20_000));
        plain.extend_from_slice(br#""}],"stream":true}"#);
        let cases: [(Encoding, fn(&[u8]) -> Vec<u8>); 4] = [
            (Encoding::Gzip, gzip),
            (Encoding::Zstd, zstd_pack),
            (Encoding::Br, brotli_pack),
            (Encoding::Identity, |p| p.to_vec()),
        ];
        for (enc, pack) in cases {
            let mut t = tracker(
                "/v2/chat/completions",
                &[
                    ("content-type", "application/json"),
                    ("content-encoding", enc_name(enc)),
                ],
            );
            t.route = route_for("POST", "www.workbuddy.ai", "/v2/chat/completions");
            assert_eq!(
                t.route,
                Some(RouteTarget::Auto),
                "默认路由表：非标准路径的 POST 走 auto"
            );
            t.request_body.extend_from_slice(&pack(&plain));
            let first = t
                .arbitrate_and_start(9, 1)
                .unwrap_or_else(|| panic!("{enc:?} 应认出来"));
            assert_eq!(t.provider, P::OpenAiChatCompletions);
            assert_eq!(
                first.mapped.as_ref().map(|m| m.head.transport.as_str()),
                Some("sse"),
                "响应是事件流 → sse"
            );
            // 幂等：再来一次不重复写
            assert!(t.arbitrate_and_start(9, 1).is_none());
        }
    }

    /// 单协议路由配错了协议：以请求体的硬结构为准，input 整块不丢
    #[test]
    fn explicit_route_with_wrong_protocol_follows_the_body() {
        let mut t = tracker("/gateway/v1/chat", &[("content-type", "application/json")]);
        t.route = Some(RouteTarget::Single(StandardProtocol::OpenAiChat));
        t.request_body
            .extend_from_slice(br#"{"model":"o","input":[{"role":"user","content":[{"type":"input_text","text":"hi"}]}]}"#);
        let first = t.arbitrate_and_start(1, 1).expect("四家之一");
        assert_eq!(t.provider, P::OpenAiResponses);
        assert_eq!(
            first.mapped.as_ref().map(|m| m.content_ids.len()),
            Some(1),
            "input 的一条用户消息"
        );
    }

    /// 形状贫血的 messages：候选名单取第一个；anthropic-version 头优先于一切
    #[test]
    fn candidates_and_headers_break_ties() {
        const BODY: &[u8] = br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;
        let mut t = tracker("/gateway/anything", &[("content-type", "application/json")]);
        t.route = Some(RouteTarget::Candidates(vec![
            StandardProtocol::Gemini,
            StandardProtocol::OpenAiChat,
        ]));
        t.request_body.extend_from_slice(BODY);
        t.arbitrate_and_start(1, 1);
        assert_eq!(t.provider, P::Gemini, "线索全无：取候选名单第一个");

        let mut t = tracker(
            "/gateway/anything",
            &[
                ("content-type", "application/json"),
                ("anthropic-version", "2023-06-01"),
            ],
        );
        t.route = Some(RouteTarget::Auto);
        t.request_body.extend_from_slice(BODY);
        t.arbitrate_and_start(1, 1);
        assert_eq!(t.provider, P::AnthropicMessages);
    }

    #[test]
    fn non_llm_and_generic_stay_out_of_calls() {
        // 不像 LLM 请求：一票否决
        let mut t = tracker("/api/login", &[("content-type", "application/json")]);
        t.route = Some(RouteTarget::Auto);
        t.request_body
            .extend_from_slice(br#"{"username":"admin","password":"x"}"#);
        assert!(t.arbitrate_and_start(1, 1).is_none());
        assert_eq!(t.provider, P::Unknown);

        // 像是 LLM 请求但看不出是哪家：不写 calls（结案时写 generic_calls 薄行）
        let mut t = tracker("/api/v2/chat", &[("content-type", "application/json")]);
        t.route = Some(RouteTarget::Auto);
        t.request_body
            .extend_from_slice(br#"{"system":"only","metadata":{"x":1}}"#);
        assert!(t.arbitrate_and_start(1, 1).is_none());
        assert_eq!(t.provider, P::LlmGeneric);

        // 不压缩的非 JSON 大包（文件上传）：看一眼开头就不读回来
        let mut t = tracker("/upload", &[]);
        t.route = Some(RouteTarget::Auto);
        t.request_body.extend_from_slice(&vec![b'a'; 300_000]);
        t.arbitrate_and_start(1, 1);
        assert_eq!(t.provider, P::Unknown);
    }

    #[test]
    fn query_string_does_not_break_url_tendency() {
        let mut t = tracker(
            "/v1/messages?beta=true",
            &[("content-type", "application/json")],
        );
        t.route = route_for("POST", "api.anthropic.com", "/v1/messages?beta=true");
        t.request_body.extend_from_slice(
            br#"{"model":"m","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#,
        );
        t.arbitrate_and_start(1, 1);
        assert_eq!(
            t.route,
            Some(RouteTarget::Single(StandardProtocol::AnthropicMessages))
        );
        assert_eq!(t.provider, P::AnthropicMessages);
    }

    /// 响应自愈：路由把协议配错，响应头能认出来 → 换解析器，回答不被喂错
    #[test]
    fn finish_switches_accumulator_to_what_the_response_says() {
        use super::super::tracker::Finished;
        let mut t = tracker("/gateway/chat", &[("content-type", "application/json")]);
        // 形状贫血的 messages + 显式路由说是 chat（真实是 Anthropic 兼容网关）
        t.route = Some(RouteTarget::Single(StandardProtocol::OpenAiChat));
        t.request_body.extend_from_slice(
            br#"{"model":"m","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#,
        );
        t.arbitrate_and_start(1, 1);
        assert_eq!(t.provider, P::OpenAiChatCompletions);
        t.response_raw.extend_from_slice(
            b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":3,\"output_tokens\":1}}}\n\nevent: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi there\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        match t.finish_and_take(2000, 1) {
            Finished::Llm(boxed) => {
                let (rec, _, _) = *boxed;
                let super::super::events::JsonlEvent::LlmCall {
                    provider,
                    content_preview,
                    input_tokens,
                    ..
                } = rec.ev
                else {
                    panic!("应为 LlmCall");
                };
                assert_eq!(provider, "AnthropicMessages", "以响应为准");
                assert_eq!(content_preview.as_deref(), Some("hi there"));
                assert_eq!(input_tokens, 3);
            }
            other => panic!("应为 LlmCall，得到 {:?}", std::mem::discriminant(&other)),
        }
    }
}
