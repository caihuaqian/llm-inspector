//! 进程解析（91 号：事件驱动 + 周期对账共用同一入口 `eval_one_proc`）。
//!
//! **统一求值路径**（91 §2.1 铁律）：无论来源是 RingBuf 的 EXEC 事件还是
//! 5s 差集对账，判定一个进程是否选中都走本文件的 `eval_one_proc`——
//! 读 `/proc/<pid>/exe`（剥 `" (deleted)"`）+ `/proc/<pid>/cmdline`
//! （argv 单空格连接）→ `runtime-config::rules_claim_proc`（89 号双模式：
//! path 只读 exe / cmdline 只读命令行）。**绝不使用 `bprm->filename`**
//! （execve 原始入参，未解符号链接，语义不符）。
//!
//! **同 netns 校验**（91 §2.3）：tracepoint 是内核全局钩子，容器内同名进程
//! 也会触发事件；但容器内没有宿主机的 lis0——TGID 入表会导致容器连接黑洞。
//! 读 `/proc/<pid>/ns/net` 的 inode 与自身比对，不一致直接跳过。
//!
//! **自身硬排除**（89 §五）：双重硬排的用户态一侧（eBPF SELF_TGIDS 是另一重）。

use llm_inspector_runtime_config::{CompiledRule, ProcInput, rules_claim_proc};

/// 判定单个进程是否命中规则（事件路径与对账路径的唯一入口）。
/// 自身 TGID 与异 netns 进程恒为 false。
pub(crate) fn eval_one_proc(pid: u32, rules: &[CompiledRule]) -> bool {
    if pid == std::process::id() || !same_netns(pid) {
        return false;
    }
    let (exe, cmdline) = proc_sources(pid);
    rules_claim_proc(
        rules,
        ProcInput {
            pid,
            exe: exe.as_deref(),
            cmdline: cmdline.as_deref(),
        },
    )
}

/// 规则 → TGID 集合（周期对账用：全量扫描 + 逐进程 `eval_one_proc`）。
pub(crate) fn matching_tgids(rules: &[CompiledRule]) -> Vec<u32> {
    let self_pid = std::process::id();
    list_pids()
        .into_iter()
        .filter(|pid| *pid != self_pid)
        .filter(|pid| eval_one_proc(*pid, rules))
        .collect()
}

/// 归属（91 §2.4.2）：connect 时刻的 DstEntry.tgid → /proc/<tgid>/exe。
/// 进程已死或异 netns → None（best-effort，契约允许）。
pub(crate) fn proc_info(tgid: u32) -> Option<llm_inspector_tcp_reassembly::ProcessInfo> {
    let path = std::fs::read_link(format!("/proc/{tgid}/exe"))
        .ok()
        .map(|p| strip_deleted(&p.to_string_lossy()))
        .filter(|p| !p.is_empty())?;
    Some(llm_inspector_tcp_reassembly::ProcessInfo { pid: tgid, path })
}

/// 列出 /proc 下全部数字目录（pid）。
fn list_pids() -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_string_lossy().parse::<u32>().ok())
        .collect()
}

/// 单进程匹配源（best-effort：读失败 = 该源 None，不参与匹配）。
fn proc_sources(pid: u32) -> (Option<String>, Option<String>) {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|p| strip_deleted(&p.to_string_lossy()))
        .filter(|s| !s.is_empty());
    (exe, read_cmdline(pid))
}

/// 同 Network Namespace 校验（91 §2.3，防全局 tracepoint 误伤同机容器）。
fn same_netns(pid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    let ino = |p: &str| std::fs::metadata(p).ok().map(|m| m.ino());
    match (
        ino("/proc/self/ns/net"),
        ino(&format!("/proc/{pid}/ns/net")),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => false, // 对象已消失（进程退出）视为不可选
    }
}

/// 内核热更标记剥离（运行中替换二进制后 exe 链接目标带 `" (deleted)"` 后缀）。
fn strip_deleted(exe: &str) -> String {
    exe.strip_suffix(" (deleted)").unwrap_or(exe).to_string()
}

/// `/proc/<pid>/cmdline`：`\0` 分隔 argv → 单空格连接（剥尾随 NUL，
/// 保证 `app:main$` 这类尾锚可用）。空（内核线程）= None。
fn read_cmdline(pid: u32) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut out = String::new();
    for part in raw.split(|&b| b == 0) {
        if part.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&String::from_utf8_lossy(part));
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use llm_inspector_runtime_config::{FilterRule, FilterSpec, RuleMode, compile_rules};

    fn compiled(mode: RuleMode, value: &str) -> Vec<CompiledRule> {
        compile_rules(&[FilterSpec::Rule(FilterRule {
            mode,
            value: value.into(),
            exclude: false,
        })])
        .unwrap()
    }

    /// 89 §五 + 91：自身恒不可选（exe/cmdline 命中也不入表）。
    #[test]
    fn self_always_excluded() {
        let me = std::process::id();
        let my_exe = std::fs::read_link(format!("/proc/{me}/exe")).unwrap();
        let base = my_exe.file_name().unwrap().to_string_lossy().into_owned();
        let rs = compiled(RuleMode::Path, &format!("/{}$", regex::escape(&base)));
        assert!(!eval_one_proc(me, &rs), "事件路径：自身必须硬排除");
        assert!(!matching_tgids(&rs).contains(&me), "对账路径同样排除");
        let rs = compiled(RuleMode::Cmdline, &regex::escape(&base));
        assert!(!eval_one_proc(me, &rs));
    }

    /// 剥离内核热更后缀（exe 带 " (deleted)" 时规则仍可命中）。
    #[test]
    fn deleted_suffix_stripped() {
        assert_eq!(strip_deleted("/usr/bin/at (deleted)"), "/usr/bin/at");
        assert_eq!(strip_deleted("/usr/bin/at"), "/usr/bin/at");
    }

    /// cmdline 连接：NUL 分隔 → 单空格、无尾随空格（尾锚可用）。
    #[test]
    fn cmdline_joined_trimmed() {
        let cl = read_cmdline(std::process::id()).unwrap();
        assert!(!cl.ends_with(' '), "尾随空格必须剥掉：{cl:?}");
        assert!(
            cl.contains("capture-linux"),
            "自身 cmdline 应含测试名：{cl:?}"
        );
    }

    /// 同 netns 校验：自身必同；不存在的 pid 视为不可选。
    #[test]
    fn netns_gate() {
        assert!(same_netns(std::process::id()));
        assert!(!same_netns(4_000_000)); // 几乎不可能存在的 pid
    }

    /// 归属直取：tgid → /proc/exe（91 §2.4.2，替代 /proc/net/tcp 反查）。
    #[test]
    fn proc_info_reads_exe() {
        let me = std::process::id();
        let info = proc_info(me).unwrap();
        assert_eq!(info.pid, me);
        assert!(info.path.contains("capture-linux"), "{}", info.path);
        assert!(!info.path.contains("(deleted)"));
    }
}
