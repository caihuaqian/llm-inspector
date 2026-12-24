//! 跨平台捕获层与宿主层的文件句柄预算自举与两级并发槽推导（133 号）。
//!
//! 设计原则：
//! - 捕获端与观测宿主不依赖散落的硬编码魔法数字，而是启动时统一抬升进程 `RLIMIT_NOFILE`，
//!   再按真实生效的 `nofile_soft` 与每流峰值句柄系数动态推导安全配额；
//! - 建连门控期（`SYN_SENT` / `preconnect` 未完成）与已建连转发期（`ESTABLISHED`）分两级管理，
//!   并对单地址族（IPv4 vs IPv6）的建连期积压设不超过总建连配额 50% 的隔离上限——
//!   彻底杜绝双栈网络下 IPv6 黑洞的 75s 僵尸握手把 250ms 后的 IPv4 Happy Eyeballs 真实连接饿死。

/// 启动自举后的文件句柄与并发流配额快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FdBudget {
    pub nofile_soft: u64,
    pub nofile_hard: u64,
    /// 同时存活的总流数上限（建连门控期 + 已建连转发期）
    pub max_active_flows: usize,
    /// 处于建连门控期（`preconnect` 尚未定论）的总流数上限（始终为已建连/快建连流保留余量）
    pub max_pending_flows: usize,
    /// 单地址族（IPv4 或 IPv6）处于建连门控期的流数上限（`<= max_pending_flows / 2`）
    pub max_pending_per_family: usize,
}

impl FdBudget {
    /// 捕获前端（macOS 系统扩展 / Linux eBPF-TUN / Windows WinDivert）自举并推导配额。
    pub fn bootstrap_capture() -> Self {
        let (soft, hard) = raise_nofile_rlimit();
        Self::derive_capture(soft, hard)
    }

    /// 用户态观测宿主（`inspector-runtime`）自举并推导配额（保证高于单端捕获前端上限）。
    pub fn bootstrap_runtime() -> Self {
        let (soft, hard) = raise_nofile_rlimit();
        Self::derive_runtime(soft, hard)
    }

    /// 按生效的 `(nofile_soft, nofile_hard)` 推导捕获前端配额：
    /// - 保留 512 个句柄供日志、配置监听、系统框架内部使用；
    /// - 已建连态每流峰值最多占 3 个 fd（如 macOS `socketpair(2)` + `UDS(1)`；建连期延迟 `socketpair` 后仅 1 个 fd）；
    /// - 上限夹在 `[128, 2048]`，`nofile_soft >= 6656`（含标准 `OPEN_MAX = 10240` 与 `32768`）时恒得 `2048`。
    pub fn derive_capture(nofile_soft: u64, nofile_hard: u64) -> Self {
        let usable = nofile_soft.saturating_sub(128);
        let raw_cap = if nofile_soft >= 6_656 {
            ((nofile_soft.saturating_sub(512)) / 3) as usize
        } else {
            // 极端受限软上限（如未提权成功的 256~1024 环境）：按安全比例缩放防 EMFILE
            (usable / 3).max(64) as usize
        };
        let max_active_flows = raw_cap.clamp(64, 2048);
        let max_pending_flows = (max_active_flows * 3 / 4).max(32);
        let max_pending_per_family = (max_pending_flows / 2).max(16);
        Self {
            nofile_soft,
            nofile_hard,
            max_active_flows,
            max_pending_flows,
            max_pending_per_family,
        }
    }

    /// 按生效的 `(nofile_soft, nofile_hard)` 推导观测宿主配额：
    /// - 宿主每条在途流占 2 个常驻 socket（入站 IPC + 出站 TCP）及瞬时落盘句柄（按 ~2.25 计）；
    /// - `nofile_soft >= 10240` 时恒得 `4096`，严格大于捕获端 `2048`，消除跨进程配额倒挂。
    pub fn derive_runtime(nofile_soft: u64, nofile_hard: u64) -> Self {
        let usable = nofile_soft.saturating_sub(1024);
        let raw_cap = ((usable * 4) / 9) as usize;
        let max_active_flows = raw_cap.clamp(256, 4096);
        Self {
            nofile_soft,
            nofile_hard,
            max_active_flows,
            max_pending_flows: max_active_flows,
            max_pending_per_family: max_active_flows,
        }
    }
}

/// 在 Unix 平台上把进程 `RLIMIT_NOFILE` 软限制抬升至 `min(32768, rlim_max)`；
/// 若受系统 `OPEN_MAX` 约束（如旧版 macOS 内核 `EINVAL`），自动回退至 `min(10240, rlim_max)`。
#[cfg(unix)]
pub fn raise_nofile_rlimit() -> (u64, u64) {
    // SAFETY: `rlim` 由零初始化构造，传给标准 POSIX `getrlimit` / `setrlimit` 读写当前进程限额。
    unsafe {
        let mut rlim = std::mem::zeroed::<libc::rlimit>();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) != 0 {
            return (10_240, 10_240);
        }
        let hard = if rlim.rlim_max == libc::RLIM_INFINITY {
            65_536
        } else {
            rlim.rlim_max
        };
        for &target in &[32_768 as libc::rlim_t, 10_240 as libc::rlim_t] {
            let desired = target.min(hard);
            if rlim.rlim_cur >= desired {
                break;
            }
            let next = libc::rlimit {
                rlim_cur: desired,
                rlim_max: rlim.rlim_max,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &next) == 0 {
                rlim.rlim_cur = desired;
                break;
            }
        }
        let hard_u64 = if rlim.rlim_max == libc::RLIM_INFINITY {
            u64::MAX
        } else {
            rlim.rlim_max as u64
        };
        (rlim.rlim_cur as u64, hard_u64)
    }
}

#[cfg(not(unix))]
pub fn raise_nofile_rlimit() -> (u64, u64) {
    // Windows 内核句柄无 Unix 256 软限制问题，给标准高水位基线用于统一推导 2048/4096。
    (65_536, 65_536)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_derivation_scales_safely_and_prevents_host_inversion() {
        // 标准 macOS OPEN_MAX (10240) 与提权后 32768：捕获端 2048（单族建连上限 768），宿主端 4096
        for nofile in [10_240u64, 32_768, 65_536] {
            let cap = FdBudget::derive_capture(nofile, 65_536);
            let host = FdBudget::derive_runtime(nofile, 65_536);
            assert_eq!(cap.max_active_flows, 2048);
            assert_eq!(cap.max_pending_flows, 1536);
            assert_eq!(cap.max_pending_per_family, 768);
            assert_eq!(host.max_active_flows, 4096);
            assert!(
                host.max_active_flows > cap.max_active_flows,
                "宿主在途上限必须严格大于捕获端上限"
            );
        }

        // 极端低 ulimit 环境（如硬限制仅 1024 的容器）：自动按比例缩容，绝不爆 EMFILE
        let tight = FdBudget::derive_capture(1024, 1024);
        assert!(tight.max_active_flows * 3 + 128 <= 1024);
        assert!(tight.max_pending_per_family * 2 <= tight.max_pending_flows);
    }

    #[test]
    fn bootstrap_raises_or_preserves_high_nofile() {
        let b = FdBudget::bootstrap_capture();
        assert!(b.nofile_soft >= 256);
        assert!(b.max_active_flows >= 64);
    }
}
