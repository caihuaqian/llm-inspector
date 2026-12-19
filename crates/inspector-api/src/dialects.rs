//! 125 号：方言插件包管理面 API（仅本机回环）。
//!
//! - `GET    /api/dialects`              列举已装方言（元信息 + 绑定路由 + 实时装载回执）
//! - `POST   /api/dialects/import`       上传 `.zip` 插件包 → 校验 + QuickJS 预检 → 落盘 + 注册路由
//! - `GET    /api/dialects/<id>/source`  只读查看方言 JS 源码与 manifest
//! - `DELETE /api/dialects/<id>`         卸载方言文件并移除关联路由

use std::collections::BTreeSet;
use std::path::Path;

use hyper::StatusCode;
use llm_inspector_dialect_js::package::{
    is_valid_dialect_id, load_manifest, manifest_path, parse_dialect_zip, script_path,
};
use llm_inspector_dialect_js::scan_dialects_dir;
use llm_inspector_runtime_config::{
    RouteRule, RouteTarget, RoutesApplied, RoutesConfig, atomic_write, ensure_routes, load_routes,
    remove_dialect_routes, routes_applied_path, routes_path, upsert_dialect_route,
};
use serde_json::{Value, json};

use crate::admin::bump_dialect_token;

fn atomic_write_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content).map_err(|e| format!("写入临时文件失败: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("替换文件失败: {e}"))?;
    Ok(())
}

/// `GET /api/dialects`
pub(crate) fn list_dialects(base: &Path) -> (StatusCode, String) {
    let dialects_dir = base.join("dialects");
    let sources = scan_dialects_dir(&dialects_dir);
    let routes_cfg = match load_routes(&routes_path(base)) {
        Ok(Some(c)) => c,
        Ok(None) => RoutesConfig::builtin_default(),
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("{e}") }).to_string(),
            );
        }
    };
    let applied: Option<RoutesApplied> = std::fs::read_to_string(routes_applied_path(base))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());

    let mut ids: BTreeSet<String> = sources.iter().map(|s| s.id.clone()).collect();
    for r in &routes_cfg.routes {
        if let RouteTarget::Dialect(id) = &r.target {
            ids.insert(id.clone());
        }
    }
    if let Some(app) = &applied {
        for d in &app.dialects {
            ids.insert(d.id.clone());
        }
    }

    let items: Vec<Value> = ids
        .into_iter()
        .map(|id| {
            let has_script = sources.iter().any(|s| s.id == id);
            let manifest = load_manifest(&dialects_dir, &id);
            let bound_routes: Vec<&RouteRule> = routes_cfg
                .routes
                .iter()
                .filter(|r| r.target == RouteTarget::Dialect(id.clone()))
                .collect();
            let app_info = applied
                .as_ref()
                .and_then(|a| a.dialects.iter().find(|d| d.id == id));
            let enabled = bound_routes.iter().any(|r| r.enabled);
            json!({
                "id": id,
                "name": manifest.as_ref().map(|m| m.name.as_str()).unwrap_or(id.as_str()),
                "version": manifest.as_ref().map(|m| m.version.as_str()),
                "author": manifest.as_ref().and_then(|m| m.author.as_deref()),
                "description": manifest.as_ref().and_then(|m| m.description.as_deref()),
                "has_manifest": manifest.is_some(),
                "has_script": has_script,
                "default_route": manifest.as_ref().map(|m| &m.route),
                "enabled": enabled,
                "loaded": app_info.map(|a| a.loaded).unwrap_or(false),
                "error": app_info.and_then(|a| a.error.as_deref()),
                "routes": bound_routes,
            })
        })
        .collect();

    (
        StatusCode::OK,
        json!({
            "dialects_dir": dialects_dir.display().to_string(),
            "routes_version": routes_cfg.version,
            "applied_version": applied.as_ref().map(|a| a.version),
            "dialects": items,
        })
        .to_string(),
    )
}

