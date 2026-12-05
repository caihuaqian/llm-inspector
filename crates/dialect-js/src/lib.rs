//! QuickJS 方言宿主（32 号 P2）：`dialects/*.js` 单文件插件的装载/匹配/沙箱执行。
//!
//! 架构契约（32 号 §二语义五条）：
//! - **meta 热路径留 Rust**：加载时读一次 `export const meta`，之后 hosts/pathPrefix
//!   匹配零 JS 调用；命中才 createSession
//! - **沙箱三件套**：不注册任何 io/net 模块（QuickJS 裸 runtime）；
//!   内存上限 32MB；单次 feed/finish 50ms 超时（interrupt handler）
//! - **错误隔离**：JS 异常 → Err 返回，调用方降级 raw blob，绝不 panic 跨 FFI
//! - **Session = 单次 HTTP 请求交换**；归约（delta→snapshot）在调用方

use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use rquickjs::{Context, Function, Module, Persistent, Runtime, Value};

const MEMORY_LIMIT: usize = 32 * 1024 * 1024;
const CALL_TIMEOUT_MS: i64 = 50;

/// 方言元数据（从 .js 的 `export const meta` 读入；热路径在 Rust 匹配）
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DialectMeta {
    pub api_version: u32,
    pub id: String,
    pub provider: String,
    #[serde(rename = "level")]
    pub _level: String, // L3（合规分级标记，宿主仅记录）
    #[serde(default)]
    pub framing: Framing,
    pub r#match: MatchSpec,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Framing {
    #[default]
    Sse,
    Line,
    Buffer,
    /// v3：chunk 到即喂（通道类协议：响应永不 EOF，JS 自管帧缓冲）
    Stream,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatchSpec {
    pub hosts: Vec<String>,
    pub path_prefix: String,
    /// 方法过滤（None = 任意方法——gemini 的回答流腿是 GET 长轮询）
    pub method: Option<String>,
    #[serde(default)]
    pub body_contains: Option<String>,
}

/// Rust 侧热路径匹配（零 JS 开销）
fn meta_matches(m: &DialectMeta, host: &str, path: &str, method: &str, body_head: &[u8]) -> bool {
    m.r#match.hosts.iter().any(|h| h == host)
        && path.starts_with(&m.r#match.path_prefix)
        && match m.r#match.method.as_deref() {
            Some(want) => want.eq_ignore_ascii_case(method),
            None => true,
        }
        && m.r#match
            .body_contains
            .as_ref().map(|x| x.as_str())
            .map(|needle| !body_head.is_empty() && body_head.windows(needle.len()).any(|w| w == needle.as_bytes()))
            .unwrap_or(true)
}

/// 一个已装载的方言文件（meta 已出 Rust；JS 端惰性建 session）
#[derive(Clone)]
pub struct DialectFile {
    pub meta: DialectMeta,
    source: String,
}

impl DialectFile {
    pub fn load(path: &Path) -> Result<Self> {
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("读方言文件 {}", path.display()))?;
        // 只为读 meta 建一次性 runtime（加载期；此后匹配不再碰 JS）
        let rt = Runtime::new()?;
        rt.set_memory_limit(MEMORY_LIMIT);
        let ctx = Context::full(&rt)?;
        ctx.with(|c| inject_lis(&c)).ok();
        let meta_json: String = ctx.with(|c| {
            let m = Module::declare(c.clone(), "dialect", source.as_bytes())?;
            // 0.15 API：declare → eval（求值）→ get；未求值直接 get 是未定义行为
            let (m, _p) = m.eval()?;
            let meta = m.get::<_, Value>("meta")?;
            let json_mod = c.globals().get::<_, rquickjs::Object>("JSON")?;
            let stringify: Function = json_mod.get("stringify")?;
            let s: String = stringify.call((meta,))?;
            Ok::<_, rquickjs::Error>(s)
        })?;
        let meta: DialectMeta =
            serde_json::from_str(&meta_json).context("方言 meta 反序列化失败")?;
        if meta.api_version != 1 && meta.api_version != 3 {
            anyhow::bail!(
                "方言 {} apiVersion={} 不受支持（宿主支持 1/3）",
                meta.id,
                meta.api_version
            );
        }
        Ok(DialectFile { meta, source })
    }
}

