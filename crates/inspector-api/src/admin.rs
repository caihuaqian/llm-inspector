//! 48 / 107 号：管理面（仅本机回环）——运行配置与协议路由表。
//!
//! 都是"写文件通道"：这里只落盘，宿主的 watcher ≤2 秒应用并写回执；生效与否以回执为准，
//! 绝不拿保存冒充生效。
//!
//! - `/api/runtime-config`：监听规则与采样策略。系统扩展也读这份文件，所以只放进程过滤
//! - `/api/routes`：协议分流路由表 `routes.json`——哪个 URL 归哪个协议、哪个 JS 方言，
//!   以及路由与方言**唯一**的启停开关（107 号）。与上一份物理隔离：改协议路由不惊动
//!   系统扩展
//! - `/api/mitm-bypass`：TLS 免解密绕过表 `mitm-bypass.json` 与自动熔断快照回执（123 号）
//! - `/api/dialects/<id>/reload`：请宿主换掉某个方言的引擎（源码没变也换）

use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::{Method, Request, StatusCode};
use llm_inspector_runtime_config::{
    MitmBypassClear, MitmBypassConfig, ReloadTokens, RoutesConfig, atomic_write,
    compile_bypass_rules, load_mitm_bypass, load_routes, mitm_bypass_applied_path,
    mitm_bypass_clear_path, mitm_bypass_path, routes_applied_path, routes_path, routes_reload_path,
};
use serde_json::json;

use super::{BoxedResp, text_response};

/// 这些路径归管理面处理
pub(crate) fn is_manage_path(path: &str) -> bool {
    path == "/api/runtime-config"
        || path == "/api/routes"
        || path == "/api/routes/reset"
        || path == "/api/mitm-bypass"
        || path == "/api/mitm-bypass/clear-auto"
        || path == "/api/ca-trust"
        || path.starts_with("/api/ca-trust/")
        || path == "/api/dialects"
        || path.starts_with("/api/dialects/")
}

pub(crate) async fn manage_response(
    method: Method,
    path: String,
    req: Request<Incoming>,
    base: &std::path::Path,
) -> BoxedResp {
    let get = method == Method::GET;
    let put = method == Method::PUT;
    let post = method == Method::POST;
    let del = method == Method::DELETE;
    let (status, body) = match path.as_str() {
        "/api/runtime-config" if get => runtime_config(base),
        "/api/runtime-config" if put => {
            return with_body(req, base, |body, base| {
                save_runtime_config(base, body)
                    .map(|version| json!({ "ok": true, "version": version }))
            })
            .await;
        }
        "/api/routes" if get => routes(base),
        "/api/routes" if put => {
            return with_body(req, base, |body, base| {
                save_routes(base, body).map(|version| json!({ "ok": true, "version": version }))
            })
            .await;
        }
        "/api/routes/reset" if post => match reset_routes(base) {
            Ok(version) => (
                StatusCode::OK,
                json!({ "ok": true, "version": version }).to_string(),
            ),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e }).to_string(),
            ),
        },
        "/api/mitm-bypass" if get => mitm_bypass(base),
        "/api/mitm-bypass" if put => {
            return with_body(req, base, |body, base| {
                save_mitm_bypass(base, body)
                    .map(|version| json!({ "ok": true, "version": version }))
            })
            .await;
        }
        "/api/mitm-bypass/clear-auto" if post => match bump_mitm_bypass_clear(base) {
            Ok(token) => (
                StatusCode::OK,
                json!({ "ok": true, "clear_token": token }).to_string(),
            ),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": e }).to_string(),
            ),
        },
        "/api/ca-trust" if get => crate::ca_trust::get_ca_trust(base),
        "/api/ca-trust/system" if post => {
            return with_body(req, base, |body, base| {
                crate::ca_trust::set_system_trust(base, body)
            })
            .await;
        }
        "/api/ca-trust/node-env" if put => {
            return with_body(req, base, |body, base| {
                crate::ca_trust::set_node_env(base, body)
            })
            .await;
        }
        "/api/dialects" if get => crate::dialects::list_dialects(base),
        "/api/dialects/import" if post => {
            return with_body(req, base, |body, base| {
                crate::dialects::import_dialect_zip(base, body)
            })
            .await;
        }
        p if get && p.starts_with("/api/dialects/") && p.ends_with("/source") => {
            let id = p
                .trim_start_matches("/api/dialects/")
                .trim_end_matches("/source");
            let decoded = super::percent_decode(id).unwrap_or_else(|| id.to_string());
            crate::dialects::get_dialect_source(base, &decoded)
        }
        p if del && p.starts_with("/api/dialects/") => {
            let id = p.trim_start_matches("/api/dialects/");
            let decoded = super::percent_decode(id).unwrap_or_else(|| id.to_string());
            crate::dialects::delete_dialect(base, &decoded)
        }
        p if post && p.starts_with("/api/dialects/") && p.ends_with("/reload") => {
            // POST /api/dialects/<id>/reload —— 推进这个方言的重载计数（宿主据此强制换引擎）
            let id = p
                .trim_start_matches("/api/dialects/")
                .trim_end_matches("/reload");
            let decoded = super::percent_decode(id).unwrap_or_else(|| id.to_string());
            if decoded.is_empty() {
                (StatusCode::BAD_REQUEST, "{\"error\":\"缺方言 id\"}".into())
            } else {
                match bump_dialect_token(base, &decoded) {
                    Ok(token) => (
                        StatusCode::OK,
                        json!({ "ok": true, "token": token }).to_string(),
                    ),
                    Err(e) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({ "error": e }).to_string(),
                    ),
                }
            }
        }
        _ => (
            StatusCode::METHOD_NOT_ALLOWED,
            format!("{{\"error\":\"无此管理路由: {method} {path}\"}}"),
        ),
    };
    text_response(status, body)
}

