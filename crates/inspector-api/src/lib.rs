//! 可嵌入的本地 HTTP/SSE 读面；桌面宿主与开发 CLI 共用同一实现。
//! 管理面（运行配置、协议路由表）在 [`admin`]。
mod admin;
mod ca_trust;
mod dialects;
mod ui;

use anyhow::Result;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use llm_inspector_trace_store::Query;
use serde_json::json;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

/// 可嵌入桌面宿主或开发 CLI 的 HTTP 服务；所有路径都来自显式上下文。
pub struct HttpServer {
    address: std::net::SocketAddr,
    stop: watch::Sender<bool>,
    task: JoinHandle<Result<()>>,
}

impl HttpServer {
    pub async fn start(data_dir: &Path, port: u16) -> Result<Self> {
        Query::open(&data_dir.join("traces.sqlite"))?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        let address = listener.local_addr()?;
        let data_dir = Arc::new(data_dir.to_path_buf());
        let (stop, mut stopped) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    _ = stopped.changed() => break,
                    accepted = listener.accept() => {
                        let (stream, _) = accepted?;
                        let base = Arc::clone(&data_dir);
                        connections.spawn(async move {
                            let service = service_fn(move |req| handle(req, Arc::clone(&base)));
                            let _ = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new())
                                .serve_connection_with_upgrades(TokioIo::new(stream), service).await;
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
            connections.shutdown().await;
            Ok(())
        });
        Ok(Self {
            address,
            stop,
            task,
        })
    }

    pub fn local_addr(&self) -> std::net::SocketAddr {
        self.address
    }

    pub fn is_running(&self) -> bool {
        !self.task.is_finished()
    }

    pub async fn wait(&mut self) -> Result<()> {
        (&mut self.task).await?
    }

