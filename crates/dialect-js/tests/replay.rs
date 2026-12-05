//! 方言离线回放夹具（32 号 P2 补课）：samples/*.json → 引擎 → 断言。
//! 运行前提：~/.llm-inspector/samples 有实录样本（开发机）。
use llm_inspector_dialect_js::{DialectFile, ReqCtx};

fn load_sample(path: &std::path::Path) -> Option<(String, String, String)> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let req = &v["request"];
    let body = req["body_text"].as_str().map(String::from).or_else(|| {
        use base64::Engine;
        req["body_b64"].as_str()
            .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    })?;
    // 响应：gzip 头存在 → 必走 body_b64 解压路径（body_text 是 lossy 乱码，不可信）；
    // 否则 body_text 优先、body_b64 兜底
    let is_gzip = v["response"]["headers"]
        .as_array()
        .map(|hs| {
            hs.iter().any(|h| {
                h[0].as_str().unwrap_or("").eq_ignore_ascii_case("content-encoding")
                    && h[1].as_str().unwrap_or("").contains("gzip")
            })
        })
        .unwrap_or(false);
    let resp = if is_gzip {
        use base64::Engine;
        v["response"]["body_b64"].as_str()
            .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
            .map(|bytes| gunzip_lossy(&bytes))?
    } else {
        v["response"]["body_text"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| {
                use base64::Engine;
                v["response"]["body_b64"].as_str()
                    .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
            })?
    };
    Some((req["url"].as_str()?.to_string(), body, resp))
}

/// gzip 部分流容错解压（流未闭合时解到断点为止——长轮询快照常态）。
fn gunzip_lossy(bytes: &[u8]) -> String {
    use std::io::Read;
    let mut d = flate2::read::MultiGzDecoder::new(bytes);
    let mut out = Vec::new();
    let _ = d.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn replay_all_gemini_samples() {
    let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../dialects/web-gemini.js");
    if !js.exists() {
        eprintln!("skip: 方言文件不存在");
        return;
    }
    let sdir = std::path::PathBuf::from(
        std::env::var("HOME").unwrap_or_default(),
    )
    .join(".llm-inspector/samples");
    let files: Vec<_> = match std::fs::read_dir(&sdir) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.contains("geminiweb"))
                    .unwrap_or(false)
            })
            .collect(),
        Err(_) => {
            eprintln!("skip: 无样本目录");
            return;
        }
    };
    if files.is_empty() {
        eprintln!("skip: 无样本");
        return;
    }
    let d = DialectFile::load(&js).expect("方言装载");
    let mut prompts = 0;
    let mut texts = 0;
    let mut total = 0;
    for f in &files {
        let Some((url, body, resp)) = load_sample(f) else { continue };
        total += 1;
        let Some(mut sess) = d
            .create_session(&ReqCtx { url, method: "GET".into(), body })
            .expect("建会话失败")
        else {
            continue;
        };
        let third = resp.len().max(1) / 3;
        let mut last = None;
        for i in 0..3 {
            let start = i * third;
            let end = ((i + 1) * third).min(resp.len());
            if start >= end {
                break;
            }
            if let Some(dl) = sess.feed(&resp[start..end]).expect("feed 失败") {
                last = Some(dl);
            }
        }
        if let Some(dl) = sess.finish().expect("finish 失败") {
            last = Some(dl);
        }
        if let Some(dl) = last {
            if dl.get("userPrompt").and_then(|v| v.as_str()).map(|s| s.len()).unwrap_or(0) > 5 {
                prompts += 1;
            }
            if dl.get("deltaText").and_then(|v| v.as_str()).map(|s| s.len()).unwrap_or(0) > 50 {
                texts += 1;
            }
        }
    }
    println!("回放 {total} 样本: prompts={prompts} texts={texts}");
    assert!(prompts >= 1, "至少一个提问腿提取出 userPrompt");
    assert!(texts >= 1, "至少一个通道腿提取出 deltaText");
}

/// 单样本调试：437KB GET 长轮询快照 → 逐段 feed → 打印每段 delta
#[test]
fn debug_get_stream_sample() {
    let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../dialects/web-gemini.js");
    let f = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join(".llm-inspector/samples/1796459997261-31-geminiweb-pa.clients6.google.com-96d46a68.json");
    if !f.exists() { eprintln!("skip"); return; }
    let Some((url, body, resp)) = load_sample(&f) else { eprintln!("load 失败"); return; };
    eprintln!("resp 长度 {} 头 80 字节: {:?}", resp.len(), &resp.as_bytes()[..80.min(resp.len())]);
    let d = DialectFile::load(&js).expect("方言装载");
    let Some(mut sess) = d.create_session(&ReqCtx { url, method: "GET".into(), body }).expect("建会话") else {
        eprintln!("细筛否决"); return; };
    let n = 8;
    let step = resp.len().max(1) / n;
    for i in 0..n {
        let s = i * step;
        let e = ((i + 1) * step).min(resp.len());
        let dl = sess.feed(&resp[s..e]).expect("feed");
        if let Some(dl) = dl {
            eprintln!("feed#{i} → deltaText 长度 {} stop={:?}", 
                dl.get("deltaText").and_then(|v| v.as_str()).map(|s| s.chars().count()).unwrap_or(0),
                dl.get("stopReason"));
        }
    }
    if let Some(dl) = sess.finish().expect("finish") {
        eprintln!("finish → deltaText {} 字符 stop={:?}", 
            dl.get("deltaText").and_then(|v| v.as_str()).map(|s| s.chars().count()).unwrap_or(0),
            dl.get("stopReason"));
    }
}