/// 读请求体后交给 `f`：成功 200，校验失败 400（带原因），读不出 400
async fn with_body<F>(req: Request<Incoming>, base: &std::path::Path, f: F) -> BoxedResp
where
    F: FnOnce(&bytes::Bytes, &std::path::Path) -> Result<serde_json::Value, String>,
{
    let Ok(body) = req.collect().await.map(|b| b.to_bytes()) else {
        return text_response(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"body 读取失败\"}".into(),
        );
    };
    match f(&body, base) {
        Ok(v) => text_response(StatusCode::OK, v.to_string()),
        Err(e) => text_response(StatusCode::BAD_REQUEST, json!({ "error": e }).to_string()),
    }
}

fn read_json(path: &std::path::Path) -> Option<serde_json::Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

fn runtime_config(base: &std::path::Path) -> (StatusCode, String) {
    let saved =
        llm_inspector_runtime_config::load(&llm_inspector_runtime_config::config_path(base));
    let applied: Option<serde_json::Value> =
        read_json(&llm_inspector_runtime_config::applied_path(base));
    let saved_json = match saved {
        Ok(Some(c)) => serde_json::to_value(&c).unwrap_or(serde_json::Value::Null),
        Ok(None) => serde_json::Value::Null,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("保存的配置解析失败: {e}") }).to_string(),
            );
        }
    };
    (
        StatusCode::OK,
        // 89 号：platform 供 UI 因地制宜渲染模式（老 UI 忽略之）
        json!({ "platform": std::env::consts::OS, "saved": saved_json, "applied": applied })
            .to_string(),
    )
}

/// 路由表：已保存的 + 宿主回执（生效版本、每个方言脚本的装载状态）
fn routes(base: &std::path::Path) -> (StatusCode, String) {
    let saved = match load_routes(&routes_path(base)) {
        Ok(Some(c)) => serde_json::to_value(&c).unwrap_or(serde_json::Value::Null),
        Ok(None) => serde_json::Value::Null,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("{e}") }).to_string(),
            );
        }
    };
    let applied = read_json(&routes_applied_path(base));
    (
        StatusCode::OK,
        json!({ "saved": saved, "applied": applied }).to_string(),
    )
}

/// 校验 + 保存路由表（version 自动 +1；原子写）
fn save_routes(base: &std::path::Path, body: &[u8]) -> Result<u64, String> {
    let mut cfg: RoutesConfig =
        serde_json::from_slice(body).map_err(|e| format!("JSON 非法: {e}"))?;
    cfg.validate()?;
    let current =
        load_routes(&routes_path(base)).map_err(|e| format!("现存路由表解析失败: {e}"))?;
    cfg.version = current.map(|c| c.version + 1).unwrap_or(1);
    atomic_write(
        &routes_path(base),
        &serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("写盘失败: {e}"))?;
    Ok(cfg.version)
}