    pub async fn shutdown(mut self) -> Result<()> {
        let _ = self.stop.send(true);
        self.wait().await
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) type BoxedResp =
    Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>>;

/// CORS：UI 来自 :5174(vite dev) 或 tauri://localhost——本机面放行。
/// methods/headers 供预检应答（PUT/POST + content-type 触发预检）。
const CORS: [(&str, &str); 4] = [
    ("access-control-allow-origin", "*"),
    ("cache-control", "no-cache"),
    ("access-control-allow-methods", "GET, PUT, POST, DELETE, OPTIONS"),
    ("access-control-allow-headers", "content-type"),
];

async fn handle(
    req: Request<Incoming>,
    base: Arc<PathBuf>,
) -> std::result::Result<BoxedResp, std::convert::Infallible> {
    use http_body_util::BodyExt;

    // 只信任本机回环来源（Host 校验——localhost 单用户工具的最小攻击面）
    let host_ok = req
        .headers()
        .get(hyper::header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(|h| h.starts_with("127.0.0.1") || h.starts_with("localhost"))
        .unwrap_or(false);
    if !host_ok {
        return Ok(text_response(
            StatusCode::FORBIDDEN,
            "仅限 localhost 访问\n".to_string(),
        ));
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or_default().to_string();
    let db = base.join("traces.sqlite");

    // 进程合并验收使用实际服务端 PID，不用 App 包名或父子关系猜测。
    if method == hyper::Method::GET && path == "/api/host-status" {
        return Ok(text_response(
            StatusCode::OK,
            json!({"pid":std::process::id(), "data_dir":base.as_path()}).to_string(),
        ));
    }

    // SSE：升级为长连接前先回普通响应的路由表
    if method == hyper::Method::GET && path == "/api/events" {
        return Ok(sse_response(db));
    }

    // 内嵌 Web 读面（85 号）：非 /api 的 GET 先查 ui/dist——"/" 出 index.html，
    // /assets/* 出哈希产物。同源托管，前端 api.ts 走相对路径。
    if method == hyper::Method::GET && !path.starts_with("/api") {
        if let Some((body, ct)) = ui::lookup(&path) {
            return Ok(ui_response(body, ct));
        }
    }

    // CORS 预检（48 号保存并应用的浏览器路径）：PUT + content-type:application/json
    // 属非简单请求，浏览器先发 OPTIONS——没有这步整个管理面在浏览器里是死的
    // （curl 直测不走预检，所以接口层一直是好的）
    if method == hyper::Method::OPTIONS {
        return Ok(text_response(StatusCode::NO_CONTENT, String::new()));
    }

    // 48 / 107 号：管理面——运行配置与协议路由表（写文件通道，宿主的 watcher 2s 内消费；
    // 生效与否看回执文件，绝不拿保存冒充生效）。管理边界 = 仅本机回环
    // （监听 127.0.0.1 + Host 校验，28 号同款边界，未引入账号体系）。
    if admin::is_manage_path(&path) {
        return Ok(admin::manage_response(method, path, req, base.as_path()).await);
    }

    // 147 号：PUT /api/analytics/annotations 持久化会话置顶与自定义标签到 ~/.llm-inspector/session-annotations.json
    if method == hyper::Method::PUT && path == "/api/analytics/annotations" {
        let bytes = match req.into_body().collect().await {
            Ok(c) => c.to_bytes(),
            Err(e) => {
                return Ok(text_response(
                    StatusCode::BAD_REQUEST,
                    format!("读请求体失败: {e}\n"),
                ));
            }
        };
        if bytes.len() > 2 * 1024 * 1024 {
            return Ok(text_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "annotations 超过 2MB 上限\n".into(),
            ));
        }
        let val: serde_json::Value = match serde_json::from_slice::<serde_json::Value>(&bytes) {
            Ok(v) if v.is_object() => v,
            _ => {
                return Ok(text_response(
                    StatusCode::BAD_REQUEST,
                    "JSON 必须为对象\n".into(),
                ));
            }
        };
        let target = base.join("session-annotations.json");
        let tmp = base.join("session-annotations.json.tmp");
        let pretty = serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".into());
        if let Err(e) = std::fs::write(&tmp, pretty.as_bytes()).and_then(|_| std::fs::rename(&tmp, &target)) {
            return Ok(text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("保存失败: {e}\n"),
            ));
        }
        return Ok(text_response(StatusCode::OK, json!({"ok": true}).to_string()));
    }

    // 145 号 L2：POST /api/analytics/slice-anatomy 需要读 JSON 请求体
    if method == hyper::Method::POST && path == "/api/analytics/slice-anatomy" {
        let q = match Query::open(&db) {
            Ok(q) => q,
            Err(e) => {
                return Ok(text_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("打开库失败: {e}\n"),
                ));
            }
        };
        let bytes = match req.into_body().collect().await {
            Ok(c) => c.to_bytes(),
            Err(e) => {
                return Ok(text_response(
                    StatusCode::BAD_REQUEST,
                    format!("读请求体失败: {e}\n"),
                ));
            }
        };
        let parsed: llm_inspector_trace_store::SliceAnatomyReq =
            match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(e) => {
                    return Ok(text_response(
                        StatusCode::BAD_REQUEST,
                        format!("JSON 非法: {e}\n"),
                    ));
                }
            };
        return match q.slice_anatomy(&parsed) {
            Ok(res) => Ok(text_response(
                StatusCode::OK,
                serde_json::to_string(&res).unwrap_or_default(),
            )),
            Err(e) => Ok(text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("{e}\n"),
            )),
        };
    }

    let q = match Query::open(&db) {
        Ok(q) => q,
        Err(e) => {
            return Ok(text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("打开库失败: {e}\n"),
            ));
        }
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
        ("GET", p) if p.starts_with("/api/call-content/") => {
            let id: i64 = match p.trim_start_matches("/api/call-content/").parse() {
                Ok(v) => v,
                Err(_) => return Ok(text_response(StatusCode::BAD_REQUEST, "id 非法\n".to_string())),
            };
            match q.get_call(id) {
                Ok(Some(d)) => {
                    let blobs_dir = db.parent().unwrap().join("blobs");
                    // delta 项（逗号拼 contentId → blob 展开）
                    let mut items = d.delta.as_deref().unwrap_or("")
                        .split(',')
                        .filter(|s| !s.is_empty())
                        .map(|cid| {
                            let typ = &cid[..3.min(cid.len())];
                            let content = std::fs::read_to_string(blobs_dir.join(cid))
                                .unwrap_or_else(|_| format!("[blob 读取失败: {}]", &cid[..20]));
                            json!({"id": cid, "type": typ, "content": content, "source": "delta"})
                        })
                        .collect::<Vec<_>>();
                    // 64 号：response blob 读时映射（不落库）→ "本轮回答"项
                    if let Some(ref_blob) = &d.response_blob_ref {
                        if let Ok(body) = std::fs::read_to_string(blobs_dir.join(ref_blob)) {
                            for it in llm_inspector_llm_protocol::canonical::map_response_in(
                                &d.provider,
                                &body,
                                &llm_inspector_llm_protocol::canonical::BlobsDir(Some(
                                    blobs_dir.clone(),
                                )),
                            ) {
                                items.push(json!({
                                    "id": it.id, "type": it.type_prefix,
                                    "content": it.content, "source": "response",
                                }));
                            }
                        }
                    }
                    // 65 号：prev 指针（前端增量回溯——可组合：取 row_id 再调本端点）
                    let prev = match q.chain_prev(id) {
                        Ok(Some(p)) => json!({
                            "row_id": p.row_id, "model": p.model,
                            "ts_ms": p.ts_ms, "item_count": p.item_count,
                            "input_tokens": p.input_tokens, "output_tokens": p.output_tokens,
                            "cache_read": p.cache_read,
                            "via": p.via,
                        }),
                        _ => serde_json::Value::Null,
                    };
                    (StatusCode::OK, json!({"id": id, "items": items, "prev": prev}).to_string())
                }
                Ok(None) => (StatusCode::NOT_FOUND, "无此调用\n".to_string()),
                Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}\n")),
            }
        }
        ("GET", "/api/flow-status") => {
            // 71 号：流观测（扩展 2s 写 flow-status.json，serve 只读转发）
            match std::fs::read_to_string(base.join("flow-status.json")) {
                Ok(body) => (StatusCode::OK, body),
                Err(_) => (
                    StatusCode::OK,
                    json!({"ts_ms": 0, "verdict": null, "open_flows": []}).to_string(),
                ),
            }
        }
        ("GET", "/api/generic-calls") => {
            // 69 号：未识别 LLM 调用（generic_calls 薄行）
            let limit = query.split('&').find_map(|kv| kv.strip_prefix("limit="))
                .and_then(|v| v.parse::<i64>().ok()).unwrap_or(100).min(500);
            let rows = q.list_generic_calls(limit).unwrap_or_default();
            (StatusCode::OK, serde_json::to_string(&rows).unwrap_or_default())
        }
        ("GET", "/api/unknown-samples") => {
            // 69 号：FULL 采样文件列表（按文件名时间戳倒序）
            let samples_dir = base.join("samples");
            let mut items: Vec<(String, i64)> = std::fs::read_dir(&samples_dir)
                .map(|rd| {
                    rd.filter_map(|e| e.ok())
                        .filter_map(|e| {
                            let name = e.file_name().into_string().ok()?;
                            let meta = e.metadata().ok()?;
                            Some((name, meta.len() as i64))
                        })
                        .collect()
                })
                .unwrap_or_default();
            items.sort_by(|a, b| b.0.cmp(&a.0)); // 文件名以 epoch ms 开头 = 时间序
            items.truncate(200);
            let rows: Vec<serde_json::Value> = items.into_iter().map(|(name, size)| {
                let parts: Vec<&str> = name.splitn(4, '-').collect();
                let (ts, flow, host) = (
                    parts.first().and_then(|s| s.parse::<i64>().ok()),
                    parts.get(1).and_then(|s| s.parse::<i64>().ok()),
                    parts.get(2).map(|s| s.to_string()),
                );
                json!({ "file": name, "ts_ms": ts, "flow": flow, "host": host, "size": size })
            }).collect();
            (StatusCode::OK, serde_json::to_string(&rows).unwrap_or_default())
        }
        ("GET", p) if p.starts_with("/api/sample-file/") => {
            // 69 号：采样文件内容（文件名白名单校验防穿越：
            // <epoch>-<flow>-<host>-<hash>.json，无斜杠无点跳）
            let name = p.trim_start_matches("/api/sample-file/");
            let ok = !name.is_empty()
                && name.len() < 200
                && !name.contains('/')
                && !name.contains("..")
                && name.ends_with(".json");
            if !ok {
                return Ok(text_response(StatusCode::BAD_REQUEST, "文件名非法\n".to_string()));
            }
            let path = base.join("samples").join(name);
            match std::fs::read_to_string(&path) {
                Ok(body) => (StatusCode::OK, body),
                Err(_) => (StatusCode::NOT_FOUND, "无此采样文件\n".to_string()),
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
        ("GET", "/api/analytics/nodes") => {
            let (limit, before) = parse_analytics_pagination(&query);
            let filter = parse_call_filter(&query);
            match q.analytics_nodes(limit, before, &filter) {
                Ok(rows) => (
                    StatusCode::OK,
                    serde_json::to_string(&rows).unwrap_or_default(),
                ),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e.to_string() }).to_string(),
                ),
            }
        }
        ("GET", "/api/analytics/annotations") => {
            let target = base.join("session-annotations.json");
            match std::fs::read_to_string(&target) {
                Ok(body) => (StatusCode::OK, body),
                Err(_) => (
                    StatusCode::OK,
                    json!({
                        "title_mode": "last",
                        "hide_single_turn": true,
                        "sessions": {}
                    })
                    .to_string(),
                ),
            }
        }
        ("GET", "/api/analytics/facets") => {
            let get = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(k));
            let from = get("from_ms=").and_then(|v| v.parse::<i64>().ok());
            let to = get("to_ms=").and_then(|v| v.parse::<i64>().ok());
            match q.analytics_facets(from, to) {
                Ok(facets) => (
                    StatusCode::OK,
                    serde_json::to_string(&facets).unwrap_or_default(),
                ),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e.to_string() }).to_string(),
                ),
            }
        }
        ("GET", p) if p.starts_with("/api/analytics/cache-diff/") => {
            let id: i64 = match p.trim_start_matches("/api/analytics/cache-diff/").parse() {
                Ok(v) => v,
                Err(_) => {
                    return Ok(text_response(
                        StatusCode::BAD_REQUEST,
                        "id 非法\n".to_string(),
                    ));
                }
            };
            let against = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("against="))
                .and_then(|v| v.parse::<i64>().ok());
            match q.cache_diff_against(id, against) {
                Ok(Some(diff)) => (
                    StatusCode::OK,
                    serde_json::to_string(&diff).unwrap_or_default(),
                ),
                Ok(None) => (StatusCode::NOT_FOUND, "无此调用\n".to_string()),
                Err(e) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e.to_string() }).to_string(),
                ),
            }
        }
        ("GET", p) if p.starts_with("/api/analytics/call-sequence/") => {
            let id: i64 = match p.trim_start_matches("/api/analytics/call-sequence/").parse() {
                Ok(v) => v,
                Err(_) => {
                    return Ok(text_response(
                        StatusCode::BAD_REQUEST,
                        "id 非法\n".to_string(),
                    ));
                }
            };
            match (q.get_call(id), q.materialize_request_blocks(id)) {
                (Ok(Some(d)), Ok(Some(req_blocks))) => {
                    let blobs_dir = db.parent().unwrap().join("blobs");
                    let mut resp_blocks = Vec::new();
                    if let Some(ref_blob) = &d.response_blob_ref {
                        if let Ok(body) = std::fs::read_to_string(blobs_dir.join(ref_blob)) {
                            for (idx, it) in llm_inspector_llm_protocol::canonical::map_response_in(
                                &d.provider,
                                &body,
                                &llm_inspector_llm_protocol::canonical::BlobsDir(Some(
                                    blobs_dir.clone(),
                                )),
                            )
                            .into_iter()
                            .enumerate()
                            {
                                let bytes = it.content.len() as u64;
                                resp_blocks.push(
                                    llm_inspector_trace_store::store::analytics::summarize_sequence_block(
                                        idx,
                                        &it.id,
                                        &it.content,
                                        bytes,
                                        "response",
                                    ),
                                );
                            }
                        }
                    }
                    (
                        StatusCode::OK,
                        json!({
                            "id": id,
                            "model": d.model,
                            "request_blocks": req_blocks,
                            "response_blocks": resp_blocks,
                        })
                        .to_string(),
                    )
                }
                (Ok(None), _) | (_, Ok(None)) => (StatusCode::NOT_FOUND, "无此调用\n".to_string()),
                (Err(e), _) | (_, Err(e)) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    json!({ "error": e.to_string() }).to_string(),
                ),
            }
        }
        ("GET", p) if p.starts_with("/api/content-blob/") => {
            let cid = p.trim_start_matches("/api/content-blob/");
            match q.read_content_blob(cid) {
                Some(b) => (StatusCode::OK, b),
                None => {
                    return Ok(text_response(
                        StatusCode::NOT_FOUND,
                        "无此内容块\n".to_string(),
                    ));
                }
            }
        }
        ("GET", "/api/summary") => {
            // 44 号追加：可选 from_ms/to_ms（缺省 = 全部累计）
            let get = |k: &str| query.split('&').find_map(|kv| kv.strip_prefix(k));
            let from = get("from_ms=").and_then(|v| v.parse::<i64>().ok());
            let to = get("to_ms=").and_then(|v| v.parse::<i64>().ok());
            let rows = q.summary_range(from, to).unwrap_or_default();
            (StatusCode::OK, serde_json::to_string(&rows).unwrap_or_default())
        }
        ("GET", "/api") => (
            StatusCode::OK,
            json!({
                "name": "llm-inspector",
                "endpoints": [
                    "/api/calls",
                    "/api/calls/<id>",
                    "/api/blob/<sha256>",
                    "/api/content-blob/<cid>",
                    "/api/summary",
                    "/api/events",
                    "/api/analytics/nodes",
                    "/api/analytics/facets",
                    "/api/analytics/slice-anatomy",
                    "/api/analytics/cache-diff/<id>",
                    "/api/analytics/call-sequence/<id>"
                ],
                "ui": ui::embedded()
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
        q.split('&')
            .find_map(|kv| kv.strip_prefix(k))
            .and_then(|v| percent_decode(v))
    };
    let get_list = |k: &str| -> Vec<String> {
        get(k)
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    llm_inspector_trace_store::CallFilter {
        from_ms: get("from_ms=").and_then(|v| v.parse().ok()),
        to_ms: get("to_ms=").and_then(|v| v.parse().ok()),
        from_id: get("from_id=").and_then(|v| v.parse().ok()),
        to_id: get("to_id=").and_then(|v| v.parse().ok()),
        pid: get("pid=").and_then(|v| v.parse().ok()),
        processes: get_list("processes="),
        model: get("model=").filter(|v| !v.is_empty()),
        q: get("q=").filter(|v| !v.is_empty()),
        models: get_list("models="),
        providers: get_list("providers="),
    }
}

/// 极简 percent-decode（模型名可能含中文「未记录模型」经 encodeURIComponent）。
pub(crate) fn percent_decode(s: &str) -> Option<String> {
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

fn parse_analytics_pagination(q: &str) -> (i64, Option<i64>) {
    let mut limit = 1000i64;
    let mut before = None;
    for kv in q.split('&') {
        let (k, v) = kv.split_once('=').unwrap_or(("", ""));
        match k {
            "limit" => limit = v.parse().unwrap_or(1000).clamp(1, 5000),
            "before" => before = v.parse().ok(),
            _ => {}
        }
    }
    (limit, before)
}

pub(crate) fn text_response(
    status: StatusCode,
    body: String,
) -> Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>> {
    let mut rb = Response::builder()
        .status(status)
        .header("content-type", "application/json; charset=utf-8");
    for (k, v) in CORS {
        rb = rb.header(k, v);
    }
    rb.body(
        http_body_util::Full::new(bytes::Bytes::from(body))
            .map_err(|_| unreachable!())
            .boxed(),
    )
    .expect("静态响应不会失败")
}

/// 内嵌 UI 静态响应：index.html 不缓存（换包即生效）；assets 是 vite 哈希名，可长缓存。
fn ui_response(
    body: &'static [u8],
    ct: &str,
) -> Response<http_body_util::combinators::BoxBody<bytes::Bytes, hyper::Error>> {
    let cache = if ct.starts_with("text/html") {
        "no-cache"
    } else {
        "public, max-age=86400"
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", ct)
        .header("cache-control", cache)
        .body(
            http_body_util::Full::new(bytes::Bytes::from_static(body))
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
            if tx.is_closed() {
                return;
            }
            let Ok(max) = q.max_call_id() else { continue };
            if max > cursor {
                // 取 (cursor, max] 升序
                let rows = q
                    .list_calls_before(max + 1, max - cursor)
                    .unwrap_or_default();
                let mut rows = rows;
                rows.reverse();
                for r in rows {
                    cursor = cursor.max(r.id);
                    if r.completeness == "Pending" {
                        watching.push(r.id); // 进行中的行：等它结案再推补全
                    }
                    let payload = serde_json::to_string(&r).unwrap_or_default();
                    let frame = Frame::data(bytes::Bytes::from(format!(
                        "event: call\ndata: {payload}\n\n"
                    )));
                    if tx.send(Ok(frame)).await.is_err() {
                        return; // 客户端断开
                    }
                }
                cursor = max;
            }
            // 补全推送：watching 里已结案的行重推（同一 event 名——前端按 id 覆盖）。
            // 67 号修复：只取 ≠Pending 的行——未结案的留在 watching 里继续等
            if !watching.is_empty() {
                if let Ok(settled) = q.get_settled_by_ids(&watching) {
                    watching.retain(|id| !settled.iter().any(|r| r.id == *id));
                    for r in settled {
                        let payload = serde_json::to_string(&r).unwrap_or_default();
                        let frame = Frame::data(bytes::Bytes::from(format!(
                            "event: call\ndata: {payload}\n\n"
                        )));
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
    rb.body(StreamBody::new(stream).boxed())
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
