//! LIS Linux 拦截钩子（85 号 P1 第二版：connect 时刻目的地改写）。
//!
//! ```text
//! connect4/6（仅出站 connect() 触发；监听 socket 永不经过 → 服务角色不受影响）：
//!   选中（comm/pid × INTERCEPT_CONF，SOCK_STREAM）
//!   → 原目的地存 ORIG_BY_SK[socket 指针]
//!   → 改写目的地为 FAKE（端口不动）
//!   → 静态路由 FAKE 网段 → lis0（零策略路由、零 mark）
//! sockops(TCP_CONNECT_CB=3，SYN 发出前、本地端口已定)：
//!   远端 == FAKE → ORIG_BY_PORT[本地端口] = ORIG_BY_SK.remove(socket)
//!   （只对被改写的连接发布——免疫端口/指针复用的脏数据）
//! 用户态栈：
//!   SYN（dst=FAKE）→ ORIG_BY_PORT[src 端口]（含 tgid）→ 真实目的地 + 归属
//!   → preconnect → accept 放行（81 号延迟 open）；查不到 → refuse（如实）
//!
//! 91 号新增（短命进程竞态根治，90/91 号）：
//!   tracepoint/sched/sched_process_exec → RingBuf{tgid, EXEC}（T=0，
//!     首条用户态指令前——连接必未发生）
//!   tracepoint/sched/sched_process_exit → RingBuf{tgid, EXIT}（仅进程真退出）
//!   用户态消费 → eval_one_proc（/proc 读 exe+cmdline 走 89 号双模式）
//!     → 命中 insert / 未命中 remove（exec 换程序要摘牌）
//! ```
//!
//! 教训（2026-12-13 第一版 sock_create 全绑）：把进程的全部 socket 绑到 TUN 会废掉
//! 它的监听角色——at 框架（18080 服务 + LLM 客户端合一）外部直接进不来。connect
//! 钩子天然只作用于出站，是"客户端流量捕获、服务面不动"的正确原语。

#![no_std]
#![no_main]

use aya_ebpf::macros::{cgroup_sock_addr, map, sock_ops, tracepoint};
use aya_ebpf::maps::{HashMap, RingBuf};
use aya_ebpf::programs::{SockAddrContext, SockOpsContext, TracePointContext};
use aya_ebpf::EbpfContext;
use capture_linux_ebpf_common::{
    DstEntry, FAKE_V4, FAKE_V6, ProcEvent, PROC_EVENT_EXEC, PROC_EVENT_EXIT,
};

/// 选中的进程（TGID）集合——用户态每秒从 /proc 解析刷新（89 号双模式：
/// path=exe / cmdline=argv；comm 匹配已废：Bun/Node 等的网络跑在改名线程上）。
#[map]
static mut SELECTED_TGIDS: HashMap<u32, u32> = HashMap::with_max_entries(4096, 0);

/// 自身豁免表（89 §五双重硬排的 eBPF 一侧）：用户态启动时写入 inspector 自身
/// TGID。cmdline 规则极易扫中自己的启动参数（`capture --process claude` 含
/// "claude"）——不豁免则 consumer 上游连接被二次改写 → 无限自环。
#[map]
static mut SELF_TGIDS: HashMap<u32, u32> = HashMap::with_max_entries(8, 0);

/// connect 时按 socket 指针暂存原目的地（sockops 消费后删除）。
#[map]
static mut ORIG_BY_SK: HashMap<u64, DstEntry> = HashMap::with_max_entries(65536, 0);

/// 发布表：本地端口 → 原目的地（用户态在 SYN 到达时读取并删除）。
#[map]
static mut ORIG_BY_PORT: HashMap<u32, DstEntry> = HashMap::with_max_entries(65536, 0);

/// 进程生命周期事件流（91 号：256KB 单缓冲，全 CPU 严格 FIFO——
/// PerfEventArray 是 per-CPU 独立缓冲会乱序，已否决）。
/// 不加 `mut`（edition 2024 static_mut_refs + RingBuf::output 收 &self）。
#[map]
static PROC_EVENTS: RingBuf = RingBuf::with_byte_size(256 * 1024, 0);

/// edition 2024：static mut 的引用须经 addr_of（aya 0.2.1 的 map 宏还是 mut 声明）。
macro_rules! sk_map {
    () => {
        unsafe { &*core::ptr::addr_of!(ORIG_BY_SK) }
    };
}
macro_rules! port_map {
    () => {
        unsafe { &*core::ptr::addr_of!(ORIG_BY_PORT) }
    };
}

fn should_intercept<E: EbpfContext>(ctx: &E) -> bool {
    let tgid = ctx.tgid(); // 进程号（线程组_leader 的 pid）——与线程名无关
    let self_m = unsafe { &*core::ptr::addr_of!(SELF_TGIDS) };
    if unsafe { self_m.get(&tgid) }.is_some() {
        return false; // 自身硬豁免（89 §五）——永不自环
    }
    let m = unsafe { &*core::ptr::addr_of!(SELECTED_TGIDS) };
    unsafe { m.get(&tgid) }.is_some()
}

/// 自身豁免查表（tracepoint 侧复用：事件也跳过自己，91 §三.4）。
fn is_self<E: EbpfContext>(ctx: &E) -> bool {
    let tgid = ctx.tgid();
    let self_m = unsafe { &*core::ptr::addr_of!(SELF_TGIDS) };
    unsafe { self_m.get(&tgid) }.is_some()
}

/// user_port（网络序低 16 位）→ 主机序 u16。
fn port_host(p: u32) -> u16 {
    (((p & 0xff) << 8) | ((p >> 8) & 0xff)) as u16
}