/// `POST /api/dialects/import`（原始 `.zip` 字节体）
pub(crate) fn import_dialect_zip(base: &Path, body: &[u8]) -> Result<Value, String> {
    let pkg = parse_dialect_zip(body).map_err(|e| format!("{e:#}"))?;
    let id = pkg.manifest.id.clone();
    let dialects_dir = base.join("dialects");
    std::fs::create_dir_all(&dialects_dir).map_err(|e| format!("创建 dialects 目录失败: {e}"))?;

    // 先校验路由片段本身合法，再落盘，避免留下残缺文件
    let mut routes_cfg = ensure_routes(base).map_err(|e| format!("读取 routes.json 失败: {e}"))?;
    let inserted = upsert_dialect_route(&mut routes_cfg, &id, pkg.manifest.route.clone())?;

    atomic_write_file(&script_path(&dialects_dir, &id), &pkg.source)?;
    let manifest_json = serde_json::to_string_pretty(&pkg.manifest)
        .map_err(|e| format!("序列化 manifest 失败: {e}"))?;
    atomic_write_file(&manifest_path(&dialects_dir, &id), &manifest_json)?;

    if inserted {
        routes_cfg.version += 1;
        let text = serde_json::to_string_pretty(&routes_cfg)
            .map_err(|e| format!("序列化 routes.json 失败: {e}"))?;
        atomic_write(&routes_path(base), &text).map_err(|e| format!("写 routes.json 失败: {e}"))?;
    } else {
        // 同名升级：用户自定义域名和启停不变，推一次重载令牌确保引擎立刻换新
        let _ = bump_dialect_token(base, &id);
    }

    Ok(json!({
        "ok": true,
        "id": id,
        "name": pkg.manifest.name,
        "version": pkg.manifest.version,
        "upgraded": !inserted,
        "routes_version": routes_cfg.version,
    }))
}

/// `DELETE /api/dialects/<id>`
pub(crate) fn delete_dialect(base: &Path, id: &str) -> (StatusCode, String) {
    if !is_valid_dialect_id(id) {
        return (
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("非法方言 id: {id}") }).to_string(),
        );
    }
    let dialects_dir = base.join("dialects");
    for path in [script_path(&dialects_dir, id), manifest_path(&dialects_dir, id)] {
        if let Err(e) = std::fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("删除 {} 失败: {e}", path.display()) }).to_string(),
            );
        }
    }

    let mut routes_version = 0u64;
    match load_routes(&routes_path(base)) {
        Ok(Some(mut cfg)) => {
            if remove_dialect_routes(&mut cfg, id) {
                cfg.version += 1;
                if let Ok(text) = serde_json::to_string_pretty(&cfg)
                    && let Err(e) = atomic_write(&routes_path(base), &text)
                {
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": format!("更新 routes.json 失败: {e}") }).to_string(),
                    );
                }
            }
            routes_version = cfg.version;
        }
        Ok(None) => {}
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("读取 routes.json 失败: {e}") }).to_string(),
            );
        }
    }

    (
        StatusCode::OK,
        json!({ "ok": true, "id": id, "routes_version": routes_version }).to_string(),
    )
}

