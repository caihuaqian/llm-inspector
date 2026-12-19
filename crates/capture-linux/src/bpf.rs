//! eBPF 加载/挂载/规则热更（aya 用户态）。
//!
//! 三个钩子（85 号 P1 第二版：connect 时刻目的地改写）：
//! - `lis_connect4/6`（cgroup connect）：选中进程的**出站** connect 目的地
//!   改写为 FAKE 网段（监听 socket 不经过——服务角色不受影响）
//! - `lis_sock_ops`（sockops TCP_CONNECT_CB）：SYN 发出前发布
//!   本地端口 → 原目的地
//! - INTERCEPT_CONF：comm/pid 规则（watcher 热更）

use std::path::Path;

use anyhow::{Context, Result};
use aya::maps::HashMap;
use aya::programs::{CgroupAttachMode, SockOps, cgroup_sock_addr::CgroupSockAddr};
use aya::{Btf, Ebpf, EbpfLoader};

/// 旧内核 memcg 前的 memlock 限制（照抄参考实现；新内核无害）。
pub(crate) fn bump_memlock_rlimit() {
    let rlim = libc::rlimit {
        rlim_cur: libc::RLIM_INFINITY,
        rlim_max: libc::RLIM_INFINITY,
    };
    let ret = unsafe { libc::setrlimit(libc::RLIMIT_MEMLOCK, &rlim) };
    if ret != 0 {
        tracing::info!("memlock rlimit 提升失败（新内核走 memcg，通常无碍）");
    }
}

pub(crate) fn load(bpf_obj: &Path, device_index: u32) -> Result<Ebpf> {
    let _ = device_index; // v2 不再注入 INTERFACE_ID（无 bound_dev_if 改写）
    bump_memlock_rlimit();

    let obj = std::fs::read(bpf_obj)
        .with_context(|| format!("读取 BPF 目标文件失败: {}", bpf_obj.display()))?;
    let mut ebpf = EbpfLoader::new()
        .btf(Btf::from_sys_fs().ok().as_ref())
        .load(&obj)
        .context("加载 eBPF 程序失败（verifier 拒绝或内核不支持）")?;

    // 91 §2.4.1 四步时序：这里只 load（verify + JIT）；attach 拆成
    // attach_proc_events / attach_intercept，顺序由 lib.rs 编排——
    // seed_self_tgid → tracepoint → 首扫填表 → connect 钩子
    for name in [
        "lis_connect4",
        "lis_connect6",
        "lis_sock_ops",
        "lis_sched_exec",
        "lis_sched_exit",
    ] {
        load_named(&mut ebpf, name)?;
    }
    Ok(ebpf)
}

fn load_named(ebpf: &mut Ebpf, name: &str) -> Result<()> {
    let prog = ebpf
        .program_mut(name)
        .with_context(|| format!("BPF 目标里找不到 {name} 程序"))?;
    match prog {
        aya::programs::Program::CgroupSockAddr(p) => p.load(),
        aya::programs::Program::SockOps(p) => p.load(),
        aya::programs::Program::TracePoint(p) => p.load(),
        other => return Err(anyhow::anyhow!("{name} 程序类型非预期: {other:?}")),
    }
    .with_context(|| format!("加载 {name} 失败"))
}

/// 挂进程生命周期 tracepoint（91 §2.4.1 第②步：先于 connect 钩子——RingBuf
/// 从此刻起兜住一切新进程事件；全局 attach 为业界标准，内核无 cgroup 域
/// tracepoint，容器隔离由用户态 netns 校验把关）。
pub(crate) fn attach_proc_events(ebpf: &mut Ebpf) -> Result<()> {
    use aya::programs::TracePoint;
    for (name, event) in [
        ("lis_sched_exec", "sched_process_exec"),
        ("lis_sched_exit", "sched_process_exit"),
    ] {
        let prog: &mut TracePoint = ebpf
            .program_mut(name)
            .with_context(|| format!("BPF 目标里找不到 {name} 程序"))?
            .try_into()?;
        prog.attach("sched", event)
            .with_context(|| format!("挂载 tracepoint sched/{event} 失败"))?;
    }
    Ok(())
}

