//! 观测侧的实体解码（112 号）：HTTP `Content-Encoding` 只在这里解。
//!
//! 转发面不碰压缩（原字节 1:1 透传）；上层——供应商识别、四族解析器、JS 方言——
//! 只看这里的输出。支持 gzip（含旧写法 x-gzip）、zstd、br、deflate。
//! WebSocket 的 permessage-deflate 也用这里的裸 deflate 解码器（109 号）。

use std::io::{Read as _, Write as _};

/// 解压后大小上限。超限停解并如实报错——防压缩炸弹撑爆内存，不是记录预算。
pub(crate) const DECODED_LIMIT: usize = 32 * 1024 * 1024;

#[derive(Debug, Default, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Encoding {
    #[default]
    Identity,
    Gzip,
    Zstd,
    Br,
    Deflate,
    /// 裸 deflate 流（没有 zlib 头）。不会出现在 `Content-Encoding` 里，
    /// 是 WebSocket 的 permessage-deflate（RFC 7692）在用
    RawDeflate,
    /// 头上有 `Content-Encoding` 但不认识（或叠了多层）：解不了，如实报错
    Other,
}

impl Encoding {
    /// 从请求头或响应头里取 `content-encoding`（大小写不敏感；没有 = 不压缩）
    pub(crate) fn from_headers(headers: &[(String, String)]) -> Self {
        let v = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-encoding"))
            .map(|(_, v)| v.trim().to_ascii_lowercase())
            .unwrap_or_default();
        match v.as_str() {
            "" | "identity" => Encoding::Identity,
            "gzip" | "x-gzip" => Encoding::Gzip,
            "zstd" => Encoding::Zstd,
            "br" => Encoding::Br,
            "deflate" => Encoding::Deflate,
            _ => Encoding::Other,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum DecodeError {
    TooLarge,
    Corrupt,
    Unsupported,
}

/// 解码结果：尽力解出的明文 + 是否完整（`None` = 完整）。
///
/// 出错时给出已解出的部分并如实报错，要不要用半截内容由调用方决定：
/// 进行中的流的快照用它，结案的路径把它记成解析错误。
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Decoded {
    pub plain: Vec<u8>,
    pub error: Option<DecodeError>,
}

/// 整体解码。
pub(crate) fn decode(data: &[u8], enc: Encoding) -> Decoded {
    match enc {
        Encoding::Identity => Decoded {
            plain: data.to_vec(),
            error: None,
        },
        Encoding::Other => Decoded {
            plain: Vec::new(),
            error: Some(DecodeError::Unsupported),
        },
        _ if data.is_empty() => Decoded::default(),
        Encoding::Gzip => read_capped(flate2::read::MultiGzDecoder::new(data)),
        Encoding::Zstd => match zstd::stream::read::Decoder::new(data) {
            Ok(d) => read_capped(d),
            Err(_) => corrupt(),
        },
        Encoding::Br => read_capped(brotli::Decompressor::new(data, 4096)),
        Encoding::Deflate if is_zlib(data) => read_capped(flate2::read::ZlibDecoder::new(data)),
        Encoding::Deflate | Encoding::RawDeflate => {
            read_capped(flate2::read::DeflateDecoder::new(data))
        }
    }
}

/// RFC 9110 的 deflate 是 zlib 包装，个别服务器发的是裸流：按头两字节分辨
fn is_zlib(data: &[u8]) -> bool {
    match data {
        [cmf, flg, ..] => cmf & 0x0f == 8 && (u16::from(*cmf) << 8 | u16::from(*flg)) % 31 == 0,
        _ => false,
    }
}

fn corrupt() -> Decoded {
    Decoded {
        plain: Vec::new(),
        error: Some(DecodeError::Corrupt),
    }
}

/// 读到流结束或到上限为止：先看上限，再看中途有没有报错
fn read_capped(reader: impl std::io::Read) -> Decoded {
    let mut out = Vec::new();
    let result = reader.take(DECODED_LIMIT as u64 + 1).read_to_end(&mut out);
    let error = if out.len() > DECODED_LIMIT {
        out.truncate(DECODED_LIMIT);
        Some(DecodeError::TooLarge)
    } else if result.is_err() {
        Some(DecodeError::Corrupt)
    } else {
        None
    };
    Decoded { plain: out, error }
}

/// 采样和薄行用的明文副本：只有真的解出了内容才给。
/// 不压缩时就是原文本身，不给（避免双存）；解不了时也不给，原文照留。
pub(crate) fn decoded_copy(data: &[u8], enc: Encoding) -> Option<Vec<u8>> {
    match enc {
        Encoding::Identity | Encoding::Other => None,
        _ => {
            let plain = decode(data, enc).plain;
            (plain != data).then_some(plain)
        }
    }
}

/// 增量解码器：喂压缩字节，吐出新增的明文。给 JS 方言的请求/响应流用
/// （137 号起请求方向也走这里——Connect 双向流响应开始后的上行帧）。
pub(crate) struct StreamDecoder {
    kind: StreamKind,
    /// 已经交给上层的明文字节数
    sent: usize,
    /// 收到的压缩字节数（一个字节都没收到 = 空流，不算错）
    fed: usize,
    error: Option<DecodeError>,
}

#[allow(clippy::large_enum_variant)] // 每个方言流一个实例，几个解码器大小悬殊不值得装箱
enum StreamKind {
    Gzip(flate2::write::MultiGzDecoder<Vec<u8>>),
    Zstd(zstd::stream::write::Decoder<'static, Vec<u8>>),
    Br(brotli::DecompressorWriter<Vec<u8>>),
    /// deflate 的包装方式要看头两字节，凑够之前先攒着
    Deflate(Vec<u8>),
    DeflateZlib(flate2::write::ZlibDecoder<Vec<u8>>),
    DeflateRaw(flate2::write::DeflateDecoder<Vec<u8>>),
    /// 已经收尾（`finish` 之后）
    Done,
}

impl StreamDecoder {
    /// 不需要解码（不压缩、或不认识的编码）时返回 `None`
    pub(crate) fn new(enc: Encoding) -> Option<Self> {
        let kind = match enc {
            Encoding::Gzip => StreamKind::Gzip(flate2::write::MultiGzDecoder::new(Vec::new())),
            Encoding::Zstd => StreamKind::Zstd(zstd::stream::write::Decoder::new(Vec::new()).ok()?),
            Encoding::Br => StreamKind::Br(brotli::DecompressorWriter::new(Vec::new(), 4096)),
            Encoding::Deflate => StreamKind::Deflate(Vec::new()),
            Encoding::RawDeflate => {
                StreamKind::DeflateRaw(flate2::write::DeflateDecoder::new(Vec::new()))
            }
            Encoding::Identity | Encoding::Other => return None,
        };
        Some(StreamDecoder {
            kind,
            sent: 0,
            fed: 0,
            error: None,
        })
    }

    /// 喂一块压缩字节，返回新增的明文。出错后不再接受输入。
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<u8>, DecodeError> {
        if let Some(e) = self.error {
            return Err(e);
        }
        self.fed += bytes.len();
        if let Err(e) = self.feed(bytes) {
            return self.fail(e);
        }
        self.take_new()
    }

    /// 流结束：交出还留在解码器里的明文，并确认压缩流是完整的。
    /// 截断的流多半到这里才暴露——解码器在半路遇上垃圾不一定报错。
    pub(crate) fn finish(&mut self) -> Result<Vec<u8>, DecodeError> {
        let mut rest = self.push(&[])?;
        if self.fed == 0 {
            return Ok(rest);
        }
        // br 的收尾接口会消耗解码器，单独处理；它交回的缓冲里可能还有没收走的明文
        if matches!(self.kind, StreamKind::Br(_)) {
            let StreamKind::Br(d) = std::mem::replace(&mut self.kind, StreamKind::Done) else {
                unreachable!()
            };
            match d.into_inner() {
                Ok(out) => rest.extend_from_slice(&out[self.sent.min(out.len())..]),
                Err(_) => return self.fail(DecodeError::Corrupt),
            }
            return Ok(rest);
        }
        let result = match &mut self.kind {
            StreamKind::Gzip(d) => d.try_finish(),
            StreamKind::DeflateZlib(d) => d.try_finish(),
            StreamKind::DeflateRaw(d) => d.try_finish(),
            StreamKind::Zstd(d) => d.do_finish(),
            // 收过字节却不够定包装方式：流刚开头就断了
            StreamKind::Deflate(_) => Err(std::io::Error::other("deflate stream truncated")),
            StreamKind::Br(_) | StreamKind::Done => Ok(()),
        };
        if result.is_err() {
            return self.fail(DecodeError::Corrupt);
        }
        rest.extend_from_slice(&self.take_new()?);
        Ok(rest)
    }

    fn fail(&mut self, e: DecodeError) -> Result<Vec<u8>, DecodeError> {
        self.error = Some(e);
        Err(e)
    }

    fn feed(&mut self, bytes: &[u8]) -> Result<(), DecodeError> {
        // deflate：攒够两个字节再决定包装方式
        if let StreamKind::Deflate(buf) = &mut self.kind {
            buf.extend_from_slice(bytes);
            if buf.len() < 2 {
                return Ok(());
            }
            let packed = std::mem::take(buf);
            self.kind = if is_zlib(&packed) {
                StreamKind::DeflateZlib(flate2::write::ZlibDecoder::new(Vec::new()))
            } else {
                StreamKind::DeflateRaw(flate2::write::DeflateDecoder::new(Vec::new()))
            };
            return self.feed(&packed);
        }
        // 写入压缩字节，再把手头已解出的明文推到输出缓冲，随取随有
        let written = match &mut self.kind {
            StreamKind::Gzip(d) => d.write_all(bytes).and_then(|_| d.flush()),
            StreamKind::Zstd(d) => d.write_all(bytes).and_then(|_| d.flush()),
            StreamKind::Br(d) => d.write_all(bytes).and_then(|_| d.flush()),
            StreamKind::DeflateZlib(d) => d.write_all(bytes).and_then(|_| d.flush()),
            StreamKind::DeflateRaw(d) => d.write_all(bytes).and_then(|_| d.flush()),
            StreamKind::Deflate(_) | StreamKind::Done => Ok(()),
        };
        written.map_err(|_| DecodeError::Corrupt)
    }

    /// 取走新增的明文；累计超过上限即停
    fn take_new(&mut self) -> Result<Vec<u8>, DecodeError> {
        let produced = match &self.kind {
            StreamKind::Gzip(d) => d.get_ref().as_slice(),
            StreamKind::Zstd(d) => d.get_ref().as_slice(),
            StreamKind::Br(d) => d.get_ref().as_slice(),
            StreamKind::DeflateZlib(d) => d.get_ref().as_slice(),
            StreamKind::DeflateRaw(d) => d.get_ref().as_slice(),
            StreamKind::Deflate(_) | StreamKind::Done => &[],
        };
        if produced.len() > DECODED_LIMIT {
            return self.fail(DecodeError::TooLarge);
        }
        let fresh = produced[self.sent..].to_vec();
        self.sent = produced.len();
        Ok(fresh)
    }
}

/// 第一个非空白字节是不是 `{`（能按形状识别的请求体都是 JSON 对象）。
/// 不压缩的请求体先看这一眼：不是 JSON 对象（网页、图片、文件上传）就不必把大请求体
/// 整个读回来解压解析——112 号的做法，107 号沿用。
pub(crate) fn starts_json_object(head: &[u8]) -> bool {
    head.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{')
}

/// 137 号 H1：二进制类 content-type——交给 JS 方言的字符串必须 Latin-1 保真
/// （每字节一字符），有损 UTF-8 会把 protobuf/Connect 帧改成不可逆的替换符。
/// 文本类（json / text/* / SSE / 表单…）维持 UTF-8 现状，三个文本方言行为不变。
pub(crate) fn is_binary_content_type(ct: &str) -> bool {
    let ct = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    ct == "application/connect+proto"
        || ct == "application/connect+json" // Connect 帧同样是二进制封帧
        || ct == "application/proto"
        || ct == "application/protobuf"
        || ct == "application/x-protobuf"
        || ct.starts_with("application/grpc")
        || ct == "application/octet-stream"
}

/// 137 号 H1：字节 → JS 字符串。二进制类走 Latin-1（charCode 0-255，与
/// `Lis.b64decode/gunzip/utf8encode` 的二进制字符串契约一致）；文本类有损 UTF-8。
pub(crate) fn bytes_to_js_string(bytes: &[u8], binary: bool) -> String {
    if binary {
        bytes
            .iter()
            .map(|&b| char::from_u32(b as u32).unwrap())
            .collect()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tracker::{Finished, FlowTracker};
    use super::*;
    use llm_inspector_runtime_config::{RouteTarget, StandardProtocol};

    /// 识别不看 Content-Type（curl -d 发 JSON 时标的是表单），只看请求体本身：
    /// 不是 JSON 对象的不读回来、不识别；是 JSON 对象的即便类型标错也认。
    #[test]
    fn zstd_request_model_extracted() {
        let plain = br#"{"model":"gpt-6.1-sol","stream":true,"input":[{"type":"message","role":"user","content":[{"input_text":"hi"}]}]}"#;
        let mut enc = zstd::Encoder::new(Vec::new(), 3).unwrap();
        enc.write_all(plain).unwrap();
        let compressed = enc.finish().unwrap();
        assert_ne!(&compressed[..8], &plain[..8], "夹具自检:确为压缩字节");

        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("content-encoding".to_string(), "zstd".to_string()),
        ];
        let mut t = FlowTracker::new(
            "chatgpt.com",
            "https",
            "/backend-api/codex/responses",
            "POST",
            &headers,
            1000,
        );
        t.request_body.extend_from_slice(&compressed);
        // routes.json 里 codex 那条路由；协议在响应开始时按解压后的请求体定
        t.route = Some(RouteTarget::Single(StandardProtocol::OpenAiResponses));
        let first = t
            .arbitrate_and_start(7, 1)
            .expect("压缩的请求体解码后认得出、写得了第一段");
        assert_eq!(
            first.model.as_deref(),
            Some("gpt-6.1-sol"),
            "模型名读的是解压后的体"
        );

        match t.finish_and_take(2000, 7) {
            Finished::Llm(boxed) => {
                let (rec, req_json, _) = *boxed;
                let crate::observe::events::JsonlEvent::LlmCall { model, .. } = &rec.ev else {
                    panic!("应为 LlmCall 事件");
                };
                assert_eq!(model, "gpt-6.1-sol");
                assert!(
                    req_json.is_none(),
                    "两段路径不再携带请求 JSON（第一段已把解压后的请求落成 blob）"
                );
            }
            other => panic!(
                "应为 LlmCall，得到 {:?} 变体",
                std::mem::discriminant(&other)
            ),
        }
    }

    /// 54 号两段写：ResponseStart 后 phase1 产出（model/键）；finish 复用缓存
    ///（model 不空、request_json None——请求 blob 已在第一段持久）。
    #[test]
    fn phase1_then_finish_reuses_cache() {
        let plain = br#"{"model":"GLM-5.3","input":[{"type":"message","role":"user","content":[{"input_text":"hi"}]}]}"#;
        let mut enc = zstd::Encoder::new(Vec::new(), 3).unwrap();
        use std::io::Write as _;
        enc.write_all(plain).unwrap();
        let compressed = enc.finish().unwrap();
        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("content-encoding".to_string(), "zstd".to_string()),
        ];
        let mut t = FlowTracker::new(
            "api.anthropic.com",
            "https",
            "/v1/messages",
            "POST",
            &headers,
            1000,
        );
        t.request_body.extend_from_slice(&compressed);
        t.route = Some(RouteTarget::Single(StandardProtocol::AnthropicMessages));

        // 第一段：ResponseStart 时刻
        let emit = t.arbitrate_and_start(7, 1).expect("应产出第一段");
        assert!(
            emit.call_id.starts_with("rt:") && emit.call_id.ends_with(":7:1"),
            "含 boot 分量: {}",
            emit.call_id
        );
        assert_eq!(emit.model.as_deref(), Some("GLM-5.3"));
        assert!(emit.request_json.is_some(), "请求 JSON 随第一段持久");
        assert!(!emit.session_key.is_empty());
        // 幂等：再次调用不再产出
        assert!(t.phase1_call_start(7, 1).is_none());

        // 第二段：finish 复用缓存（model 仍提取成功；request_json=None 不重写 blob）
        match t.finish_and_take(9000, 7) {
            Finished::Llm(boxed) => {
                let (rec, req_json, _) = *boxed;
                let crate::observe::events::JsonlEvent::LlmCall { model, call_id, .. } = &rec.ev
                else {
                    panic!("应为 LlmCall")
                };
                assert_eq!(model, "GLM-5.3", "finish 用第一段缓存的 model");
                assert!(
                    call_id.ends_with(":7:1"),
                    "两段配对（boot 分量一致）: {call_id}"
                );
                assert!(
                    req_json.is_none(),
                    "两段路径不再携带请求 JSON（blob 已持久）"
                );
            }
            _ => panic!("应为 LlmCall"),
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Kind {
        Gzip,
        Zstd,
        Br,
        Zlib,
        RawDeflate,
    }

    fn compress(kind: Kind, plain: &[u8]) -> Vec<u8> {
        match kind {
            Kind::Gzip => {
                let mut e = flate2::write::GzEncoder::new(Vec::new(), Default::default());
                e.write_all(plain).unwrap();
                e.finish().unwrap()
            }
            Kind::Zlib => {
                let mut e = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
                e.write_all(plain).unwrap();
                e.finish().unwrap()
            }
            Kind::RawDeflate => {
                let mut e = flate2::write::DeflateEncoder::new(Vec::new(), Default::default());
                e.write_all(plain).unwrap();
                e.finish().unwrap()
            }
            Kind::Zstd => {
                let mut e = zstd::Encoder::new(Vec::new(), 3).unwrap();
                e.write_all(plain).unwrap();
                e.finish().unwrap()
            }
            Kind::Br => {
                let mut r = brotli::CompressorReader::new(std::io::Cursor::new(plain), 4096, 5, 22);
                let mut out = Vec::new();
                r.read_to_end(&mut out).unwrap();
                out
            }
        }
    }

    /// 100KB 的伪随机十六进制（可以直接放进 JSON 字符串）：压缩后十几 KB，够切成很多块
    fn plain() -> Vec<u8> {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut s = String::new();
        while s.len() < 100_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            s.push_str(&format!("{x:016x}-"));
        }
        s.into_bytes()
    }

    #[test]
    fn headers_map_to_encodings() {
        let h = |v: &str| Encoding::from_headers(&[("Content-Encoding".into(), v.into())]);
        assert_eq!(Encoding::from_headers(&[]), Encoding::Identity);
        assert_eq!(h(""), Encoding::Identity);
        assert_eq!(h("identity"), Encoding::Identity);
        assert_eq!(h("gzip"), Encoding::Gzip);
        assert_eq!(h(" GZIP "), Encoding::Gzip);
        assert_eq!(h("x-gzip"), Encoding::Gzip, "旧写法等同 gzip");
        assert_eq!(h("zstd"), Encoding::Zstd);
        assert_eq!(h("br"), Encoding::Br);
        assert_eq!(h("deflate"), Encoding::Deflate);
        assert_eq!(h("compress"), Encoding::Other);
        assert_eq!(
            h("gzip, br"),
            Encoding::Other,
            "多层编码解不了，如实报不认识"
        );
    }

    #[test]
    fn whole_body_decodes_for_every_encoding() {
        let plain = plain();
        let cases = [
            (Kind::Gzip, Encoding::Gzip),
            (Kind::Zstd, Encoding::Zstd),
            (Kind::Br, Encoding::Br),
            (Kind::Zlib, Encoding::Deflate),
            (Kind::RawDeflate, Encoding::Deflate),
        ];
        for (kind, enc) in cases {
            let d = decode(&compress(kind, &plain), enc);
            assert_eq!((d.plain, d.error), (plain.clone(), None), "{kind:?}");
        }
        assert_eq!(decode(&plain, Encoding::Identity).plain, plain);
        let empty = decode(&[], Encoding::Gzip);
        assert_eq!((empty.plain, empty.error), (Vec::new(), None), "空体不算错");
    }

    #[test]
    fn truncated_and_unsupported_are_reported() {
        let plain = plain();
        for (kind, enc) in [
            (Kind::Gzip, Encoding::Gzip),
            (Kind::Zstd, Encoding::Zstd),
            (Kind::Br, Encoding::Br),
            (Kind::Zlib, Encoding::Deflate),
        ] {
            let packed = compress(kind, &plain);
            // 截一半：能解出多少算多少，但必须报错
            let d = decode(&packed[..packed.len() / 2], enc);
            assert_eq!(d.error, Some(DecodeError::Corrupt), "{kind:?}");
            assert!(d.plain.len() < plain.len(), "{kind:?}: 截断的流不该报完整");
            // 不认识的编码：明确报不支持，不冒充原文
            assert_eq!(
                decode(&packed, Encoding::Other),
                Decoded {
                    plain: Vec::new(),
                    error: Some(DecodeError::Unsupported)
                }
            );
        }
    }

    #[test]
    fn decoded_size_is_capped() {
        // 40MB 的零：压缩后只有几十 KB——压缩炸弹的形状
        let zeros = vec![0u8; 40 * 1024 * 1024];
        let packed = compress(Kind::Gzip, &zeros);
        assert!(packed.len() < 100_000);
        let d = decode(&packed, Encoding::Gzip);
        assert_eq!(d.error, Some(DecodeError::TooLarge));
        assert_eq!(d.plain.len(), DECODED_LIMIT, "到上限为止，不多解");
    }

    #[test]
    fn stream_decoder_matches_whole_decode_at_any_chunking() {
        let plain = plain();
        let cases = [
            (Kind::Gzip, Encoding::Gzip),
            (Kind::Zstd, Encoding::Zstd),
            (Kind::Br, Encoding::Br),
            (Kind::Zlib, Encoding::Deflate),
            (Kind::RawDeflate, Encoding::Deflate),
        ];
        for (kind, enc) in cases {
            let packed = compress(kind, &plain);
            for size in [1usize, 7, 1000, packed.len()] {
                let mut d = StreamDecoder::new(enc).unwrap();
                let mut got = Vec::new();
                for c in packed.chunks(size) {
                    got.extend_from_slice(&d.push(c).unwrap());
                }
                assert_eq!(got, plain, "{kind:?} 每块 {size} 字节");
            }
        }
        assert!(StreamDecoder::new(Encoding::Identity).is_none());
        assert!(StreamDecoder::new(Encoding::Other).is_none());
    }

    #[test]
    fn stream_decoder_finish_exposes_truncation() {
        let plain = plain();
        let cases = [
            (Kind::Gzip, Encoding::Gzip),
            (Kind::Zstd, Encoding::Zstd),
            (Kind::Br, Encoding::Br),
            (Kind::Zlib, Encoding::Deflate),
            (Kind::RawDeflate, Encoding::Deflate),
        ];
        for (kind, enc) in cases {
            let packed = compress(kind, &plain);
            let mut d = StreamDecoder::new(enc).unwrap();
            for c in packed.chunks(1000) {
                let _ = d.push(c);
            }
            assert_eq!(
                d.finish().unwrap(),
                Vec::<u8>::new(),
                "{kind:?}: 完整的流收尾不出错"
            );

            // 砍掉后半段：分块照收不报错，收尾时才报错；之后恒报同一个错
            let cut = &packed[..packed.len() / 2];
            let mut d = StreamDecoder::new(enc).unwrap();
            let mut got = Vec::new();
            for c in cut.chunks(1000) {
                got.extend_from_slice(&d.push(c).unwrap());
            }
            assert!(got.len() < plain.len(), "{kind:?}: 截断的流不该解出全文");
            assert_eq!(d.finish(), Err(DecodeError::Corrupt), "{kind:?}");
            assert_eq!(
                d.push(&packed),
                Err(DecodeError::Corrupt),
                "{kind:?}: 出错后不再接受输入"
            );
        }
        // 一个字节都没收到：空流，不算错
        let mut d = StreamDecoder::new(Encoding::Gzip).unwrap();
        assert_eq!(d.finish().unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn stream_decoder_caps_decoded_size() {
        let packed = compress(Kind::Gzip, &[0u8; 40 * 1024 * 1024]);
        let mut d = StreamDecoder::new(Encoding::Gzip).unwrap();
        let mut total = 0usize;
        let mut capped = false;
        for c in packed.chunks(1000) {
            match d.push(c) {
                Ok(p) => total += p.len(),
                Err(e) => {
                    assert_eq!(e, DecodeError::TooLarge);
                    capped = true;
                    break;
                }
            }
        }
        assert!(capped, "压缩炸弹必须被上限拦住");
        assert!(
            (DECODED_LIMIT - 2 * 1024 * 1024..=DECODED_LIMIT).contains(&total),
            "交出去的明文={total}"
        );
    }
}
