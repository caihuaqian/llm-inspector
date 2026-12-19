//! 内嵌 Web 读面（ui/dist）：inspector serve 同源托管，浏览器直出完整界面。
//!
//! Linux/服务器形态没有 Tauri 壳（85 号），本模块就是那个"好看的前端"。
//! 前端 api.ts 按协议运行时自适应：http(s) 同源 → 相对 /api；tauri:// → 绝对 8642。

use include_dir::{Dir, include_dir};

/// 构建时嵌入的 ui/dist（先 `npm run build`，见 ui/README）。
static UI_DIST: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/../../ui/dist");

/// 按路径找内嵌文件。`/` → index.html；`/assets/x.js` → dist/assets/x.js。
/// 找不到返回 None（调用方回退 API 索引 JSON 或 404）。
pub fn lookup(path: &str) -> Option<(&'static [u8], &'static str)> {
    let rel = match path {
        "/" => "index.html",
        p => p.trim_start_matches('/'),
    };
    let file = UI_DIST.get_file(rel)?;
    Some((file.contents(), content_type(rel)))
}

/// 是否已嵌入 UI（include_dir 恒非空，保留接口供调用方语义清晰）。
pub fn embedded() -> bool {
    UI_DIST.files().next().is_some()
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "woff2" => "font/woff2",
        "json" | "map" => "application/json",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_serves_html() {
        let (body, ct) = lookup("/").expect("index.html 应嵌入");
        assert!(ct.starts_with("text/html"));
        assert!(body.starts_with(b"<!doctype html") || body.starts_with(b"<!DOCTYPE html"));
    }

    #[test]
    fn asset_and_404() {
        // dist/assets 下必有产物（npm run build 后才编译本 crate）
        let asset = UI_DIST
            .files()
            .find(|f| f.path().to_str().unwrap_or("").contains("assets/"));
        if let Some(f) = asset {
            let name = f.path().to_str().unwrap();
            assert!(lookup(&format!("/{name}")).is_some());
        }
        assert!(lookup("/no-such-file.xyz").is_none());
    }
}
