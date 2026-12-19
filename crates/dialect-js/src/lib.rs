//! JS 方言宿主（32 号 P2 → 39 号 v4 → 107 号纯解码器）。
//!
//! `dialects/<名字>.js` 是一个只懂某种私有协议的解码器：导出
//! `createAccumulator(handlers)`，靠事件攒状态、`handlers.emit(json)` 推出一轮轮调用。
//! 它**不声明自己匹配哪条 URL**——那是 `routes.json` 的事（107 号），方言的身份就是
//! 文件名。换反代域名改路由表，不用动 `.js`。
//!
//! 这里只做三件事：扫目录、给引擎注入原生工具、（v4，见 [`v4`]）跑引擎线程。
//! 扫描与装载不碰 JS——只读文件、算指纹；只有被启用的路由引用到的脚本才会起引擎。
//!
//! 沙箱不变：不注册任何 io/net 模块（QuickJS 裸 runtime）；内存上限 32MB；
//! 每条命令 200ms 预算；JS 异常只影响它自己，不 panic 跨 FFI。

use std::path::{Path, PathBuf};

use anyhow::Result;
use rquickjs::Function;

pub mod package;
pub mod v4;

const MEMORY_LIMIT: usize = 32 * 1024 * 1024;

/// `dialects/` 里的一个脚本（还没起引擎）
#[derive(Debug, Clone)]
pub struct DialectSource {
    /// 文件名，不含扩展名（`web-gemini.js` → `web-gemini`）
    pub id: String,
    pub path: PathBuf,
    pub source: String,
    /// 源码指纹（热重载判据：变了才换引擎）
    pub source_hash: u64,
    /// 文件头可选的一行 `// @default-route: {…}`——还没绑定路由时照它生成一条
    pub default_route: Option<serde_json::Value>,
}

/// 扫描目录下全部 `.js`（按文件名排序，结果稳定）。只读文件，不执行 JS。
/// 读不出来或不是 UTF-8 的文件跳过。
pub fn scan_dialects_dir(dir: &Path) -> Vec<DialectSource> {
    let mut out: Vec<DialectSource> = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("js") {
            continue;
        }
        let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(source) = std::fs::read_to_string(&path) else {
            continue;
        };
        out.push(DialectSource {
            id: id.to_string(),
            source_hash: source_hash(&source),
            default_route: default_route_comment(&source),
            path,
            source,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

pub fn source_hash(source: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut h);
    h.finish()
}

/// 文件前 5 行里的 `// @default-route: {…}`（单行 JSON；没有或不是 JSON 都当没有）
fn default_route_comment(source: &str) -> Option<serde_json::Value> {
    source.lines().take(5).find_map(|line| {
        let json = line.trim_start().strip_prefix("// @default-route:")?.trim();
        serde_json::from_str(json).ok()
    })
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
                Ok(bytes) => bytes
                    .iter()
                    .map(|&b| char::from_u32(b as u32).unwrap())
                    .collect(),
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
            s.as_bytes()
                .iter()
                .map(|&b| char::from_u32(b as u32).unwrap())
                .collect()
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
            out.iter()
                .map(|&b| char::from_u32(b as u32).unwrap())
                .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_reads_files_without_running_js() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b.js"), "this is not even javascript {{{").unwrap();
        std::fs::write(
            dir.path().join("a.js"),
            "// @default-route: {\"match\": {\"hosts\": [\"chat.example.com\"]}}\nexport function createAccumulator() {}",
        )
        .unwrap();
        std::fs::write(dir.path().join("notes.txt"), "ignore me").unwrap();
        std::fs::write(dir.path().join("c.js"), [0xff, 0xfe, 0xfd]).unwrap();
        let found = scan_dialects_dir(dir.path());
        // 坏 JS 照样入册（引擎起不起得来是装载期的事）；非 UTF-8 与非 .js 不算
        assert_eq!(
            found.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(
            found[0].default_route,
            Some(serde_json::json!({"match": {"hosts": ["chat.example.com"]}}))
        );
        assert_eq!(found[1].default_route, None);
        assert_ne!(found[0].source_hash, found[1].source_hash);
        assert!(scan_dialects_dir(&dir.path().join("missing")).is_empty());
    }

    /// 仓库里的方言不带任何 URL 声明：匹配规则只在 routes.json 里
    #[test]
    fn repo_dialect_declares_no_urls() {
        let js = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dialects");
        let found = scan_dialects_dir(&js);
        let gemini = found
            .iter()
            .find(|d| d.id == "web-gemini")
            .expect("dialects/web-gemini.js");
        assert!(
            gemini.source.contains("export function createAccumulator"),
            "只导出解码器"
        );
        assert!(
            !gemini.source.contains("export const meta"),
            "不再在脚本里声明 meta"
        );
        for url in [
            "clients6.google.com",
            "gemini.google.com",
            "/v1/processSession",
        ] {
            assert!(!gemini.source.contains(url), "{url} 不该写死在脚本里");
        }
    }
}