/// `GET /api/dialects/<id>/source`
pub(crate) fn get_dialect_source(base: &Path, id: &str) -> (StatusCode, String) {
    if !is_valid_dialect_id(id) {
        return (
            StatusCode::BAD_REQUEST,
            json!({ "error": format!("非法方言 id: {id}") }).to_string(),
        );
    }
    let dialects_dir = base.join("dialects");
    let Ok(source) = std::fs::read_to_string(script_path(&dialects_dir, id)) else {
        return (
            StatusCode::NOT_FOUND,
            json!({ "error": format!("方言脚本 {id}.js 不存在") }).to_string(),
        );
    };
    let manifest = load_manifest(&dialects_dir, id);
    (
        StatusCode::OK,
        json!({ "id": id, "source": source, "manifest": manifest }).to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Crc;

    fn store_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        for &(name, content) in files {
            let local_off = out.len() as u32;
            let mut crc = Crc::new();
            crc.update(content);
            let crc_val = crc.sum();
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&crc_val.to_le_bytes());
            out.extend_from_slice(&(content.len() as u32).to_le_bytes());
            out.extend_from_slice(&(content.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(content);

            cd.extend_from_slice(b"PK\x01\x02");
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&crc_val.to_le_bytes());
            cd.extend_from_slice(&(content.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(content.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_off = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn dialect_import_upgrade_source_and_delete_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let manifest_v1 = br#"{
            "schema_version": 1,
            "id": "demo-web",
            "name": "Demo Web",
            "version": "1.0.0",
            "author": "alice",
            "description": "demo dialect",
            "route": {
                "match": { "hosts": ["demo.example.com"], "methods": ["POST"], "path": "/chat" },
                "conversation_key": "flow",
                "provider": "demo",
                "source": "demo.example.com"
            }
        }"#;
        let js_v1 = b"export function createAccumulator(h) { return { onRequest() {} }; }";
        let zip1 = store_zip(&[("manifest.json", manifest_v1), ("index.js", js_v1)]);

        // 1. 首次导入：落盘并把路由插在 auto 之前
        let r1 = import_dialect_zip(dir.path(), &zip1).unwrap();
        assert_eq!(r1["id"], "demo-web");
        assert_eq!(r1["upgraded"], false);
        let cfg = load_routes(&routes_path(dir.path())).unwrap().unwrap();
        let idx = cfg
            .routes
            .iter()
            .position(|r| r.id == "dialect-demo-web")
            .unwrap();
        assert_eq!(cfg.routes[idx + 1].target, RouteTarget::Auto);

        // 2. 用户改了自定义反代域名，再升级到 v1.1.0：保留自定义域名，脚本更新
        let mut custom = cfg;
        custom.routes[idx].r#match.hosts = vec!["my-proxy.internal".into()];
        atomic_write(
            &routes_path(dir.path()),
            &serde_json::to_string_pretty(&custom).unwrap(),
        )
        .unwrap();

        let manifest_v2 = String::from_utf8_lossy(manifest_v1).replace("1.0.0", "1.1.0");
        let js_v2 = b"// v2\nexport function createAccumulator(h) { return { onRequest() {} }; }";
        let zip2 = store_zip(&[
            ("manifest.json", manifest_v2.as_bytes()),
            ("index.js", js_v2),
        ]);
        let r2 = import_dialect_zip(dir.path(), &zip2).unwrap();
        assert_eq!(r2["upgraded"], true);
        let cfg2 = load_routes(&routes_path(dir.path())).unwrap().unwrap();
        assert_eq!(
            cfg2.routes[idx].r#match.hosts,
            vec!["my-proxy.internal"],
            "升级方言应保留用户自定义域名"
        );

        // 3. 查看源码 & 列表
        let (sc, body) = get_dialect_source(dir.path(), "demo-web");
        assert_eq!(sc, StatusCode::OK);
        assert!(body.contains("// v2"));
        let (lc, list_body) = list_dialects(dir.path());
        assert_eq!(lc, StatusCode::OK);
        let lv: Value = serde_json::from_str(&list_body).unwrap();
        assert_eq!(lv["dialects"].as_array().unwrap().len(), 1);
        assert_eq!(lv["dialects"][0]["version"], "1.1.0");

        // 4. 卸载：文件与路由一起清理
        let (dc, _) = delete_dialect(dir.path(), "demo-web");
        assert_eq!(dc, StatusCode::OK);
        assert!(!script_path(&dir.path().join("dialects"), "demo-web").exists());
        let cfg3 = load_routes(&routes_path(dir.path())).unwrap().unwrap();
        assert!(cfg3.routes.iter().all(|r| r.id != "dialect-demo-web"));
    }
}