/// 恢复默认规则：内置规则回来，用户加的没了；已播种过的方言名保留（免得重启又长回来）
fn reset_routes(base: &std::path::Path) -> Result<u64, String> {
    let current = load_routes(&routes_path(base)).ok().flatten();
    let mut cfg = RoutesConfig::builtin_default();
    let (seeded, version) = current
        .map(|c| (c.seeded_dialects, c.version + 1))
        .unwrap_or_default();
    cfg.seeded_dialects = seeded;
    cfg.version = version;
    atomic_write(
        &routes_path(base),
        &serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("写盘失败: {e}"))?;
    Ok(cfg.version)
}

/// 指定方言的重载计数 +1（宿主的 watcher 看到计数变了就强制换引擎）
pub(crate) fn bump_dialect_token(base: &std::path::Path, id: &str) -> Result<u64, String> {
    let path = routes_reload_path(base);
    let mut tokens: ReloadTokens = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let token = tokens.tokens.entry(id.to_string()).or_insert(0);
    *token += 1;
    let out = *token;
    atomic_write(
        &path,
        &serde_json::to_string_pretty(&tokens).map_err(|e| e.to_string())?,
    )
    .map_err(|e| format!("写盘失败: {e}"))?;
    Ok(out)
}

/// 校验 + 保存运行配置（version 自动 +1；原子写）。
/// 107 号：`plugins` 只是兼容字段，原样落盘，不再校验（方言开关在路由表里）
fn save_runtime_config(base: &std::path::Path, body: &[u8]) -> Result<u64, String> {
    let mut cfg: llm_inspector_runtime_config::RuntimeConfig =
        serde_json::from_slice(body).map_err(|e| format!("JSON 非法: {e}"))?;
    cfg.version = {
        let current =
            llm_inspector_runtime_config::load(&llm_inspector_runtime_config::config_path(base))
                .map_err(|e| format!("现存配置解析失败: {e}"))?;
        current.map(|c| c.version + 1).unwrap_or(1)
    };
    // 校验：unknown 三档；filters 空列表 = 不接管任何新连接（语义明确允许）
    if !matches!(cfg.unknown.as_str(), "sample" | "full" | "off") {
        return Err(format!("unknown 非法: {}（sample/full/off）", cfg.unknown));
    }
    // 53 号：规则编译校验（坏正则 → 400 带具体规则值；旧字符串按子串转义）
    llm_inspector_runtime_config::compile_rules(&cfg.filters)
        .map_err(|e| format!("监听规则非法: {e}"))?;
    // 89 号：平台模式校验——Linux 仅收 path/cmdline（name/pid → 400）；macOS 不收 cmdline
    if let Some(err) = platform_mode_error(&cfg.filters) {
        return Err(err);
    }
    let path = llm_inspector_runtime_config::config_path(base);
    atomic_write(
        &path,
        &serde_json::to_string_pretty(&cfg).map_err(|e| format!("序列化失败: {e}"))?,
    )
    .map_err(|e| format!("写盘失败: {e}"))?;
    Ok(cfg.version)
}

fn mitm_bypass(base: &std::path::Path) -> (StatusCode, String) {
    let saved = load_mitm_bypass(&mitm_bypass_path(base));
    let applied: Option<serde_json::Value> = read_json(&mitm_bypass_applied_path(base));
    let saved_json = match saved {
        Ok(Some(c)) => serde_json::to_value(&c).unwrap_or(serde_json::Value::Null),
        Ok(None) => serde_json::Value::Null,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": format!("mitm-bypass.json 解析失败: {e}") }).to_string(),
            );
        }
    };
    (
        StatusCode::OK,
        json!({ "saved": saved_json, "applied": applied }).to_string(),
    )
}

fn save_mitm_bypass(base: &std::path::Path, body: &[u8]) -> Result<u64, String> {
    let mut cfg: MitmBypassConfig =
        serde_json::from_slice(body).map_err(|e| format!("JSON 非法: {e}"))?;
    compile_bypass_rules(&cfg.rules).map_err(|e| format!("绕过规则非法: {e}"))?;
    let current = load_mitm_bypass(&mitm_bypass_path(base))
        .map_err(|e| format!("现存 mitm-bypass.json 解析失败: {e}"))?;
    cfg.version = current.map(|c| c.version + 1).unwrap_or(1);
    atomic_write(
        &mitm_bypass_path(base),
        &serde_json::to_string_pretty(&cfg).map_err(|e| format!("序列化失败: {e}"))?,
    )
    .map_err(|e| format!("写盘失败: {e}"))?;
    Ok(cfg.version)
}