/// 挂拦截钩子（91 §2.4.1 第④步：connect 改写 + sockops 发布——此前
/// SELECTED_TGIDS 已由首扫填好，start() 返回即无盲窗）。
pub(crate) fn attach_intercept(ebpf: &mut Ebpf) -> Result<()> {
    let cgroup = std::fs::File::open("/sys/fs/cgroup/").context("打开根 cgroup 失败")?;
    for name in ["lis_connect4", "lis_connect6"] {
        let prog: &mut CgroupSockAddr = ebpf
            .program_mut(name)
            .with_context(|| format!("BPF 目标里找不到 {name} 程序"))?
            .try_into()?;
        prog.attach(&cgroup, CgroupAttachMode::Single)
            .with_context(|| format!("挂载 {name} 失败"))?;
    }
    let ops: &mut SockOps = ebpf
        .program_mut("lis_sock_ops")
        .context("BPF 目标里找不到 lis_sock_ops 程序")?
        .try_into()?;
    ops.attach(&cgroup, CgroupAttachMode::Single)
        .context("挂载 lis_sock_ops 失败")?;
    Ok(())
}

/// 选中进程（TGID）集合的 eBPF map 句柄（watcher 每秒刷新）。
pub(crate) type TgidMap = HashMap<aya::maps::MapData, u32, u32>;

/// 从 Ebpf 摘出 SELECTED_TGIDS 的 owned 句柄。
pub(crate) fn take_tgid_map(ebpf: &mut Ebpf) -> Result<TgidMap> {
    let handle = ebpf
        .take_map("SELECTED_TGIDS")
        .context("找不到 SELECTED_TGIDS map")?;
    HashMap::try_from(handle).context("SELECTED_TGIDS 类型转换失败")
}

/// 原目的地发布表（sockops 写；消费者在 SYN 到达时读+删）。
pub(crate) type OrigByPort = HashMap<aya::maps::MapData, u32, DstWrap>;

/// DstEntry 的 Pod newtype（同 ActionWrapper 的上游约束）。
#[derive(Copy, Clone)]
#[repr(transparent)]
pub(crate) struct DstWrap(pub capture_linux_ebpf_common::DstEntry);

unsafe impl aya::Pod for DstWrap {}

/// 从 Ebpf 摘出 ORIG_BY_PORT 的 owned 句柄。
pub(crate) fn take_orig_by_port(ebpf: &mut Ebpf) -> Result<OrigByPort> {
    let handle = ebpf
        .take_map("ORIG_BY_PORT")
        .context("找不到 ORIG_BY_PORT map")?;
    HashMap::try_from(handle).context("ORIG_BY_PORT 类型转换失败")
}

/// 89 §五：eBPF 侧自身 TGID 硬排除——启动即写入 SELF_TGIDS（用户态
/// matching_tgids 的排除是第一重；此处是第二重，规则扫中自己也不自环）。
pub(crate) fn seed_self_tgid(ebpf: &mut Ebpf) -> Result<()> {
    let handle = ebpf
        .take_map("SELF_TGIDS")
        .context("找不到 SELF_TGIDS map")?;
    let mut map: HashMap<aya::maps::MapData, u32, u32> =
        HashMap::try_from(handle).context("SELF_TGIDS 类型转换失败")?;
    map.insert(std::process::id(), 1, 0)
        .context("写入自身 TGID 豁免失败")?;
    Ok(())
}

/// 91 号：进程生命周期事件流的用户态读端（AsyncFd 消费用，见 proc_events.rs）。
pub(crate) type ProcEventBuf = aya::maps::RingBuf<aya::maps::MapData>;

/// 从 Ebpf 摘出 PROC_EVENTS 的 owned 句柄。
pub(crate) fn take_proc_events(ebpf: &mut Ebpf) -> Result<ProcEventBuf> {
    let handle = ebpf
        .take_map("PROC_EVENTS")
        .context("找不到 PROC_EVENTS map")?;
    aya::maps::RingBuf::try_from(handle).context("PROC_EVENTS 类型转换失败")
}
