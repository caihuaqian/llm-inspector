//! 53 号：监听规则模型——程序名唯一 / 路径正则 / PID 三模式 + 排除位。
//!
//! 求值语义移植自 Swift InterceptConf（15 号落地时的实现，53 号收进 Rust 单引擎）：
//! - 空规则 = 全拒（安全红线：无过滤 capture 拒绝启动/不接管）
//! - 首条规则定基调：排除规则打头 = 默认纳（`!x` 起手表示"除了 x 都要"）
//! - include 命中 → 结果 OR 进 true；exclude 命中 → 结果 AND 出 false
//!
//! 旧格式兼容：裸字符串 = 路径子串（regex::escape 后按 path 模式编译——
//! 行为零变化）。存量配置加载时自动迁移，落盘即新格式。

use regex::Regex;

/// 规则模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleMode {
    /// 可执行文件 basename 完全相等（"程序名唯一匹配"——短名如 at 的安全表达）
    Name,
    /// 完整可执行路径正则匹配（search 语义；字面量 = 原子串行为）。
    /// **只读 exe 源**（89 号：绝不混入 cmdline——配 `claude` 时
    /// `vim claude.md` 的 cmdline 含词也不得被劫持）
    Path,
    /// 完整启动命令行正则（89 号 Linux 双模式之二：`/proc/<pid>/cmdline`
    /// 的 `\0` 分隔 argv 以单空格连接，即 `ps -ef` 最后一列）。
    /// 解释器脚本（python/node/uv…）的推荐形态
    Cmdline,
    /// PID 精确
    Pid,
}

/// 单条结构化规则。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FilterRule {
    pub mode: RuleMode,
    pub value: String,
    #[serde(default)]
    pub exclude: bool,
}

/// JSON 兼容形态：旧裸字符串或新结构化对象（untagged 按形判别）。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum FilterSpec {
    /// 旧格式：路径子串（迁移为 path 模式 + regex 转义）
    Str(String),
    Rule(FilterRule),
}

/// 编译后的规则（regex 只编译一次，每流匹配微秒级）。
/// Clone 供跨线程共享（Linux consumer 归属时快照当前规则集）。
#[derive(Clone)]
pub struct CompiledRule {
    pub mode: RuleMode,
    pub value: String,
    pub exclude: bool,
    /// name 模式：待相等的 basename；pid 模式：解析后的 pid
    literal: Option<String>,
    pid: Option<u32>,
    re: Option<Regex>,
}

/// 编译一批规则（坏正则 → Err 带规则值，serve 侧转 400）。
pub fn compile_rules(specs: &[FilterSpec]) -> Result<Vec<CompiledRule>, String> {
    specs
        .iter()
        .map(|s| match s {
            FilterSpec::Str(v) => compile_one(&FilterRule {
                mode: RuleMode::Path,
                value: regex::escape(v),
                exclude: false,
            }),
            FilterSpec::Rule(r) => compile_one(r),
        })
        .collect()
}

fn compile_one(r: &FilterRule) -> Result<CompiledRule, String> {
    if r.value.trim().is_empty() {
        return Err(format!("规则值为空: {r:?}"));
    }
    let mut c = CompiledRule {
        mode: r.mode,
        value: r.value.clone(),
        exclude: r.exclude,
        literal: None,
        pid: None,
        re: None,
    };
    match r.mode {
        RuleMode::Name => c.literal = Some(r.value.clone()),
        RuleMode::Pid => {
            c.pid = Some(
                r.value
                    .parse()
                    .map_err(|_| format!("PID 规则值不是数字: {:?}", r.value))?,
            );
        }
        RuleMode::Path => {
            c.re = Some(
                Regex::new(&r.value)
                    .map_err(|e| format!("路径正则非法（{}）: {:?}", e, r.value))?,
            );
        }
        RuleMode::Cmdline => {
            c.re = Some(
                Regex::new(&r.value)
                    .map_err(|e| format!("命令行正则非法（{}）: {:?}", e, r.value))?,
            );
        }
    }
    Ok(c)
}