#[cgroup_sock_addr(connect4)]
pub fn lis_connect4(ctx: SockAddrContext) -> i32 {
    // 只拦 TCP 的 connect（UDP connect 也进这钩子——DNS 在里面，放行）
    if unsafe { (*ctx.sock_addr).type_ } != 1 || !should_intercept(&ctx) {
        return 1;
    }
    let orig = DstEntry::v4(
        unsafe { core::ptr::read_volatile(&(*ctx.sock_addr).user_ip4) }.to_le_bytes(),
        port_host(unsafe { (*ctx.sock_addr).user_port }),
        ctx.tgid(), // 91 §2.4.2：归属直取，免用户态扫 /proc/net/tcp
    );
    let sk = unsafe { core::ptr::read_volatile(&(*ctx.sock_addr).__bindgen_anon_1.sk) } as u64;
    // 存原目的地失败（表满）则不改写——fail-open 直连，如实不捕获
    if sk != 0 && sk_map!().insert(&sk, &orig, 0).is_err() {
        return 1;
    }
    // 改写目的地（user_ip4：u32 的 LE 字节序即地址字节序）
    unsafe { (*ctx.sock_addr).user_ip4 = u32::from_le_bytes(FAKE_V4) };
    1
}

#[cgroup_sock_addr(connect6)]
pub fn lis_connect6(ctx: SockAddrContext) -> i32 {
    if unsafe { (*ctx.sock_addr).type_ } != 1 || !should_intercept(&ctx) {
        return 1;
    }
    // user_ip6：4×u32 的 LE 字节连起来即 16 字节地址。
    // 逐字 volatile 读：批量拷贝会被编成 8 字节 load，verifier 只认 4 字节对齐。
    let mut ip = [0u8; 16];
    for i in 0..4 {
        let w = unsafe { core::ptr::read_volatile(&(*ctx.sock_addr).user_ip6[i]) };
        ip[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    let orig = DstEntry::v6(ip, port_host(unsafe { (*ctx.sock_addr).user_port }), ctx.tgid());

    let sk = unsafe { core::ptr::read_volatile(&(*ctx.sock_addr).__bindgen_anon_1.sk) } as u64;
    if sk != 0 && sk_map!().insert(&sk, &orig, 0).is_err() {
        return 1;
    }
    for i in 0..4 {
        let w = u32::from_le_bytes(FAKE_V6[i * 4..i * 4 + 4].try_into().unwrap());
        unsafe { (*ctx.sock_addr).user_ip6[i] = w };
    }
    1
}

#[sock_ops]
pub fn lis_sock_ops(ctx: SockOpsContext) -> u32 {
    const BPF_SOCK_OPS_TCP_CONNECT_CB: u32 = 3;
    if ctx.op() != BPF_SOCK_OPS_TCP_CONNECT_CB {
        return 1;
    }
    // 只处理目的地==FAKE 的连接（=被 connect 钩子改写过的）
    let v4_hit = ctx.remote_ip4().to_le_bytes() == FAKE_V4;
    let v6_hit = !v4_hit && {
        // 逐字 volatile 读（同 connect6 的 verifier 约束）
        let mut ip = [0u8; 16];
        for i in 0..4 {
            let w = unsafe { core::ptr::read_volatile(&(*ctx.ops).remote_ip6[i]) };
            ip[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        ip == FAKE_V6
    };
    if !v4_hit && !v6_hit {
        return 1;
    }
    let port = ctx.local_port(); // 主机序
    let sk = unsafe { core::ptr::read_volatile(&(*ctx.ops).__bindgen_anon_2.sk) } as u64;
    if sk == 0 {
        return 1;
    }
    unsafe {
        if let Some(orig) = sk_map!().get(&sk) {
            port_map!().insert(&port, orig, 0).ok();
            let _ = sk_map!().remove(&sk);
        }
    }
    1
}

/// 91 号：execve 成功、新程序首条用户态指令执行前触发——此刻目标的任何
/// socket 连接必然尚未发生（Bun "HTTP Client" 线程也还没创建），用户态
/// 收到事件评估规则后回写 SELECTED_TGIDS，有百倍级安全裕量。
/// 只推 8 字节 {tgid, EXEC}：filename 不传（91 §2.1——未解符号链接的原始
/// 入参不能用于 Path 语义；用户态统一读 /proc）。
#[tracepoint]
pub fn lis_sched_exec(ctx: TracePointContext) -> u32 {
    if is_self(&ctx) {
        return 0;
    }
    let _ = PROC_EVENTS.output::<ProcEvent>(
        &ProcEvent {
            tgid: ctx.tgid(),
            kind: PROC_EVENT_EXEC,
        },
        0,
    );
    0
}

/// 91 号：进程退出清理（防 PID 复用误抓）。线程退出也触发本 tracepoint——
/// `pid != tgid` 的线程在内核侧直接拦掉（滤掉 ~90% 噪声）；主线程
/// pthread_exit 的极端特例由周期对账自愈。EXEC 与 EXIT 必须进同一 RingBuf
/// 由同一消费循环保序处理（禁止在内核侧直接删 SELECTED_TGIDS——超短命
/// 进程的迟到 EXEC 会被反插）。
#[tracepoint]
pub fn lis_sched_exit(ctx: TracePointContext) -> u32 {
    if ctx.pid() != ctx.tgid() {
        return 0; // 线程退出，非进程退出
    }
    if is_self(&ctx) {
        return 0;
    }
    let _ = PROC_EVENTS.output::<ProcEvent>(
        &ProcEvent {
            tgid: ctx.tgid(),
            kind: PROC_EVENT_EXIT,
        },
        0,
    );
    0
}

#[cfg(not(test))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}