pub(crate) fn bump_mitm_bypass_clear(base: &std::path::Path) -> Result<u64, String> {
    let path = mitm_bypass_clear_path(base);
    let mut state: MitmBypassClear = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    state.clear_token += 1;
    atomic_write(
        &path,
        &serde_json::to_string_pretty(&state).map_err(|e| format!("序列化失败: {e}"))?,
    )
    .map_err(|e| format!("写盘失败: {e}"))?;
    Ok(state.clear_token)
}

/// 89 号：按当前平台校验规则模式，非法返回 400 文案（None = 通过）
fn platform_mode_error(filters: &[llm_inspector_runtime_config::FilterSpec]) -> Option<String> {
    use llm_inspector_runtime_config::{FilterSpec, RuleMode};
    filters.iter().find_map(|f| {
        let FilterSpec::Rule(r) = f else {
            return None; // 旧裸字符串 = path 语义，两平台合法
        };
        let unsupported = match std::env::consts::OS {
            "linux" => !matches!(r.mode, RuleMode::Path | RuleMode::Cmdline),
            _ => matches!(r.mode, RuleMode::Cmdline),
        };
        unsupported.then(|| {
            let hint = if std::env::consts::OS == "linux" {
                "Linux 仅支持路径正则（path）与命令行正则（cmdline）"
            } else {
                "当前平台不支持命令行正则模式，请使用路径正则"
            };
            format!("{hint}：mode={:?} value={:?}", r.mode, r.value)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 本平台（编译期常量）的行为：macOS 收 name/path/pid、拒 cmdline；
    /// Linux 收 path/cmdline、拒 name/pid。旧裸字符串恒合法。
    #[test]
    fn platform_mode_validation() {
        use llm_inspector_runtime_config::{FilterRule, FilterSpec, RuleMode};
        let spec = |mode: RuleMode| {
            FilterSpec::Rule(FilterRule {
                mode,
                value: "x".into(),
                exclude: false,
            })
        };
        assert!(platform_mode_error(&[FilterSpec::Str("legacy".into())]).is_none());
        assert!(platform_mode_error(&[spec(RuleMode::Path)]).is_none());
        if cfg!(target_os = "macos") {
            assert!(platform_mode_error(&[spec(RuleMode::Name)]).is_none());
            assert!(platform_mode_error(&[spec(RuleMode::Pid)]).is_none());
            assert!(platform_mode_error(&[spec(RuleMode::Cmdline)]).is_some());
        } else if cfg!(target_os = "linux") {
            assert!(platform_mode_error(&[spec(RuleMode::Cmdline)]).is_none());
            assert!(platform_mode_error(&[spec(RuleMode::Name)]).is_some());
            assert!(platform_mode_error(&[spec(RuleMode::Pid)]).is_some());
        }
    }

    #[test]
    fn save_and_reset_routes() {
        let dir = tempfile::tempdir().unwrap();
        // 首存：version 1
        let mut cfg = RoutesConfig::builtin_default();
        cfg.version = 99;
        let v = save_routes(dir.path(), &serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert_eq!(v, 1, "版本号由服务端定，不信客户端");
        // 坏表：id 重复 → 400 的原因
        cfg.routes.push(cfg.routes[0].clone());
        let err = save_routes(dir.path(), &serde_json::to_vec(&cfg).unwrap()).unwrap_err();
        assert!(err.contains("重复"), "{err}");
        // 恢复默认：内置规则回来，播种名单保留，版本推进
        let mut seeded = RoutesConfig::builtin_default();
        seeded.seeded_dialects = vec!["my-chat".into()];
        atomic_write(
            &routes_path(dir.path()),
            &serde_json::to_string(&seeded).unwrap(),
        )
        .unwrap();
        let v = reset_routes(dir.path()).unwrap();
        assert_eq!(v, 2);
        let back = load_routes(&routes_path(dir.path())).unwrap().unwrap();
        assert_eq!(
            back.routes.len(),
            RoutesConfig::builtin_default().routes.len()
        );
        assert_eq!(back.seeded_dialects, ["my-chat"]);
    }

    /// 裸 TCP 发一个请求，读回整个响应：(状态码, 全文)
    async fn http(port: u16, method: &str, path: &str, body: &str) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
             content-type: application/json\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        s.write_all(head.as_bytes()).await.unwrap();
        s.write_all(body.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        let code = text
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        (code, text)
    }

    /// 走真实 HTTP：四个路由端点都通，旧的插件重载端点已经不在
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn routes_endpoints_over_http() {
        let dir = tempfile::tempdir().unwrap();
        llm_inspector_trace_store::Store::open_with(dir.path(), Default::default()).unwrap();
        let mut server = super::super::HttpServer::start(dir.path(), 0)
            .await
            .unwrap();
        let port = server.local_addr().port();

        // 首次 GET：还没有 routes.json（宿主启动时才生成）
        let (code, body) = http(port, "GET", "/api/routes", "").await;
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("\"saved\":null"), "{body}");

        // PUT：保存一张合法表（版本号由服务端定）
        let cfg = RoutesConfig::builtin_default();
        let json = serde_json::to_string(&cfg).unwrap();
        let (code, body) = http(port, "PUT", "/api/routes", &json).await;
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("\"version\":1"), "{body}");
        assert!(
            load_routes(&routes_path(dir.path())).unwrap().is_some(),
            "落盘了"
        );

        // PUT 坏表：400 带原因
        let mut bad = cfg.clone();
        bad.routes.push(cfg.routes[0].clone());
        let (code, body) = http(
            port,
            "PUT",
            "/api/routes",
            &serde_json::to_string(&bad).unwrap(),
        )
        .await;
        assert_eq!(code, 400, "{body}");
        assert!(body.contains("重复"), "{body}");

        // 重载计数
        let (code, body) = http(port, "POST", "/api/dialects/web-gemini/reload", "").await;
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("\"token\":1"), "{body}");

        // 恢复默认
        let (code, _) = http(port, "POST", "/api/routes/reset", "").await;
        assert_eq!(code, 200);
        let saved = load_routes(&routes_path(dir.path())).unwrap().unwrap();
        assert_eq!(saved.routes.len(), cfg.routes.len());
        assert_eq!(saved.version, 2, "首存 1；坏表被拒不占版本号；恢复默认 2");

        // 旧的插件重载端点不再存在：不再是 200，也不改任何文件
        let (code, _) = http(port, "POST", "/api/plugins/web-gemini/reload", "").await;
        assert_ne!(code, 200, "方言重载只走 /api/dialects/<id>/reload");

        // 运行配置读面照旧（plugins 不再写出）
        let (code, body) = http(port, "GET", "/api/runtime-config", "").await;
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("\"platform\""), "{body}");

        // 123 号：MITM 免解密绕过配置读写与清空熔断令牌
        let (code, body) = http(port, "GET", "/api/mitm-bypass", "").await;
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("\"saved\":null"), "{body}");

        let (code, body) = http(
            port,
            "PUT",
            "/api/mitm-bypass",
            r#"{"version":0,"auto_bypass":true,"rules":["*.tgalileo.com",{"host":"download.codebuddy.*","process":"WorkBuddy"}]}"#,
        )
        .await;
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("\"version\":1"), "{body}");

        // 非法带路径模式 → 400
        let (code, body) = http(
            port,
            "PUT",
            "/api/mitm-bypass",
            r#"{"version":1,"auto_bypass":true,"rules":["www.workbuddy.ai/api/credits"]}"#,
        )
        .await;
        assert_eq!(code, 400, "{body}");

        let (code, body) = http(port, "POST", "/api/mitm-bypass/clear-auto", "").await;
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("\"clear_token\":1"), "{body}");

        server.shutdown().await.unwrap();
    }

    #[test]
    fn reload_token_bumps_per_dialect() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(bump_dialect_token(dir.path(), "web-gemini").unwrap(), 1);
        assert_eq!(bump_dialect_token(dir.path(), "web-gemini").unwrap(), 2);
        assert_eq!(bump_dialect_token(dir.path(), "other").unwrap(), 1);
        let tokens: ReloadTokens =
            serde_json::from_str(&std::fs::read_to_string(routes_reload_path(dir.path())).unwrap())
                .unwrap();
        assert_eq!(tokens.tokens["web-gemini"], 2);
        assert_eq!(tokens.tokens["other"], 1);
    }
}
