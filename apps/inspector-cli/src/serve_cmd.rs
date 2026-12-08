//! `inspector serve`（25 号阶段 0）：localhost 只读 HTTP + SSE live 推流。
//!
//! 读面 = trace-store 库 API（与将来的 Tauri 壳同源，单一真相源）。
//! 数据由 B2 扩展进程写入（WAL），本进程纯读——跨进程并发安全。
//! live 推流为 1s 轮询（写者在另一进程，无法进程内 broadcast；WAL 下代价极低）。

use anyhow::Result;
use hyper::body::Incoming;
use http_body_util::BodyExt;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use llm_inspector_trace_store::Query;
use serde_json::json;

use crate::base;

pub async fn run(port: u16) -> Result<()> {
    let db = base().join("traces.sqlite");
    // 清库重建后扩展可能还没创建库——等它出现（最多 60s）
    // 职责分工：扩展写（含建库）→ serve 读；serve 不创建 schema
    for i in 0..60 {
        if db.exists() {
            break;
        }
        if i == 0 {
            println!("等待数据库出现（扩展进程负责创建）…");
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    if !db.exists() {
        anyhow::bail!("数据库 60s 内未出现：{}（扩展是否已启动？）", db.display());
    }
    Query::open(&db)?;

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    println!("llm-inspector serve → http://127.0.0.1:{port}");
    println!("  GET /api/calls?limit=&before=   调用列表（分页）");
    println!("  GET /api/calls/<id>             单条详情");
    println!("  GET /api/blob/<sha256>          blob 解引用");
    println!("  GET /api/summary                按 provider 聚合");
    println!("  GET /api/events                 SSE live（新调用推流）");
    println!("  只绑 127.0.0.1；Ctrl-C 停止");

    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(async move {
            let service = service_fn(handle);
            let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(TokioIo::new(stream), service)
                .await;
        });
    }
}

type BoxedResp = Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>>;

/// CORS：UI 来自 :5174(vite dev) 或 tauri://localhost——本机面放行。
/// methods/headers 供预检应答（PUT/POST + content-type 触发预检）。
const CORS: [(&str, &str); 4] = [
    ("access-control-allow-origin", "*"),
    ("cache-control", "no-cache"),
    ("access-control-allow-methods", "GET, PUT, POST, OPTIONS"),
    ("access-control-allow-headers", "content-type"),
];

async fn handle(req: Request<Incoming>) -> std::result::Result<BoxedResp, std::convert::Infallible> {
    use http_body_util::BodyExt;

    // 只信任本机回环来源（Host 校验——localhost 单用户工具的最小攻击面）
    let host_ok = req
        .headers()
        .get(hyper::header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(|h| h.starts_with("127.0.0.1") || h.starts_with("localhost"))
        .unwrap_or(false);
    if !host_ok {
        return Ok(text_response(StatusCode::FORBIDDEN, "仅限 localhost 访问\n".to_string()));
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or_default().to_string();
    let db = base().join("traces.sqlite");

    // SSE：升级为长连接前先回普通响应的路由表
    if method == hyper::Method::GET && path == "/api/events" {
        return Ok(sse_response(db));
    }

    // CORS 预检（48 号保存并应用的浏览器路径）：PUT + content-type:application/json
    // 属非简单请求，浏览器先发 OPTIONS——没有这步整个管理面在浏览器里是死的
    // （curl 直测不走预检，所以接口层一直是好的）
    if method == hyper::Method::OPTIONS {
        return Ok(text_response(StatusCode::NO_CONTENT, String::new()));
    }

    // 48 号：运行配置管理面（写文件通道——扩展进程的 watcher 2s 内消费；
    // 生效与否看 applied.json，绝不拿保存冒充生效）。管理边界 = 仅本机回环
    // （监听 127.0.0.1 + Host 校验，28 号同款边界，未引入账号体系）。
    if path == "/api/runtime-config" || path.starts_with("/api/plugins/") {
        return Ok(manage_response(method, path, req).await);
    }

    let q = match Query::open(&db) {
        Ok(q) => q,
        Err(e) => return Ok(text_response(StatusCode::INTERNAL_SERVER_ERROR, format!("打开库失败: {e}\n"))),
    };

    let (status, body) = match (method.as_str(), path.as_str()) {
        ("GET", "/api/calls") => {
            let (limit, before) = parse_pagination(&query);
            // 47 号：服务端筛选（统计页「查看调用」下钻；与计数同一 WHERE）
            let filter = parse_call_filter(&query);
            let rows = if let Some(b) = before {
                q.list_calls_before_filtered(b, limit, &filter).unwrap_or_default()
            } else {
                q.list_calls_filtered(limit, &filter).unwrap_or_default()
            };
            (StatusCode::OK, serde_json::to_string(&rows).unwrap_or_default())
        }
        ("GET", "/api/calls-count") => {
            let filter = parse_call_filter(&query);
            let n = q.count_calls(&filter).unwrap_or(0);
            (StatusCode::OK, json!({ "count": n }).to_string())
        }
        ("GET", p) if p.starts_with("/api/calls/") => {
            let id: i64 = match p.trim_start_matches("/api/calls/").parse() {
                Ok(v) => v,
                Err(_) => return Ok(text_response(StatusCode::BAD_REQUEST, "id 非法\n".to_string())),
            };
            match q.get_call(id) {
                Ok(Some(d)) => (StatusCode::OK, serde_json::to_string(&d).unwrap_or_default()),
                Ok(None) => return Ok(text_response(StatusCode::NOT_FOUND, "无此调用\n".to_string())),
                Err(e) => return Ok(text_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{e}\n"))),
            }
        }
        ("GET", p) if p.starts_with("/api/blob/") => {
            let r = p.trim_start_matches("/api/blob/");
            // 防穿越：SHA-256 hex 只有 [0-9a-f]
            if r.len() != 64 || !r.chars().all(|c| c.is_ascii_hexdigit()) {
                return Ok(text_response(StatusCode::BAD_REQUEST, "ref 非法\n".to_string()));
            }
            match q.read_blob(r) {
                Some(b) => (StatusCode::OK, b),
                None => return Ok(text_response(StatusCode::NOT_FOUND, "无此 blob\n".to_string())),
            }
        }
        ("GET", "/api/stats") => {
            // 44 号：bucket 与范围解耦。[from_ms, to_ms) 半开；
            // 缺省范围按 bucket：hour=今天、day=本月、week/month=本年（北京时间日历）
            let get = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(k));
            let bucket = get("bucket=").unwrap_or("day").to_string();
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let default_range = stats_default_range(&bucket, now_ms);
            let (default_from, default_to) = match default_range {
                Some(v) => v,
                None => {
                    return Ok(text_response(
                        StatusCode::BAD_REQUEST,
                        format!("bucket 非法：{bucket}（hour/day/week/month）\n"),
                    ))
                }
            };
            let parse_ms = |v: &str| -> Result<i64, String> {
                v.parse::<i64>().map_err(|_| format!("非数字：{v}"))
            };
            let from_ms = match get("from_ms=").map(|v| parse_ms(v)) {
                Some(Ok(v)) => v,
                Some(Err(e)) => {
                    return Ok(text_response(StatusCode::BAD_REQUEST, format!("from_ms {e}\n")))
                }
                None => default_from,
            };
            let to_ms = match get("to_ms=").map(|v| parse_ms(v)) {
                Some(Ok(v)) => v,
                Some(Err(e)) => {
                    return Ok(text_response(StatusCode::BAD_REQUEST, format!("to_ms {e}\n")))
                }
                None => default_to,
            };
            if from_ms >= to_ms {
                return Ok(text_response(
                    StatusCode::BAD_REQUEST,
                    "from_ms 必须小于 to_ms（[from, to) 半开区间）\n".to_string(),
                ));
            }
            match q.stats_range_dim(&bucket, from_ms, to_ms, get("dim=").unwrap_or("provider")) {
                Ok(rs) => (StatusCode::OK, serde_json::to_string(&rs).unwrap_or_default()),
                Err(e) => (
                    StatusCode::BAD_REQUEST,
                    serde_json::to_string(&format!("{{\"error\":\"{e}\"}}")).unwrap_or_default(),
                ),
            }
        }
        ("GET", "/api/model-summary") => {
            // 47 号 B：模型汇总表 + §四命中率口径（同一范围）
            let get = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(k));
            let from = get("from_ms=").and_then(|v| v.parse::<i64>().ok());
            let to = get("to_ms=").and_then(|v| v.parse::<i64>().ok());
            let rows = q.summary_by_model(from, to).unwrap_or_default();
            let (hit_num, hit_denom) = q.cache_hit_range(from, to).unwrap_or((0, 0));
            (
                StatusCode::OK,
                json!({ "rows": rows, "cache_hit": { "num": hit_num, "denom": hit_denom } })
                    .to_string(),
            )
        }
        ("GET", "/api/summary") => {
            // 44 号追加：可选 from_ms/to_ms（缺省 = 全部累计）
            let get = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(k));
            let from = get("from_ms=").and_then(|v| v.parse::<i64>().ok());
            let to = get("to_ms=").and_then(|v| v.parse::<i64>().ok());
            let rows = q.summary_range(from, to).unwrap_or_default();
            (StatusCode::OK, serde_json::to_string(&rows).unwrap_or_default())
        }
        ("GET", "/") => (
            StatusCode::OK,
            json!({
                "name": "llm-inspector",
                "endpoints": ["/api/calls", "/api/calls/<id>", "/api/blob/<sha256>", "/api/summary", "/api/events"]
            })
            .to_string(),
        ),
        _ => (StatusCode::NOT_FOUND, format!("无此路由: {method} {path}\n")),
    };
    let _ = &req.into_body().frame().await; // 消费 body
    Ok(text_response(status, body))
}

/// 47 号：/api/calls 与 /api/calls-count 共用的过滤参数。
fn parse_call_filter(q: &str) -> llm_inspector_trace_store::CallFilter {
    let get = |k: &str| {
        q.split('&').find_map(|kv| kv.strip_prefix(k)).and_then(|v| {
            percent_decode(v)
        })
    };
    llm_inspector_trace_store::CallFilter {
        from_ms: get("from_ms=").and_then(|v| v.parse().ok()),
        to_ms: get("to_ms=").and_then(|v| v.parse().ok()),
        model: get("model=").filter(|v| !v.is_empty()),
    }
}

/// 极简 percent-decode（模型名可能含中文「未记录模型」经 encodeURIComponent）。
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn parse_pagination(q: &str) -> (i64, Option<i64>) {
    let mut limit = 30i64;
    let mut before = None;
    for kv in q.split('&') {
        let (k, v) = kv.split_once('=').unwrap_or(("", ""));
        match k {
            "limit" => limit = v.parse().unwrap_or(30).clamp(1, 200),
            "before" => before = v.parse().ok(),
            _ => {}
        }
    }
    (limit, before)
}

fn text_response(
    status: StatusCode,
    body: String,
) -> Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>> {
    let mut rb = Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8");
    for (k, v) in CORS {
        rb = rb.header(k, v);
    }
    rb
        .body(
            http_body_util::Full::new(bytes::Bytes::from(body))
                .map_err(|_| unreachable!())
                .boxed(),
        )
        .expect("静态响应不会失败")
}

/// SSE：1s 轮询新 calls（跨进程唯一可靠方式；WAL 读开销极低）。
fn sse_response(
    db: std::path::PathBuf,
) -> Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>> {
    use http_body_util::StreamBody;
    use hyper::body::Frame;

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<bytes::Bytes>, hyper::Error>>(16);
    tokio::spawn(async move {
        let q = match Query::open(&db) {
            Ok(q) => q,
            Err(_) => return,
        };
        let mut cursor = q.max_call_id().unwrap_or(0);
        // 54 号：已推的 Pending 行名单——变 Complete 后再推一次（前端按 id 替换）
        let mut watching: Vec<i64> = Vec::new();
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let Ok(max) = q.max_call_id() else { continue };
            if max > cursor {
                // 取 (cursor, max] 升序
                let rows = q.list_calls_before(max + 1, max - cursor).unwrap_or_default();
                let mut rows = rows;
                rows.reverse();
                for r in rows {
                    cursor = cursor.max(r.id);
                    if r.completeness == "Pending" {
                        watching.push(r.id); // 进行中的行：等它结案再推补全
                    }
                    let payload = serde_json::to_string(&r).unwrap_or_default();
                    let frame = Frame::data(bytes::Bytes::from(format!("event: call\ndata: {payload}\n\n")));
                    if tx.send(Ok(frame)).await.is_err() {
                        return; // 客户端断开
                    }
                }
                cursor = max;
            }
            // 补全推送：watching 里已结案的行重推（同一 event 名——前端按 id 覆盖）
            if !watching.is_empty() {
                if let Ok(settled) = q.get_calls_by_ids(&watching) {
                    watching.retain(|id| !settled.iter().any(|r| r.id == *id));
                    for r in settled {
                        let payload = serde_json::to_string(&r).unwrap_or_default();
                        let frame = Frame::data(bytes::Bytes::from(format!("event: call\ndata: {payload}\n\n")));
                        if tx.send(Ok(frame)).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    });

    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let mut rb = Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache");
    for (k, v) in CORS {
        rb = rb.header(k, v);
    }
    rb
        .body(StreamBody::new(stream).boxed())
        .expect("静态响应不会失败")
}

/// 44 号：bucket 的默认范围（北京时间日历：hour=今天、day=本月、week/month=本年）。
/// 返回 None = bucket 非法。civil 数学无 chrono（北京时间 UTC+8 无夏令时）。
fn stats_default_range(bucket: &str, now_ms: i64) -> Option<(i64, i64)> {
    fn civil_from_days(z: i64) -> (i64, u32, u32) {
        let z = z + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        (if m <= 2 { y + 1 } else { y }, m, d)
    }
    fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
        let doy = (153 * mp + 2) / 5 + d as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }
    const OFF: i64 = 8 * 3600 * 1000;
    let local = now_ms + OFF;
    let days = local.div_euclid(86_400_000);
    let (y, m, _d) = civil_from_days(days);
    let day_start = |yy: i64, mm: u32, dd: u32| days_from_civil(yy, mm, dd) * 86_400_000 - OFF;
    match bucket {
        "hour" => Some((day_start(y, m, _d), day_start(y, m, _d) + 86_400_000)), // 今天
        "day" => {
            let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            Some((day_start(y, m, 1), day_start(ny, nm, 1))) // 本月
        }
        "week" | "month" => Some((day_start(y, 1, 1), day_start(y + 1, 1, 1))), // 本年
        _ => None,
    }
}

// ――― 48 号：运行配置管理面（文件通道 + applied 回执核对） ―――

async fn manage_response(
    method: hyper::Method,
    path: String,
    req: Request<Incoming>,
) -> BoxedResp {
    let base = base();
    match (&method, path.as_str()) {
        (m, "/api/runtime-config") if *m == hyper::Method::GET => {
            let saved = llm_inspector_runtime_config::load(
                &llm_inspector_runtime_config::config_path(&base),
            );
            let applied: Option<serde_json::Value> =
                std::fs::read_to_string(
                    llm_inspector_runtime_config::applied_path(&base),
                )
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok());
            let saved_json = match saved {
                Ok(Some(c)) => serde_json::to_value(&c).unwrap_or(serde_json::Value::Null),
                Ok(None) => serde_json::Value::Null,
                Err(e) => {
                    return text_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("{{\"error\":\"保存的配置解析失败: {e}\"}}"),
                    )
                }
            };
            text_response(
                StatusCode::OK,
                json!({ "saved": saved_json, "applied": applied }).to_string(),
            )
        }
        (m, "/api/runtime-config") if *m == hyper::Method::PUT => {
            let Ok(body) = req.collect().await.map(|b| b.to_bytes()) else {
                return text_response(StatusCode::BAD_REQUEST, "{\"error\":\"body 读取失败\"}".into());
            };
            match save_runtime_config(&base, &body) {
                Ok(version) => text_response(
                    StatusCode::OK,
                    json!({ "ok": true, "version": version }).to_string(),
                ),
                Err(e) => text_response(StatusCode::BAD_REQUEST, json!({ "error": e }).to_string()),
            }
        }
        (m, p) if *m == hyper::Method::POST && p.starts_with("/api/plugins/") => {
            // POST /api/plugins/<id>/reload —— bump reload_token（watcher 强制换引擎）
            let id = p
                .trim_start_matches("/api/plugins/")
                .trim_end_matches("/reload");
            let decoded = percent_decode(id).unwrap_or_else(|| id.to_string());
            if decoded.is_empty() {
                return text_response(StatusCode::BAD_REQUEST, "{\"error\":\"缺插件 id\"}".into());
            }
            match bump_plugin_token(&base, &decoded) {
                Ok(version) => text_response(
                    StatusCode::OK,
                    json!({ "ok": true, "version": version }).to_string(),
                ),
                Err(e) => text_response(StatusCode::NOT_FOUND, json!({ "error": e }).to_string()),
            }
        }
        _ => text_response(
            StatusCode::METHOD_NOT_ALLOWED,
            format!("{{\"error\":\"无此管理路由: {method} {path}\"}}"),
        ),
    }
}

/// 校验 + 保存（version 自动 +1；原子写）。
fn save_runtime_config(
    base: &std::path::Path,
    body: &bytes::Bytes,
) -> Result<u64, String> {
    let mut cfg: llm_inspector_runtime_config::RuntimeConfig =
        serde_json::from_slice(body).map_err(|e| format!("JSON 非法: {e}"))?;
    let path = llm_inspector_runtime_config::config_path(base);
    let current = llm_inspector_runtime_config::load(&path)
        .map_err(|e| format!("现存配置解析失败: {e}"))?;
    cfg.version = current.map(|c| c.version + 1).unwrap_or(1);
    // 校验：unknown 三档；filters 字符串数组（空 = 不接管新连接，语义明确允许）
    if !matches!(cfg.unknown.as_str(), "sample" | "full" | "off") {
        return Err(format!("unknown 非法: {}（sample/full/off）", cfg.unknown));
    }
    // 53 号：规则编译校验（坏正则 → 400 带具体规则值；旧字符串按子串转义）
    llm_inspector_runtime_config::compile_rules(&cfg.filters)
        .map_err(|e| format!("监听规则非法: {e}"))?;
    if cfg.filters.is_empty() {
        // 空列表 = 不接管任何新连接（语义明确允许——与红线只在启动期冲突时拒绝不同，
        // 运行期清空是用户显式选择"暂停接管"）
    }
    for p in &cfg.plugins {
        if p.id.trim().is_empty() {
            return Err("插件偏好缺 id".into());
        }
    }
    let json = serde_json::to_string_pretty(&cfg).map_err(|e| format!("序列化失败: {e}"))?;
    llm_inspector_runtime_config::atomic_write(&path, &json)
        .map_err(|e| format!("写盘失败: {e}"))?;
    Ok(cfg.version)
}

/// 指定插件 reload_token +1（显式重载令牌；watcher 同源也强制换引擎）。
fn bump_plugin_token(base: &std::path::Path, id: &str) -> Result<u64, String> {
    let path = llm_inspector_runtime_config::config_path(base);
    let mut cfg = llm_inspector_runtime_config::load(&path)
        .map_err(|e| format!("配置读取失败: {e}"))?
        .ok_or_else(|| "尚无保存的运行配置".to_string())?;
    let pref = cfg
        .plugins
        .iter_mut()
        .find(|p| p.id == id)
        .ok_or_else(|| format!("配置里没有插件 {id}（先保存启用状态）"))?;
    pref.reload_token += 1;
    cfg.version += 1;
    let json = serde_json::to_string_pretty(&cfg).map_err(|e| format!("序列化失败: {e}"))?;
    llm_inspector_runtime_config::atomic_write(&path, &json)
        .map_err(|e| format!("写盘失败: {e}"))?;
    Ok(cfg.version)
}