/// 方言注册表：目录装载 + 热路径匹配
pub struct Registry {
    files: Vec<DialectFile>,
}

impl Registry {
    /// 装载目录下全部 .js；单文件失败跳过并告警（不拖垮其他方言）
    pub fn load_dir(dir: &Path) -> Self {
        let mut files = Vec::new();
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("js") {
                    match DialectFile::load(&p) {
                        Ok(f) => {
                            tracing::info!(dialect = %f.meta.id, "方言已装载");
                            files.push(f);
                        }
                        Err(err) => {
                            tracing::warn!(path = %p.display(), %err, "方言装载失败（跳过）")
                        }
                    }
                }
            }
        }
        Registry { files }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// 热路径匹配（Rust；零 JS 调用）
    pub fn find(
        &self,
        host: &str,
        path: &str,
        method: &str,
        body_head: &[u8],
    ) -> Option<&DialectFile> {
        self.files
            .iter()
            .find(|f| meta_matches(&f.meta, host, path, method, body_head))
    }
}

/// 一次方言会话：JS 侧 createSession 返回对象的持有者（Persistent 跨 with 存活）。
/// feed/finish 返回 delta 的 JSON 字符串（归约在调用方）。
///
/// Send 声明：QuickJS runtime 要求单线程使用（无并发），不绑定线程身份——
/// 观察者循环是单 tokio 任务独占持有，跨 await 迁移工作线程无碍。
pub struct DialectSession {
    // 字段顺序 = drop 顺序：session 必须先于 ctx/_rt 释放
    //（rquickjs 警告：Persistent 活得比 Runtime 长 → FreeRuntime 断言崩溃）
    session: Persistent<Value<'static>>,
    deadline: Arc<AtomicI64>,
    ctx: Context,
    _rt: Runtime,
}

/// 请求上下文（32 号 v2 接口：不传 Cookie/Auth）
pub struct ReqCtx {
    pub url: String,
    pub method: String,
    pub body: String,
}

impl DialectFile {
    /// 建会话：createSession(req) 返回 null = 细筛不中（非 LLM 调用）
    pub fn create_session(&self, req: &ReqCtx) -> Result<Option<DialectSession>> {
        let rt = Runtime::new()?;
        rt.set_memory_limit(MEMORY_LIMIT);
        let deadline = Arc::new(AtomicI64::new(0));
        {
            let deadline = Arc::clone(&deadline);
            rt.set_interrupt_handler(Some(Box::new(move || {
                let dl = deadline.load(Ordering::Relaxed);
                dl != 0 && now_ms() > dl
            })));
        }
        let ctx = Context::full(&rt)?;
        ctx.with(|c| inject_lis(&c)).ok();
        let created = ctx.with(|c| -> Result<Option<Persistent<Value<'static>>>> {
            let m = Module::declare(c.clone(), "dialect", self.source.as_bytes())?;
            let (m, _p) = m.eval()?;
            let create: Function = m.get("createSession")?;
            let req_obj = rquickjs::Object::new(c.clone())?;
            req_obj.set("url", req.url.as_str())?;
            req_obj.set("method", req.method.as_str())?;
            req_obj.set("body", req.body.as_str())?;
            let session: Option<Value> = create.call((req_obj,))?;
            match session {
                None => Ok(None), // 细筛否决
                Some(v) if v.is_null() || v.is_undefined() => Ok(None),
                Some(v) => Ok(Some(Persistent::save(&c, v))),
            }
        })?;
        Ok(created.map(|session| DialectSession {
            session,
            deadline,
            ctx,
            _rt: rt,
        }))
    }
}

impl DialectSession {
    /// 喂一帧（宿主已按 meta.framing 切好）；返回 delta 或 None
    pub fn feed(&mut self, frame: &str) -> Result<Option<serde_json::Value>> {
        self.call_method("feed", (frame,))
    }