/// 进程时刻的匹配输入（89 号：**一个模式只匹配一个明确数据源**）。
/// - `exe`：`/proc/<pid>/exe` 解引用路径（macOS = audit_token 可执行路径）
/// - `cmdline`：argv 以单空格连接（内核线程/不可得 = `None`，不参与匹配）
#[derive(Debug, Clone, Copy)]
pub struct ProcInput<'a> {
    pub pid: u32,
    pub exe: Option<&'a str>,
    pub cmdline: Option<&'a str>,
}

/// 判定一条流是否接管（macOS NE 每流调用；`rules_claim_proc` 的 exe 单源退化形态）。
/// path：可执行文件完整路径；pid：发起进程号。
pub fn rules_claim(rules: &[CompiledRule], pid: u32, path: &str) -> bool {
    rules_claim_proc(
        rules,
        ProcInput {
            pid,
            exe: Some(path),
            cmdline: None,
        },
    )
}

/// 判定一个进程是否选中（Linux /proc 扫描与归属复用）。
/// 与 `rules_claim` 共用同一份按序求值循环（53 号语义：空 = 全拒（红线）；
/// 首条定基调；include `||=`，exclude `&&= !hit`）——杜绝两平台语义分叉。
pub fn rules_claim_proc(rules: &[CompiledRule], input: ProcInput<'_>) -> bool {
    if rules.is_empty() {
        return false; // 空规则 = 全拒（红线）
    }
    // 首条规则定基调：排除打头 = 默认纳
    let mut intercept = rules[0].exclude;
    for r in rules {
        let hit = rule_matches(r, &input);
        if r.exclude {
            intercept = intercept && !hit;
        } else {
            intercept = intercept || hit;
        }
    }
    intercept
}

fn rule_matches(r: &CompiledRule, input: &ProcInput<'_>) -> bool {
    match r.mode {
        RuleMode::Name => input
            .exe
            .and_then(basename)
            .zip(r.literal.as_deref())
            .map(|(b, lit)| name_matches(b, lit))
            .unwrap_or(false),
        RuleMode::Pid => r.pid == Some(input.pid),
        RuleMode::Path => input
            .exe
            .map(|p| r.re.as_ref().map(|re| re.is_match(p)).unwrap_or(false))
            .unwrap_or(false),
        RuleMode::Cmdline => input
            .cmdline
            .map(|c| r.re.as_ref().map(|re| re.is_match(c)).unwrap_or(false))
            .unwrap_or(false),
    }
}

fn basename(path: &str) -> Option<&str> {
    #[cfg(windows)]
    {
        path.rsplit(['/', '\\']).next().filter(|s| !s.is_empty())
    }
    #[cfg(not(windows))]
    {
        path.rsplit('/').next().filter(|s| !s.is_empty())
    }
}

