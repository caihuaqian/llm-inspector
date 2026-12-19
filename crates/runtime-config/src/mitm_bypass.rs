//! 123 号：TLS MITM 免解密绕过配置（`~/.llm-inspector/mitm-bypass.json`）。
//!
//! 与 `runtime-config.json`（系统扩展进程接管规则）和 `routes.json`（HTTP 层协议路由）
//! 物理隔离：本文件工作在 TLS 握手层（读完明文 ClientHello、发假证书前），修改本文件
//! 不会触发 macOS SystemExtension 重载。

use std::path::{Path, PathBuf};

use anyhow::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::atomic_write;

fn default_true() -> bool {
    true
}

/// 顶层配置（落盘形态 `mitm-bypass.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MitmBypassConfig {
    pub version: u64,
    /// 是否启用 TLS 握手证书拒签自动熔断旁路（默认开启）。
    #[serde(default = "default_true")]
    pub auto_bypass: bool,
    /// 静态免解密绕过规则（命中直接走 `blind_relay` 端到端裸透传）。
    #[serde(default)]
    pub rules: Vec<BypassRuleSpec>,
}

impl Default for MitmBypassConfig {
    fn default() -> Self {
        Self {
            version: 1,
            auto_bypass: true,
            rules: Vec::new(),
        }
    }
}

/// 单条静态绕过规则：支持极简主机模式字符串（如 `"*.tgalileo.com"`）或完整对象。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BypassRuleSpec {
    Host(String),
    Detailed(BypassRule),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BypassRule {
    pub host: String,
    /// 可选进程名子串过滤（大小写不敏感；缺省对所有被捕获进程生效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process: Option<String>,
    /// 可选端口限定（缺省匹配任意端口）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 运行态自动熔断条目快照（写入 `mitm-bypass.applied.json` 供 UI / CLI 观测）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoTrippedSnapshot {
    pub process: String,
    pub host: String,
    pub ch_fp: String,
    /// `"open"` | `"half_open"`
    pub state: String,
    pub reason: String,
    pub trips: u32,
    pub bypassed_flows: u64,
    pub expires_at_ms: u64,
}

/// 宿主生效回执与实时熔断状态（`mitm-bypass.applied.json`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MitmBypassApplied {
    pub version: u64,
    pub applied_at: u64,
    pub auto_bypass: bool,
    pub rules: Vec<BypassRuleSpec>,
    #[serde(default)]
    pub auto_tripped: Vec<AutoTrippedSnapshot>,
}

/// 清空自动熔断表信号（`mitm-bypass.clear.json`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MitmBypassClear {
    pub clear_token: u64,
}

#[derive(Debug, Clone)]
pub struct CompiledBypassRule {
    pub label: String,
    host_re: Regex,
    process_lower: Option<String>,
    port: Option<u16>,
}

impl CompiledBypassRule {
    pub fn matches(&self, process: Option<&str>, host: &str, port: u16) -> bool {
        if let Some(want_port) = self.port {
            if want_port != port {
                return false;
            }
        }
        if let Some(proc_sub) = &self.process_lower {
            let Some(actual) = process else {
                return false;
            };
            if !actual.to_ascii_lowercase().contains(proc_sub) {
                return false;
            }
        }
        let clean_host = normalize_host(host);
        self.host_re.is_match(&clean_host)
    }
}

/// 统一规范化主机名：去首尾空白、去 IPv6 方括号、去末尾 FQDN 点、转 ASCII 小写。
pub fn normalize_host(host: &str) -> String {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    unbracketed.trim_end_matches('.').to_ascii_lowercase()
}

