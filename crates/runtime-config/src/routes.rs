//! 107 号：全局声明式协议路由表（`~/.llm-inspector/routes.json`）。
//!
//! 一条 URL 进来是什么协议，只由这张表决定：自上而下、首条命中为准。官方端点、
//! `/count_tokens` 这类辅助接口的排除、JS 方言绑定哪条 URL，全都写在这里，用户看得见、
//! 改得动、关得掉；管线代码里不留任何写死的 URL 分支。
//!
//! 与 `runtime-config.json` 分开存：那份每 2 秒被系统扩展读一次，只放进程过滤；
//! 改协议路由不惊动系统扩展。
//!
//! 铁律：表里只放确定性规则。`auto` 按请求体猜出来的结果绝不回写进来。

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutesConfig {
    pub version: u64,
    /// 已经自动播种过默认路由的方言（文件名）。记下来是为了用户删掉或改过某条方言路由后，
    /// 重启不会被重新塞回去
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seeded_dialects: Vec<String>,
    pub routes: Vec<RouteRule>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteRule {
    pub id: String,
    /// 全系统唯一的路由与方言启停开关
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub r#match: RouteMatch,
    pub target: RouteTarget,
    /// 只给方言路由用：会话键怎么取（`"query:<参数名>"` 或 `"flow"`，缺省 `"flow"`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_key: Option<String>,
    /// 只给方言路由用：落库时记的来源（如站点域名）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// 只给方言路由用：落库时记的提供方名（缺省 `dialect:<id>`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

/// 匹配条件。空的条件等于不限；写了的条件都要满足。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteMatch {
    /// 忽略大小写，去掉默认端口（:443 / :80）后精确相等
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    /// 忽略大小写
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<String>,
    /// 去掉查询串和末尾的 `/` 后精确相等
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 去掉查询串后以前缀开头
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<String>,
    /// 去掉查询串和末尾的 `/` 后任一结尾
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_suffix: Vec<String>,
    /// 去掉查询串后任一包含
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_contains: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StandardProtocol {
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    #[serde(rename = "openai-chat")]
    OpenAiChat,
    #[serde(rename = "gemini")]
    Gemini,
}

impl StandardProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            StandardProtocol::AnthropicMessages => "anthropic-messages",
            StandardProtocol::OpenAiResponses => "openai-responses",
            StandardProtocol::OpenAiChat => "openai-chat",
            StandardProtocol::Gemini => "gemini",
        }
    }
}

/// 命中之后怎么处理。
///
/// 落盘形态：`"ignore"` / `"auto"` / `"dialect:<文件名>"` / 单个标准协议名 /
/// 标准协议名数组（按请求体在这些协议里挑）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteTarget {
    Ignore,
    Auto,
    /// `dialects/<id>.js`（文件名，不含扩展名）
    Dialect(String),
    Single(StandardProtocol),
    Candidates(Vec<StandardProtocol>),
}

impl Serialize for RouteTarget {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            RouteTarget::Ignore => s.serialize_str("ignore"),
            RouteTarget::Auto => s.serialize_str("auto"),
            RouteTarget::Dialect(id) => s.serialize_str(&format!("dialect:{id}")),
            RouteTarget::Single(p) => s.serialize_str(p.as_str()),
            RouteTarget::Candidates(list) => list
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for RouteTarget {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let v = serde_json::Value::deserialize(d)?;
        let one = |s: &str| match s {
            "ignore" => Ok(RouteTarget::Ignore),
            "auto" => Ok(RouteTarget::Auto),
            other => match other.strip_prefix("dialect:") {
                Some(id) if !id.is_empty() => Ok(RouteTarget::Dialect(id.to_string())),
                Some(_) => Err("dialect: 后面缺方言文件名".to_string()),
                None => protocol(s).map(RouteTarget::Single).ok_or_else(|| {
                    format!("不认识的目标 {s:?}（ignore / auto / dialect:<文件名> / 标准协议名）")
                }),
            },
        };
        match &v {
            serde_json::Value::String(s) => one(s).map_err(D::Error::custom),
            serde_json::Value::Array(items) if !items.is_empty() => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .and_then(protocol)
                        .ok_or_else(|| format!("协议数组里只能放标准协议名：{item}"))
                })
                .collect::<Result<Vec<_>, _>>()
                .map(RouteTarget::Candidates)
                .map_err(D::Error::custom),
            _ => Err(D::Error::custom(
                "target 只能是字符串或非空的标准协议名数组",
            )),
        }
    }
}