fn name_matches(base: &str, lit: &str) -> bool {
    #[cfg(windows)]
    {
        if base.eq_ignore_ascii_case(lit) {
            return true;
        }
        // Windows 用户常直接输入 `msedge` / `codex`（省略 `.exe`），自动兼容
        if base.len() > 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
            return base[..base.len() - 4].eq_ignore_ascii_case(lit);
        }
        false
    }
    #[cfg(not(windows))]
    {
        base == lit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: &str = "/Users/caihq/GitRepo/artifacttrace/target/release/at";
    const WECHAT: &str = "/Applications/WeChat.app/Contents/MacOS/WeChat";

    fn rule(mode: RuleMode, value: &str) -> FilterSpec {
        FilterSpec::Rule(FilterRule {
            mode,
            value: value.into(),
            exclude: false,
        })
    }

    /// 空规则全拒（红线）。
    #[test]
    fn empty_rejects_all() {
        assert!(!rules_claim(&compile_rules(&[]).unwrap(), 1, AT));
    }

    /// name 模式唯一匹配：at 命中、atfsd/WeChat 不误伤。
    #[test]
    fn name_exact_match() {
        let rs = compile_rules(&[rule(RuleMode::Name, "at")]).unwrap();
        assert!(rules_claim(&rs, 1, AT));
        assert!(!rules_claim(
            &rs,
            1,
            "/Applications/ATFS.app/Contents/Resources/atfsd"
        ));
        assert!(!rules_claim(&rs, 1, WECHAT));
        assert!(!rules_claim(&rs, 1, "/Users/caihq/atworkspace/x/node"));
    }

    /// 旧格式（裸字符串 = 路径子串）迁移后行为不变——含正则元字符的字面量。
    #[test]
    fn legacy_string_is_escaped_substring() {
        let rs = compile_rules(&[FilterSpec::Str("artifacttrace".into())]).unwrap();
        assert!(rules_claim(&rs, 1, AT));
        assert!(!rules_claim(&rs, 1, WECHAT));
        // 元字符按字面量处理（点号被转义，不当"任意字符"通配）
        let dot = compile_rules(&[FilterSpec::Str("at.erve".into())]).unwrap();
        assert!(
            !rules_claim(&dot, 1, AT),
            "at.erve 字面量子串不命中（点号被转义）"
        );
    }

    /// path 正则：前缀锚定 + 字符类。
    #[test]
    fn path_regex_modes() {
        let rs = compile_rules(&[rule(RuleMode::Path, "^/Users/caihq/GitRepo/")]).unwrap();
        assert!(rules_claim(&rs, 1, AT));
        assert!(!rules_claim(&rs, 1, WECHAT));
        let alt = compile_rules(&[rule(RuleMode::Path, "(Edge|Chrome)$")]).unwrap();
        assert!(rules_claim(
            &alt,
            1,
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"
        ));
        assert!(!rules_claim(&alt, 1, AT));
    }

    /// pid 精确 + 排除语义（首规则定基调 / exclude AND 出）。
    #[test]
    fn pid_and_exclude() {
        let rs = compile_rules(&[FilterSpec::Rule(FilterRule {
            mode: RuleMode::Pid,
            value: "42".into(),
            exclude: false,
        })])
        .unwrap();
        assert!(rules_claim(&rs, 42, AT));
        assert!(!rules_claim(&rs, 43, AT));

        // 排除打头 = 默认纳，再排除 slack
        // 注意：name 模式大小写敏感（basename "Slack" ≠ "slack"——文档化语义）
        let rs = compile_rules(&[FilterSpec::Rule(FilterRule {
            mode: RuleMode::Name,
            value: "Slack".into(),
            exclude: true,
        })])
        .unwrap();
        assert!(rules_claim(&rs, 1, AT), "默认纳：非 Slack 都要");
        assert!(!rules_claim(
            &rs,
            1,
            "/Applications/Slack.app/Contents/MacOS/Slack"
        ));

        // include + exclude 组合：要 codex 但不要某 pid
        let rs = compile_rules(&[
            rule(RuleMode::Name, "codex"),
            FilterSpec::Rule(FilterRule {
                mode: RuleMode::Pid,
                value: "999".into(),
                exclude: true,
            }),
        ])
        .unwrap();
        assert!(rules_claim(&rs, 100, "/usr/local/bin/codex"));
        assert!(!rules_claim(&rs, 999, "/usr/local/bin/codex"));
    }

    /// 坏正则在编译期报错（serve 转 400；扩展侧维持上一版）。
    #[test]
    fn bad_regex_rejected_at_compile() {
        assert!(compile_rules(&[rule(RuleMode::Path, "([unclosed")]).is_err());
        assert!(compile_rules(&[rule(RuleMode::Pid, "abc")]).is_err());
        assert!(compile_rules(&[rule(RuleMode::Name, "  ")]).is_err());
    }

    /// JSON 兼容形态往返：旧字符串与新对象混存。
    #[test]
    fn untagged_json_roundtrip() {
        let v: Vec<FilterSpec> = serde_json::from_str(
            r#"["agy",{"mode":"name","value":"at"},{"mode":"pid","value":"42","exclude":true}]"#,
        )
        .unwrap();
        let rs = compile_rules(&v).unwrap();
        assert_eq!(rs.len(), 3);
        assert!(rules_claim(&rs, 1, "/Users/caihq/.local/bin/agy"));
        let out = serde_json::to_string(&v).unwrap();
        assert!(out.contains("\"agy\"") && out.contains("\"mode\":\"name\""));
    }

    // ――― 89 号：Cmdline 独立模式与单源纪律 ―――

    fn claim_proc(rs: &[CompiledRule], pid: u32, exe: Option<&str>, cmdline: Option<&str>) -> bool {
        rules_claim_proc(rs, ProcInput { pid, exe, cmdline })
    }

    /// Cmdline 只读 cmdline 源（解释器脚本场景：exe 是 python，命中靠 argv）。
    #[test]
    fn cmdline_mode_matches_joined_argv() {
        let rs = compile_rules(&[rule(RuleMode::Cmdline, r"agent/run\.py")]).unwrap();
        assert!(claim_proc(
            &rs,
            1,
            None,
            Some("python /opt/agent/run.py --port 8000")
        ));
        assert!(claim_proc(
            &rs,
            1,
            Some("/usr/bin/python3.12"),
            Some("python /opt/agent/run.py")
        ));
        assert!(
            !claim_proc(&rs, 1, Some("/opt/agent/run.py"), None),
            "cmdline 缺失不命中"
        );
        // 尾锚在「尾随空格已剥」的连接串上成立
        let uv = compile_rules(&[rule(RuleMode::Cmdline, r"app:main$")]).unwrap();
        assert!(claim_proc(&uv, 1, None, Some("uvicorn app:main")));
    }

    /// Path 只读 exe 源——89 号否决双源混装的决定性用例：
    /// 配 `claude` 后 `vim claude.md` / `grep claude a.log` 不得被劫持。
    #[test]
    fn path_mode_never_reads_cmdline() {
        let rs = compile_rules(&[rule(RuleMode::Path, "claude")]).unwrap();
        assert!(claim_proc(
            &rs,
            1,
            Some("/root/.nvm/versions/node/v22/bin/claude"),
            Some("claude")
        ));
        assert!(!claim_proc(
            &rs,
            1,
            Some("/usr/bin/vim"),
            Some("vim claude.md")
        ));
        assert!(!claim_proc(
            &rs,
            1,
            Some("/usr/bin/grep"),
            Some("grep claude a.log")
        ));
        assert!(!claim_proc(&rs, 1, None, Some("claude")), "exe 缺失不命中");
    }

    /// 空 cmdline（内核线程）不被 `.*` 误中（None 不参与匹配）。
    #[test]
    fn missing_cmdline_immune_to_wildcard() {
        let rs = compile_rules(&[rule(RuleMode::Cmdline, ".*")]).unwrap();
        assert!(!claim_proc(&rs, 1, Some("/usr/bin/python"), None));
        let any_path = compile_rules(&[rule(RuleMode::Path, ".*")]).unwrap();
        assert!(!claim_proc(&any_path, 1, None, Some("python app.py")));
    }

    /// 流时刻 = 进程时刻的单源退化（防两入口再分叉的锁死测试）。
    #[test]
    fn claim_equals_proc_single_source() {
        let rs = compile_rules(&[
            rule(RuleMode::Name, "codex"),
            FilterSpec::Rule(FilterRule {
                mode: RuleMode::Pid,
                value: "999".into(),
                exclude: true,
            }),
        ])
        .unwrap();
        for (pid, path) in [
            (1u32, "/usr/local/bin/codex"),
            (999, "/usr/local/bin/codex"),
            (2, "/usr/bin/other"),
        ] {
            assert_eq!(
                rules_claim(&rs, pid, path),
                claim_proc(&rs, pid, Some(path), None)
            );
        }
    }

    /// cmdline 正则编译校验与错误信息。
    #[test]
    fn bad_cmdline_regex_rejected() {
        assert!(compile_rules(&[rule(RuleMode::Cmdline, "([unclosed")]).is_err());
    }
}