/// 从主机模式串拆出可选 `:port`（兼容 `[::1]:8443` 与 `example.com:8443`，不误拆裸 IPv6 `::1`）。
fn split_host_and_port(raw: &str) -> Result<(&str, Option<u16>), String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("host 模式不能为空".into());
    }
    if let Some(rest) = s.strip_prefix('[') {
        let Some((ipv6, tail)) = rest.split_once(']') else {
            return Err(format!("IPv6 host 缺少右括号: {s}"));
        };
        if ipv6.is_empty() {
            return Err(format!("IPv6 host 为空: {s}"));
        }
        if tail.is_empty() {
            return Ok((ipv6, None));
        }
        let Some(p_str) = tail.strip_prefix(':') else {
            return Err(format!("IPv6 host 端口格式非法: {s}"));
        };
        let p = p_str
            .parse::<u16>()
            .map_err(|_| format!("端口非法: {s}"))?;
        return Ok((ipv6, Some(p)));
    }
    // 非方括号：仅在恰好含单个 `:` 时视为 `host:port`（多于一个 `:` 视为裸 IPv6 字面量）
    if s.matches(':').count() == 1 {
        if let Some((h, p_str)) = s.rsplit_once(':') {
            if h.is_empty() {
                return Err(format!("host 为空: {s}"));
            }
            let p = p_str
                .parse::<u16>()
                .map_err(|_| format!("端口非法: {s}"))?;
            return Ok((h, Some(p)));
        }
    }
    Ok((s, None))
}

fn compile_host_pattern(pattern: &str) -> Result<Regex, String> {
    let pat = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    if pat.is_empty() {
        return Err("host 模式不能为空".into());
    }
    if pat.contains('/') || pat.contains(char::is_whitespace) {
        return Err(format!(
            "TLS 绕过规则只匹配主机名/IP（不含路径或空白）: {pattern}"
        ));
    }
    let re_str = if pat == "*" {
        "^.*$".to_string()
    } else if let Some(rest) = pat.strip_prefix("*.") {
        if rest.is_empty() {
            return Err(format!("通配主机模式非法: {pattern}"));
        }
        format!("^(?:.+\\.)+{}$", glob_to_regex_fragment(rest))
    } else if let Some(rest) = pat.strip_prefix('.') {
        if rest.is_empty() {
            return Err(format!("前导点主机模式非法: {pattern}"));
        }
        format!("^(?:.+\\.)?{}$", glob_to_regex_fragment(rest))
    } else {
        format!("^{}$", glob_to_regex_fragment(&pat))
    };
    Regex::new(&re_str).map_err(|e| format!("编译主机模式 `{pattern}` 失败: {e}"))
}

fn glob_to_regex_fragment(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        if ch == '*' {
            out.push_str(".+");
        } else {
            for esc in regex::escape(&ch.to_string()).chars() {
                out.push(esc);
            }
        }
    }
    out
}

/// 编译并校验全部静态绕过规则（`enabled == false` 的规则校验语法后跳过不产生活性匹配项）。
pub fn compile_bypass_rules(specs: &[BypassRuleSpec]) -> Result<Vec<CompiledBypassRule>, String> {
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        match spec {
            BypassRuleSpec::Host(raw) => {
                let (h, p) = split_host_and_port(raw)?;
                let host_re = compile_host_pattern(h)?;
                out.push(CompiledBypassRule {
                    label: raw.trim().to_string(),
                    host_re,
                    process_lower: None,
                    port: p,
                });
            }
            BypassRuleSpec::Detailed(rule) => {
                let (h, inline_port) = split_host_and_port(&rule.host)?;
                let host_re = compile_host_pattern(h)?;
                if !rule.enabled {
                    continue;
                }
                let process_lower = rule
                    .process
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase);
                out.push(CompiledBypassRule {
                    label: rule.host.trim().to_string(),
                    host_re,
                    process_lower,
                    port: rule.port.or(inline_port),
                });
            }
        }
    }
    Ok(out)
}

/// 按顺序返回首条命中的规则标签。
pub fn matches_bypass<'a>(
    rules: &'a [CompiledBypassRule],
    process: Option<&str>,
    host: &str,
    port: u16,
) -> Option<&'a str> {
    rules
        .iter()
        .find(|r| r.matches(process, host, port))
        .map(|r| r.label.as_str())
}