fn protocol(name: &str) -> Option<StandardProtocol> {
    [
        StandardProtocol::AnthropicMessages,
        StandardProtocol::OpenAiResponses,
        StandardProtocol::OpenAiChat,
        StandardProtocol::Gemini,
    ]
    .into_iter()
    .find(|p| p.as_str() == name)
}

fn default_true() -> bool {
    true
}

impl RouteTarget {
    /// 这条路由可能落到哪些标准协议（方言与忽略不算）
    pub fn protocols(&self) -> Vec<StandardProtocol> {
        match self {
            RouteTarget::Single(p) => vec![*p],
            RouteTarget::Candidates(list) => list.clone(),
            RouteTarget::Auto => vec![
                StandardProtocol::AnthropicMessages,
                StandardProtocol::OpenAiResponses,
                StandardProtocol::OpenAiChat,
                StandardProtocol::Gemini,
            ],
            _ => Vec::new(),
        }
    }
}

impl RouteMatch {
    /// 这条规则是否命中。`path` 可以带查询串。
    pub fn matches(&self, host: &str, method: &str, path: &str) -> bool {
        let host = host
            .strip_suffix(":443")
            .or(host.strip_suffix(":80"))
            .unwrap_or(host);
        let path = path.split('?').next().unwrap_or(path);
        let trimmed = if path.len() > 1 {
            path.strip_suffix('/').unwrap_or(path)
        } else {
            path
        };
        let any_ci = |want: &[String], got: &str| {
            want.is_empty() || want.iter().any(|w| w.eq_ignore_ascii_case(got))
        };
        any_ci(&self.hosts, host)
            && any_ci(&self.methods, method)
            && self
                .path
                .as_deref()
                .is_none_or(|p| trimmed == p.trim_end_matches('/'))
            && self
                .path_prefix
                .as_deref()
                .is_none_or(|p| path.starts_with(p))
            && (self.path_suffix.is_empty()
                || self.path_suffix.iter().any(|s| trimmed.ends_with(s)))
            && (self.path_contains.is_empty()
                || self.path_contains.iter().any(|c| path.contains(c)))
    }
}