    /// 流结束 flush；无 finish 方法则 None
    pub fn finish(&mut self) -> Result<Option<serde_json::Value>> {
        self.call_method("finish", ())
    }

    fn call_method<A>(&mut self, name: &str, args: A) -> Result<Option<serde_json::Value>>
    where
        A: for<'js> rquickjs::function::IntoArgs<'js>,
    {
        self.deadline
            .store(now_ms() + CALL_TIMEOUT_MS, Ordering::Relaxed);
        let session = self.session.clone();
        let r = self.ctx.with(|c| -> Result<Option<String>> {
            let obj: rquickjs::Object = session.restore(&c)?.into_object().unwrap();
            let f: Function = obj
                .get(name)
                .with_context(|| format!("方言会话缺 {name} 方法"))?;
            let out: Option<Value> = f.call(args)?;
            match out {
                None => Ok(None),
                Some(v) if v.is_null() || v.is_undefined() => Ok(None),
                Some(v) => {
                    let json_mod = c.globals().get::<_, rquickjs::Object>("JSON")?;
                    let stringify: Function = json_mod.get("stringify")?;
                    let s: String = stringify.call((v,))?;
                    Ok(Some(s))
                }
            }
        });
        self.deadline.store(0, Ordering::Relaxed);
        match r {
            Err(e) => Err(e).with_context(|| "方言调用失败（超时/异常）"),
            Ok(None) => Ok(None),
            Ok(Some(s)) => serde_json::from_str(&s)
                .map(Some)
                .context("方言 delta JSON 解析失败"),
        }
    }
}

/// 宿主原生工具集（注入为全局 `Lis`）：QuickJS 无 Web API（atob/TextDecoder），
/// 这些是方言解析的刚需——由 Rust 提供，一次实现一次测试（字节精确、
/// 非法序列用替换符语义，杜绝手搓代理对类 bug）。纯函数、无 io，沙箱安全。
fn inject_lis<'js>(c: &rquickjs::Ctx<'js>) -> Result<()> {
    let lis = rquickjs::Object::new(c.clone())?;
    // base64 → 二进制字符串（每字符一字节，charCode 0-255）
    lis.set(
        "b64decode",
        Function::new(c.clone(), |s: String| -> String {
            use base64::Engine;
            match base64::engine::general_purpose::STANDARD.decode(s.trim()) {
                Ok(bytes) => bytes.iter().map(|&b| char::from_u32(b as u32).unwrap()).collect(),
                Err(_) => String::new(),
            }
        })?,
    )?;
    lis.set(
        "b64encode",
        Function::new(c.clone(), |s: String| -> String {
            use base64::Engine;
            let bytes: Vec<u8> = s.chars().map(|c| (c as u32) as u8).collect();
            base64::engine::general_purpose::STANDARD.encode(bytes)
        })?,
    )?;
    // 二进制字符串 → UTF-8 解码（非法序列替换符，不崩）
    lis.set(
        "utf8decode",
        Function::new(c.clone(), |s: String| -> String {
            let bytes: Vec<u8> = s.chars().map(|c| c as u32 as u8).collect();
            String::from_utf8_lossy(&bytes).into_owned()
        })?,
    )?;
    // UTF-8 编码 → 二进制字符串
    lis.set(
        "utf8encode",
        Function::new(c.clone(), |s: String| -> String {
            s.as_bytes().iter().map(|&b| char::from_u32(b as u32).unwrap()).collect()
        })?,
    )?;
    // 完整 gzip 缓冲一次性解压（载荷层：proto/SSE 字段内嵌的 gzip 块；
    // 传输层的流式 content-encoding 由宿主增量处理，JS 不可见）
    lis.set(
        "gunzip",
        Function::new(c.clone(), |s: String| -> String {
            use std::io::Read;
            let bytes: Vec<u8> = s.chars().map(|ch| ch as u32 as u8).collect();
            let mut d = flate2::read::MultiGzDecoder::new(&bytes[..]);
            let mut out = Vec::new();
            let _ = d.read_to_end(&mut out);
            out.iter().map(|&b| char::from_u32(b as u32).unwrap()).collect()
        })?,
    )?;
    // urlencoded 表单单字段提取（QuickJS 无 URLSearchParams；零 JS 对象构造，
    // 规避闭包返回值的生命周期绑定）
    lis.set(
        "formField",
        Function::new(c.clone(), |body: String, name: String| -> Option<String> {
            for kv in body.split('&') {
                let Some(eq) = kv.find('=') else { continue };
                if &kv[..eq] == name {
                    return Some(percent_decode(&kv[eq + 1..].replace('+', " ")));
                }
            }
            None
        })?,
    )?;
    c.globals().set("Lis", lis)?;
    Ok(())
}