pub fn mitm_bypass_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mitm-bypass.json")
}

pub fn mitm_bypass_applied_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mitm-bypass.applied.json")
}

pub fn mitm_bypass_clear_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mitm-bypass.clear.json")
}

pub fn load_mitm_bypass(path: &Path) -> Result<Option<MitmBypassConfig>> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Ok(None);
    };
    let cfg: MitmBypassConfig = serde_json::from_str(&text)?;
    compile_bypass_rules(&cfg.rules).map_err(|e| anyhow::anyhow!(e))?;
    Ok(Some(cfg))
}

pub fn ensure_mitm_bypass(data_dir: &Path) -> Result<MitmBypassConfig> {
    let path = mitm_bypass_path(data_dir);
    if let Some(cfg) = load_mitm_bypass(&path)? {
        return Ok(cfg);
    }
    let default = MitmBypassConfig::default();
    atomic_write(&path, &serde_json::to_string_pretty(&default)?)?;
    Ok(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_exact_dot_and_process_port_scoping() {
        let specs = vec![
            BypassRuleSpec::Host("exact.example.com".into()),
            BypassRuleSpec::Host("*.tgalileo.com".into()),
            BypassRuleSpec::Host(".icloud.com".into()),
            BypassRuleSpec::Host("*.cos.*.myqcloud.com".into()),
            BypassRuleSpec::Host("127.0.0.1:8443".into()),
            BypassRuleSpec::Detailed(BypassRule {
                host: "download.codebuddy.*".into(),
                process: Some("WorkBuddy".into()),
                port: Some(443),
                enabled: true,
                note: None,
            }),
            BypassRuleSpec::Detailed(BypassRule {
                host: "disabled.example.com".into(),
                process: None,
                port: None,
                enabled: false,
                note: None,
            }),
        ];
        let compiled = compile_bypass_rules(&specs).unwrap();

        // 精确
        assert!(matches_bypass(&compiled, None, "EXACT.example.com.", 443).is_some());
        assert!(matches_bypass(&compiled, None, "sub.exact.example.com", 443).is_none());

        // *.tgalileo.com：子域命中，裸域不命中
        assert!(matches_bypass(&compiled, None, "sg.tgalileo.com", 443).is_some());
        assert!(matches_bypass(&compiled, None, "a.b.tgalileo.com", 443).is_some());
        assert!(matches_bypass(&compiled, None, "tgalileo.com", 443).is_none());

        // .icloud.com：裸域与子域均命中
        assert!(matches_bypass(&compiled, None, "icloud.com", 443).is_some());
        assert!(matches_bypass(&compiled, None, "p01-keyvalueservice.icloud.com", 443).is_some());

        // 多段 glob
        assert!(
            matches_bypass(
                &compiled,
                None,
                "workbuddy-extensions-1258.cos.ap-guangzhou.myqcloud.com",
                443
            )
            .is_some()
        );

        // 内联端口
        assert!(matches_bypass(&compiled, None, "127.0.0.1", 8443).is_some());
        assert!(matches_bypass(&compiled, None, "127.0.0.1", 443).is_none());

        // 进程 + 端口限定
        assert!(
            matches_bypass(
                &compiled,
                Some("/Applications/WorkBuddy AI.app/Contents/MacOS/WorkBuddy AI"),
                "download.codebuddy.cn",
                443
            )
            .is_some()
        );
        assert!(matches_bypass(&compiled, Some("Google Chrome"), "download.codebuddy.cn", 443).is_none());
        assert!(matches_bypass(&compiled, None, "download.codebuddy.cn", 443).is_none());

        // disabled 跳过
        assert!(matches_bypass(&compiled, None, "disabled.example.com", 443).is_none());
    }

    #[test]
    fn rejects_url_path_in_host_pattern() {
        let bad = vec![BypassRuleSpec::Host("www.workbuddy.ai/v1/credits".into())];
        assert!(compile_bypass_rules(&bad).is_err());
    }
}
