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
    let resp = v["response"]["body_text"].as_str().map(String::from).or_else(|| {
        use base64::Engine;
        v["response"]["body_b64"].as_str()
            .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    })?;
    Some((req["url"].as_str()?.to_string(), body, resp))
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