/// 极简 percent-decode（%XX）
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() + 1 && i + 2 < bytes.len() + 1 {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if i + 2 < bytes.len() {
                if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push(h << 4 | l);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// safety：DialectSession 单任务独占（见结构体注释）——无并发访问，
// 仅允许任务迁移线程；QuickJS runtime 满足此约束。
unsafe impl Send for DialectSession {}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_DIALECT: &str = r#"
export const meta = {
  apiVersion: 1, id: "web-test", provider: "test", level: "L3",
  framing: "line",
  match: { hosts: ["api.test.com"], pathPrefix: "/chat", method: "POST",
           bodyContains: "f.req=" },
};
export function createSession(req) {
  if (!req.body.includes("CHAT")) return null;   // 细筛
  let n = 0;
  return {
    feed(chunk) { n += 1; return { deltaText: chunk, userPrompt: req.body }; },
    finish() { return { stopReason: "done", usage: { inputTokens: n } }; },
  };
}
"#;

    #[test]
    fn load_match_and_session_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("web-test.js"), TEST_DIALECT).unwrap();
        let reg = Registry::load_dir(dir.path());
        assert_eq!(reg.files.len(), 1);

        // 热路径匹配：host/path/method/body
        assert!(reg.find("api.test.com", "/chat/x", "POST", b"f.req=1").is_some());
        assert!(reg.find("api.test.com", "/chat", "GET", b"").is_none(), "方法不匹配");
        assert!(reg.find("other.com", "/chat", "POST", b"f.req=").is_none(), "host 不匹配");
        assert!(reg.find("api.test.com", "/chat", "POST", b"zzz").is_none(), "body 指纹不匹配");

        // 会话：细筛 + feed/finish
        let d = reg.find("api.test.com", "/chat", "POST", b"f.req=1").unwrap();
        let s = d
            .create_session(&ReqCtx {
                url: "https://api.test.com/chat".into(),
                method: "POST".into(),
                body: "f.req=CHAT".into(),
            })
            .unwrap()
            .expect("细筛应命中");
        let mut s = s;
        let d1 = s.feed("hello").unwrap().unwrap();
        assert_eq!(d1["deltaText"], "hello");
        assert_eq!(d1["userPrompt"], "f.req=CHAT");
        let fin = s.finish().unwrap().unwrap();
        assert_eq!(fin["stopReason"], "done");

        // 细筛否决
        let s2 = d
            .create_session(&ReqCtx {
                url: "https://api.test.com/chat".into(),
                method: "POST".into(),
                body: "f.req=NOPE".into(),
            })
            .unwrap();
        assert!(s2.is_none(), "细筛应否决");
    }

    #[test]
    fn bad_dialect_is_skipped_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bad.js"), "export const meta = { nonsense }").unwrap();
        std::fs::write(dir.path().join("good.js"), TEST_DIALECT).unwrap();
        let reg = Registry::load_dir(dir.path());
        assert_eq!(reg.files.len(), 1, "坏方言跳过，好方言存活");
    }

    #[test]
    fn infinite_loop_hits_timeout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("evil.js"),
            "export const meta = { apiVersion:1, id:'evil', provider:'x', level:'L3', match:{hosts:['a.com'],pathPrefix:'/'} };\n\
             export function createSession(){ return { feed(){ while(true){} } }; }"
        ).unwrap();
        let reg = Registry::load_dir(dir.path());
        let d = reg.find("a.com", "/", "POST", b"").unwrap();
        let mut s = d.create_session(&ReqCtx { url:"https://a.com/".into(), method:"POST".into(), body:"".into() }).unwrap().unwrap();
        let t0 = std::time::Instant::now();
        let r = s.feed("x");
        assert!(r.is_err(), "死循环必须被超时打断");
        assert!(t0.elapsed().as_millis() < 2000, "50ms 超时量级");
    }
}