impl RoutesConfig {
    /// 自上而下、首条命中为准（跳过停用的规则）
    pub fn resolve(&self, method: &str, host: &str, path: &str) -> Option<(usize, &RouteRule)> {
        self.routes
            .iter()
            .enumerate()
            .find(|(_, r)| r.enabled && r.r#match.matches(host, method, path))
    }

    /// 启用中的方言路由，按方言文件名归并：`(文件名, [(规则下标, 规则)])`
    pub fn dialect_routes(&self) -> Vec<(String, Vec<(usize, &RouteRule)>)> {
        let mut out: Vec<(String, Vec<(usize, &RouteRule)>)> = Vec::new();
        for (i, rule) in self.routes.iter().enumerate() {
            if !rule.enabled {
                continue;
            }
            let RouteTarget::Dialect(id) = &rule.target else {
                continue;
            };
            match out.iter_mut().find(|(d, _)| d == id) {
                Some((_, list)) => list.push((i, rule)),
                None => out.push((id.clone(), vec![(i, rule)])),
            }
        }
        out
    }

    /// 自检：id 非空且不重复；方言专属字段只出现在方言路由上
    pub fn validate(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for r in &self.routes {
            if r.id.trim().is_empty() {
                return Err("规则缺 id".into());
            }
            if !seen.insert(r.id.as_str()) {
                return Err(format!("规则 id 重复：{}", r.id));
            }
            let dialect_only = [
                ("conversation_key", &r.conversation_key),
                ("source", &r.source),
                ("provider", &r.provider),
            ];
            for (field, value) in dialect_only {
                if value.is_some() && !matches!(r.target, RouteTarget::Dialect(_)) {
                    return Err(format!("规则 {}：{field} 只给方言路由用", r.id));
                }
            }
            if let RouteTarget::Candidates(list) = &r.target
                && list.is_empty()
            {
                return Err(format!("规则 {}：协议数组不能为空", r.id));
            }
        }
        Ok(())
    }

    /// 开箱默认规则（也用于「恢复默认规则」）
    pub fn builtin_default() -> Self {
        let rule = |id: &str, m: RouteMatch, target: RouteTarget| RouteRule {
            id: id.into(),
            enabled: true,
            note: None,
            r#match: m,
            target,
            conversation_key: None,
            source: None,
            provider: None,
        };
        let hosts = |h: &[&str]| h.iter().map(|s| s.to_string()).collect();
        RoutesConfig {
            version: 1,
            seeded_dialects: Vec::new(),
            routes: vec![
                rule(
                    "builtin-ignore-aux",
                    // 不限方法：取消是 POST，数 token 多是 POST，fetchConfig 是 GET
                    RouteMatch {
                        path_suffix: [
                            "/count_tokens",
                            "/input_tokens",
                            "/cancel",
                            ":countTokens",
                            ":fetchConfig",
                        ]
                        .iter()
                        .map(|s| s.to_string())
                        .collect(),
                        ..Default::default()
                    },
                    RouteTarget::Ignore,
                ),
                rule(
                    "builtin-anthropic-official",
                    RouteMatch {
                        hosts: hosts(&["api.anthropic.com"]),
                        methods: hosts(&["POST"]),
                        path: Some("/v1/messages".into()),
                        ..Default::default()
                    },
                    RouteTarget::Single(StandardProtocol::AnthropicMessages),
                ),
                rule(
                    "builtin-openai-responses-official",
                    RouteMatch {
                        hosts: hosts(&["api.openai.com"]),
                        methods: hosts(&["POST", "GET"]),
                        path: Some("/v1/responses".into()),
                        ..Default::default()
                    },
                    RouteTarget::Single(StandardProtocol::OpenAiResponses),
                ),
                rule(
                    "builtin-chatgpt-codex-responses",
                    RouteMatch {
                        hosts: hosts(&["chatgpt.com"]),
                        methods: hosts(&["POST", "GET"]),
                        path_suffix: vec!["/codex/responses".into()],
                        ..Default::default()
                    },
                    RouteTarget::Single(StandardProtocol::OpenAiResponses),
                ),
                rule(
                    "builtin-openai-chat-official",
                    RouteMatch {
                        hosts: hosts(&["api.openai.com"]),
                        methods: hosts(&["POST"]),
                        path: Some("/v1/chat/completions".into()),
                        ..Default::default()
                    },
                    RouteTarget::Single(StandardProtocol::OpenAiChat),
                ),
                rule(
                    "builtin-google-gemini-official",
                    RouteMatch {
                        hosts: hosts(&[
                            "generativelanguage.googleapis.com",
                            "aiplatform.googleapis.com",
                            "cloudcode-pa.googleapis.com",
                            "daily-cloudcode-pa.googleapis.com",
                        ]),
                        methods: hosts(&["POST", "GET"]),
                        path_contains: [":generateContent", ":streamGenerateContent"]
                            .iter()
                            .map(|s| s.to_string())
                            .collect(),
                        ..Default::default()
                    },
                    RouteTarget::Single(StandardProtocol::Gemini),
                ),
                rule(
                    "builtin-openai-responses-ws",
                    RouteMatch {
                        methods: hosts(&["GET"]),
                        path_suffix: vec!["/v1/responses".into(), "/codex/responses".into()],
                        ..Default::default()
                    },
                    RouteTarget::Single(StandardProtocol::OpenAiResponses),
                ),
                rule(
                    "builtin-stateless-auto",
                    RouteMatch {
                        methods: hosts(&["POST"]),
                        ..Default::default()
                    },
                    RouteTarget::Auto,
                ),
            ],
        }
    }
}

pub fn routes_path(data_dir: &Path) -> PathBuf {
    data_dir.join("routes.json")
}

pub fn routes_applied_path(data_dir: &Path) -> PathBuf {
    data_dir.join("routes.applied.json")
}

/// 「重新加载 JS」的计数（每个方言一个）。与路由表分开放：它是运行状态，不是配置
pub fn routes_reload_path(data_dir: &Path) -> PathBuf {
    data_dir.join("routes.reload.json")
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReloadTokens {
    #[serde(default)]
    pub tokens: std::collections::BTreeMap<String, u64>,
}

/// 宿主应用路由表后的回执：生效的是哪一版，以及 `dialects/` 下每个脚本此刻的状态
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RoutesApplied {
    pub version: u64,
    pub applied_at: u64,
    pub dialects: Vec<AppliedDialect>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppliedDialect {
    /// 文件名（不含扩展名）
    pub id: String,
    /// 引用它的规则 id（停用的也在内）
    pub bound_routes: Vec<String>,
    /// 有启用的路由、引擎也起来了
    pub loaded: bool,
    pub error: Option<String>,
}

/// 读路由表。缺失 → None；坏 JSON → Err（调用方如实告警、维持上一版）
pub fn load_routes(path: &Path) -> Result<Option<RoutesConfig>> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(None);
    };
    let cfg: RoutesConfig =
        serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("routes.json 解析失败：{e}"))?;
    cfg.validate()
        .map_err(|e| anyhow::anyhow!("routes.json 不合法：{e}"))?;
    Ok(Some(cfg))
}

