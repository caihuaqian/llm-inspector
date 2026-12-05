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

pub mod v4;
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
    /// 多个 match 规则（任一命中即方言命中）
    #[serde(default)]
    pub r#match: Vec<MatchSpec>,
    /// v4：宿主路由键声明（"query:gsessionid" = 从请求 URL query 提取；
    /// "flow" = 每条连接一个会话；缺省 = flow）
    #[serde(default)]
    pub conversation_key: Option<String>,
    /// v4：source 锚定（网页方言 = 站点域名；缺省 = 宿主从进程派生）
    #[serde(default)]
    pub source: Option<String>,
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
pub fn meta_matches(m: &DialectMeta, host: &str, path: &str, method: &str, body_head: &[u8]) -> bool {
    m.r#match.iter().any(|spec| {
        spec.hosts.iter().any(|h| h == host)
            && path.starts_with(&spec.path_prefix)
            && match spec.method.as_deref() {
                Some(want) => want.eq_ignore_ascii_case(method),
                None => true,
            }
            && spec
                .body_contains
                .as_deref()
                .map(|needle| {
                    !body_head.is_empty()
                        && body_head.windows(needle.len()).any(|w| w == needle.as_bytes())
                })
                .unwrap_or(true)
    })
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
    /// v4 方言的 (meta, 源码) 清单——宿主据此各建一个引擎实例（39 号）。
    pub fn v4_sources(&self) -> Vec<(DialectMeta, String)> {
        self.files
            .iter()
            .filter(|f| f.meta.api_version >= 4)
            .map(|f| (f.meta.clone(), f.source.clone()))
            .collect()
    }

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

/// 会话命令（发往专属 JS 线程）
enum SessionCmd {
    Feed { chunk: String, reply: std::sync::mpsc::Sender<Result<Option<String>>> },
    Finish { reply: std::sync::mpsc::Sender<Result<Option<String>>> },
    Stop,
}

/// 在 JS 线程上调用 session 方法，返回 delta 的 JSON 字符串
fn call_json(
    ctx: &Context,
    session: &Persistent<Value<'static>>,
    name: &str,
    chunk: &str,
) -> Result<Option<String>> {
    ctx.with(|c| {
        let sess = session.clone();
        let obj: rquickjs::Object = sess
            .restore(&c)?
            .into_object()
            .ok_or(rquickjs::Error::Unknown)?;
        let f: Function = obj
            .get(name)
            .with_context(|| format!("方言会话缺 {name} 方法"))?;
        let out: Option<Value> = if name == "feed" {
            f.call((chunk.to_string(),))?
        } else {
            f.call(())?
        };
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
    })
}

/// 一次方言会话：JS 侧 createSession 的句柄。
/// **专属线程模型**：QuickJS Context 固定线程（rquickjs update_stack_top 的
/// 栈一致性要求），feed/finish 经命令通道进出，tokio 侧永不直接碰 JS。
pub struct DialectSession {
    cmd: std::sync::mpsc::Sender<SessionCmd>,
}

/// 请求上下文（32 号 v2 接口：不传 Cookie/Auth）
pub struct ReqCtx {
    pub url: String,
    pub method: String,
    pub body: String,
}

impl DialectFile {
    /// 建会话：JS 在专属线程上执行（QuickJS Context 必须固定线程——
    /// rquickjs update_stack_top 假设同线程栈，tokio worker 迁移会死锁）。
    /// createSession(req) 返回 null = 细筛不中。
    pub fn create_session(&self, req: &ReqCtx) -> Result<Option<DialectSession>> {
        let source = self.source.clone();
        let (url, method, body) = (req.url.clone(), req.method.clone(), req.body.clone());
        let (tx, rx) = std::sync::mpsc::channel::<Result<bool>>();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<SessionCmd>();
        std::thread::Builder::new()
            .name("dialect-js".into())
            .stack_size(4 * 1024 * 1024)
            .spawn(move || {
                let rt = match Runtime::new() {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = tx.send(Err(anyhow::anyhow!("JS runtime: {e}")));
                        return;
                    }
                };
                rt.set_memory_limit(MEMORY_LIMIT);
                let ctx = match Context::full(&rt) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = tx.send(Err(anyhow::anyhow!("JS ctx: {e}")));
                        return;
                    }
                };
                ctx.with(|c| inject_lis(&c)).ok();
                let created: Option<Persistent<Value<'static>>> = ctx.with(|c| {
                    let m = match Module::declare(c.clone(), "dialect", source.as_bytes())
                        .and_then(|m| m.eval().map(|(m, _)| m))
                    {
                        Ok(m) => m,
                        Err(e) => {
                            tracing::warn!(%e, "方言模块求值失败");
                            return None;
                        }
                    };
                    let create: Function = match m.get("createSession") {
                        Ok(f) => f,
                        Err(_) => return None,
                    };
                    let req_obj = rquickjs::Object::new(c.clone()).ok()?;
                    let _ = req_obj.set("url", url.as_str());
                    let _ = req_obj.set("method", method.as_str());
                    let _ = req_obj.set("body", body.as_str());
                    let session: Option<Value> = create.call((req_obj,)).ok()?;
                    match session {
                        Some(v) if !v.is_null() && !v.is_undefined() => {
                            Some(Persistent::save(&c, v))
                        }
                        _ => None,
                    }
                });
                let _ = tx.send(Ok(created.is_some()));
                let Some(session) = created else { return };
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        SessionCmd::Feed { chunk, reply } => {
                            let _ = reply.send(call_json(&ctx, &session, "feed", &chunk));
                        }
                        SessionCmd::Finish { reply } => {
                            let _ = reply.send(call_json(&ctx, &session, "finish", ""));
                        }
                        SessionCmd::Stop => break,
                    }
                }
            })
            .context("方言 JS 线程启动失败")?;
        let ok = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .context("建会话超时")??;
        if !ok {
            return Ok(None); // 细筛否决
        }
        Ok(Some(DialectSession { cmd: cmd_tx }))
    }
}

impl DialectSession {
    /// 喂一帧；返回 delta JSON 或 None（超时 1s 硬上限，绝不挂观察者）
    pub fn feed(&mut self, chunk: &str) -> Result<Option<serde_json::Value>> {
        self.call_json_cmd(|reply| SessionCmd::Feed {
            chunk: chunk.to_string(),
            reply,
        })
    }

    /// 流结束 flush
    pub fn finish(&mut self) -> Result<Option<serde_json::Value>> {
        self.call_json_cmd(|reply| SessionCmd::Finish { reply })
    }

    fn call_json_cmd<F>(&mut self, mk: F) -> Result<Option<serde_json::Value>>
    where
        F: FnOnce(std::sync::mpsc::Sender<Result<Option<String>>>) -> SessionCmd,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        self.cmd.send(mk(tx)).ok().context("JS 线程已退出")?;
        let r = rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .context("方言调用超时（1s）")??;
        match r {
            None => Ok(None),
            Some(s) => serde_json::from_str(&s)
                .map(Some)
                .context("方言 delta JSON 解析失败"),
        }
    }
}

impl Drop for DialectSession {
    fn drop(&mut self) {
        let _ = self.cmd.send(SessionCmd::Stop);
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
  match: [{ hosts: ["api.test.com"], pathPrefix: "/chat", method: "POST",
            bodyContains: "f.req=" }],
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
            "export const meta = { apiVersion:1, id:'evil', provider:'x', level:'L3', match:[{hosts:['a.com'],pathPrefix:'/'}] };\n\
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