#[cfg(test)]
mod web_gemini_e2e {
    fn merge_json(mut a: serde_json::Value, b: serde_json::Value) -> serde_json::Value {
        if let Some(obj) = b.as_object() {
            if a.is_null() {
                return b;
            }
            for (k, v) in obj {
                a.as_object_mut().unwrap().insert(k.clone(), v.clone());
            }
        }
        a
    }

    use super::*;

    /// 真·端到端：装载 ../dialects/web-gemini.js + 喂 ~/.llm-inspector/samples 实录。
    /// 任一文件缺失则跳过（开发机测试，非 CI 依赖）。
    #[test]
    fn real_sample_roundtrip() {
        let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../dialects/web-gemini.js");
        if !js.exists() {
            eprintln!("skip: {}", js.display());
            return;
        }
        let d = match DialectFile::load(&js) {
            Ok(d) => d,
            Err(e) => panic!("web-gemini.js 装载失败: {e:#}"),
        };
        assert_eq!(d.meta.id, "WebGemini");
        assert_eq!(d.meta.framing, Framing::Stream);

        // 热路径
        assert!(meta_matches(&d.meta, "geminiweb-pa.clients6.google.com", "/v1/processSession", "POST", b""));
        assert!(!meta_matches(&d.meta, "gemini.google.com", "/_/BardChatUi/x", "POST", b""));

        // 真样本目录里找提问腿 + 回答腿
        let sdir = std::path::PathBuf::from(
            std::env::var("HOME").unwrap_or_default(),
        )
        .join(".llm-inspector/samples");
        let files: Vec<_> = std::fs::read_dir(&sdir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.contains("geminiweb-pa"))
                    .unwrap_or(false)
            })
            .collect();
        if files.is_empty() {
            eprintln!("skip: 无 geminiweb-pa 样本");
            return;
        }
        let load = |p: &std::path::Path| -> Option<(String, String, String)> {
            let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()?;
            let req = &v["request"];
            let body = req["body_text"].as_str().map(String::from).or_else(|| {
                use base64::Engine;
                req["body_b64"]
                    .as_str()
                    .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
            })?;
            let resp = v["response"]["body_text"].as_str().map(String::from).or_else(|| {
                use base64::Engine;
                v["response"]["body_b64"]
                    .as_str()
                    .and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok())
                    .map(|b| String::from_utf8_lossy(&b).into_owned())
            })?;
            Some((req["url"].as_str()?.to_string(), body, resp))
        };
        let mut saw_prompt = false;
        let mut saw_text = false;
        for f in &files {
            let Some((url, body, resp)) = load(f) else { continue };
            let Some(mut sess) = d
                .create_session(&ReqCtx { url: url.clone(), method: "POST".into(), body })
                .expect("建会话失败")
            else { continue };
            let mut delta = sess.feed(&resp).expect("feed 失败").unwrap_or_default();
            if let Some(fin) = sess.finish().expect("finish 失败") {
                delta = merge_json(delta, fin);
            }
            if delta.get("userPrompt").and_then(|v| v.as_str()).map(|s| s.len()).unwrap_or(0) > 5 {
                saw_prompt = true;
                println!("userPrompt: {}", delta["userPrompt"].as_str().unwrap_or(""));
            }
            if delta.get("deltaText").and_then(|v| v.as_str()).map(|s| s.len()).unwrap_or(0) > 50 {
                saw_text = true;
                println!("deltaText 长度: {}", delta["deltaText"].as_str().unwrap_or("").len());
            }
        }
        assert!(saw_prompt, "至少一个样本应提取出 userPrompt");
        assert!(saw_text, "至少一个样本应提取出 deltaText");
    }
}