/// 文件不在就按默认规则生成；在的话原样读回（用户改过什么就是什么）
pub fn ensure_routes(data_dir: &Path) -> Result<RoutesConfig> {
    let path = routes_path(data_dir);
    if let Some(cfg) = load_routes(&path)? {
        return Ok(cfg);
    }
    let cfg = RoutesConfig::builtin_default();
    super::atomic_write(&path, &serde_json::to_string_pretty(&cfg)?)?;
    Ok(cfg)
}

/// 给还没绑定路由的方言脚本播种默认路由。
///
/// `sources`：`(文件名, 脚本头上的 // @default-route: JSON 片段)`。只处理带片段、
/// 且文件名不在 `seeded_dialects` 里的脚本；已经有路由指向它的不重复加。
/// 返回有没有改动。
pub fn seed_dialect_routes(
    cfg: &mut RoutesConfig,
    sources: &[(String, Option<serde_json::Value>)],
) -> bool {
    let mut changed = false;
    for (id, fragment) in sources {
        let Some(fragment) = fragment else {
            continue;
        };
        let taken = cfg
            .routes
            .iter()
            .any(|r| r.target == RouteTarget::Dialect(id.clone()));
        if taken || cfg.seeded_dialects.iter().any(|s| s == id) {
            continue;
        }
        match fragment_to_rule(id, fragment.clone(), format!("{id}-default")) {
            Ok(rule) => {
                // 插在 catch-all 的 auto 规则之前；找不到就追加
                let at = cfg
                    .routes
                    .iter()
                    .position(|r| r.target == RouteTarget::Auto)
                    .unwrap_or(cfg.routes.len());
                cfg.routes.insert(at, rule);
                cfg.seeded_dialects.push(id.clone());
                changed = true;
            }
            // 片段不合法：跳过这个脚本（回执里它会显示为"未绑定路由"）
            Err(_e) => {}
        }
    }
    changed
}

/// 125 号：导入方言插件包时注册默认路由。
/// 若表里已有指向该方言的路由（同名升级），保留用户自定义域名/启停不变，返回 Ok(false)；
/// 否则插在 `auto` 规则之前，返回 Ok(true)。
pub fn upsert_dialect_route(
    cfg: &mut RoutesConfig,
    id: &str,
    fragment: serde_json::Value,
) -> Result<bool, String> {
    let rule = fragment_to_rule(id, fragment, format!("dialect-{id}"))?;
    let target = RouteTarget::Dialect(id.to_string());
    if cfg.routes.iter().any(|r| r.target == target) {
        if !cfg.seeded_dialects.iter().any(|s| s == id) {
            cfg.seeded_dialects.push(id.to_string());
        }
        return Ok(false);
    }
    let at = cfg
        .routes
        .iter()
        .position(|r| r.target == RouteTarget::Auto)
        .unwrap_or(cfg.routes.len());
    cfg.routes.insert(at, rule);
    if !cfg.seeded_dialects.iter().any(|s| s == id) {
        cfg.seeded_dialects.push(id.to_string());
    }
    cfg.validate()?;
    Ok(true)
}

/// 125 号：卸载方言时移除全部指向该方言的路由，并清理 seeded_dialects 标记。
pub fn remove_dialect_routes(cfg: &mut RoutesConfig, id: &str) -> bool {
    let target = RouteTarget::Dialect(id.to_string());
    let before_r = cfg.routes.len();
    let before_s = cfg.seeded_dialects.len();
    cfg.routes.retain(|r| r.target != target);
    cfg.seeded_dialects.retain(|s| s != id);
    cfg.routes.len() != before_r || cfg.seeded_dialects.len() != before_s
}

/// `// @default-route: {...}` 或 `manifest.route` 片段 → 规则。
/// 目标固定为这个方言，id 缺省由调用方给。
fn fragment_to_rule(
    id: &str,
    fragment: serde_json::Value,
    default_rule_id: String,
) -> Result<RouteRule, String> {
    let mut obj = fragment;
    if !obj.is_object() {
        return Err("不是 JSON 对象".into());
    }
    let obj = obj.as_object_mut().unwrap();
    obj.insert("target".into(), serde_json::json!(format!("dialect:{id}")));
    obj.entry("id")
        .or_insert_with(|| serde_json::Value::String(default_rule_id));
    let rule: RouteRule = serde_json::from_value(serde_json::Value::Object(std::mem::take(obj)))
        .map_err(|e| e.to_string())?;
    Ok(rule)
}
