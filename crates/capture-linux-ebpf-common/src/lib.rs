#![no_std]

/// 任务 comm 上限（bpf_get_current_comm 保证尾部 null；与 aya 的常量同值）。
const TASK_COMM_LEN: usize = 16;

type Pid = u32;

pub const INTERCEPT_CONF_LEN: u32 = 20;

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub enum Pattern {
    Pid(Pid),
    Process([u8; TASK_COMM_LEN]),
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub enum Action {
    None,
    Include(Pattern),
    Exclude(Pattern),
}

impl Pattern {
    pub fn matches(&self, command: Option<&[u8; TASK_COMM_LEN]>, pid: Pid) -> bool {
        match self {
            Pattern::Pid(p) => pid == *p,
            Pattern::Process(process) => {
                let Some(command) = command else {
                    return false;
                };
                // 逐字节 strcmp：slice == 在 Ubuntu 22.04 的 verifier 上会炸
                //（mitmproxy_rs 注释同款坑，24.04+ 正常——保守写法两代都安全）。
                for i in 0..TASK_COMM_LEN {
                    let curr = command[i];
                    if curr != process[i] {
                        return false;
                    }
                    if curr == 0 {
                        break;
                    }
                }
                true
            }
        }
    }
}

impl From<&str> for Action {
    fn from(value: &str) -> Self {
        let value = value.trim();
        if let Some(value) = value.strip_prefix('!') {
            Action::Exclude(Pattern::from(value))
        } else {
            Action::Include(Pattern::from(value))
        }
    }
}

impl From<&str> for Pattern {
    fn from(value: &str) -> Self {
        let value = value.trim();
        match value.parse::<u32>() {
            Ok(pid) => Pattern::Pid(pid),
            Err(_) => {
                let mut val = [0u8; TASK_COMM_LEN];
                let src = value.as_bytes();
                // 截断到 TASK_COMM_LEN-1（comm 尾部必有 null）
                let len = core::cmp::min(TASK_COMM_LEN - 1, src.len());
                val[..len].copy_from_slice(&src[..len]);
                Pattern::Process(val)
            }
        }
    }
}

/// 85 号 P1 改版（2026-12-13）：connect 时刻改写目的地到假地址。
/// 假地址（网络序字节，路由静态指向 lis0）：
pub const FAKE_V4: [u8; 4] = [10, 215, 0, 1];
pub const FAKE_V6: [u8; 16] = [0xfd, 0x95, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

/// 原始目的地记录（两级 map 的载荷：connect 存 sk → sockops 发布端口）。
/// 91 号 §2.4.2：带上 connect 时刻现成的 `ctx.tgid()`——用户态归属免扫
/// `/proc/net/tcp` 反查（且免疫 TIME_WAIT inode=0 坑）。
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct DstEntry {
    /// 16 字节 IP（v4 时 v4-mapped：前 12 字节 0 + ::ffff:a.b.c.d？否——直接存
    /// 原生 family 布局，v4 用前 4 字节 BE，其余 0）
    pub ip: [u8; 16],
    pub port: u16,
    /// 2 = AF_INET，10 = AF_INET6
    pub family: u16,
    /// 发起 connect 的进程 TGID（offset 20，4 对齐；总大小保持 24）
    pub tgid: u32,
}

impl DstEntry {
    pub fn v4(ip_be: [u8; 4], port: u16, tgid: u32) -> Self {
        let mut ip = [0u8; 16];
        ip[..4].copy_from_slice(&ip_be);
        DstEntry {
            ip,
            port,
            family: 2,
            tgid,
        }
    }

    pub fn v6(ip_be: [u8; 16], port: u16, tgid: u32) -> Self {
        DstEntry {
            ip: ip_be,
            port,
            family: 10,
            tgid,
        }
    }
}

/// 进程生命周期事件（91 号 §2.1：RingBuf 只传 8 字节 `{tgid, kind}`——
/// **严禁传 `bprm->filename`**：它是 execve 原始入参，未解符号链接甚至可能是
/// 相对路径，与 89 号 "Path 唯一匹配源 = /proc/exe 解引用路径" 语义冲突；
/// 用户态统一走 `eval_one_proc` 读 /proc，事件路径与对账路径同一套代码）。
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct ProcEvent {
    pub tgid: u32,
    /// [`PROC_EVENT_EXEC`] / [`PROC_EVENT_EXIT`]
    pub kind: u32,
}

pub const PROC_EVENT_EXEC: u32 = 1;
pub const PROC_EVENT_EXIT: u32 = 2;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_parsing() {
        assert!(matches!(
            Action::from("curl"),
            Action::Include(Pattern::Process(_))
        ));
        assert!(matches!(
            Action::from("1234"),
            Action::Include(Pattern::Pid(1234))
        ));
        assert!(matches!(
            Action::from("!sshd"),
            Action::Exclude(Pattern::Process(_))
        ));
    }

    #[test]
    fn process_match() {
        let p = Pattern::from("curl");
        let mut comm = [0u8; TASK_COMM_LEN];
        comm[..4].copy_from_slice(b"curl");
        assert!(p.matches(Some(&comm), 999));
        let mut other = [0u8; TASK_COMM_LEN];
        other[..4].copy_from_slice(b"wget");
        assert!(!p.matches(Some(&other), 999));
        assert!(!p.matches(None, 999));
    }

    #[test]
    fn dst_entry_layout() {
        let e = DstEntry::v4([1, 2, 3, 4], 443, 7);
        assert_eq!(&e.ip[..4], &[1, 2, 3, 4]);
        assert_eq!(e.family, 2);
        assert_eq!(e.tgid, 7);
        assert_eq!(core::mem::size_of::<DstEntry>(), 24);
    }

    #[test]
    fn proc_event_layout() {
        assert_eq!(core::mem::size_of::<ProcEvent>(), 8);
        assert_eq!(core::mem::align_of::<ProcEvent>(), 4);
    }
}
