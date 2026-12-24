//! # tcp-reassembly
//!
//! 用户态 TCP 重组（85 号 P0）：包源（WinDivert / TUN+eBPF）→ 本栈终结应用
//! 的 TCP → 字节流交给消费者（capture-front → agent）。
//!
//! **SYN 门控内建 81 号延迟 open**：SYN 到达不立即回 SYN-ACK——发给消费者
//! 裁决；消费者对 `Incoming.dst`（原始目的地，绝不重做 DNS）建好唯一一条
//! 上游 TCP 后 `accept()` 放行（应用这才看到"已连接"），失败 `refuse()`
//! 回 RST（应用拿到与直连一致的连接拒绝）。
//!
//! 架构参考 mitmproxy_rs（MIT，本地 refs/）的 VirtualDevice/SocketSet 集成
//! 模式，独立实现；关键差异即上述 SYN 门控（参考实现是立即 SYN-ACK）。

mod conn;
mod device;
mod stack;

pub use conn::{Incoming, ProcessInfo, ReadOutcome, ReassembledStream};
pub use stack::{ReassemblerAborter, ReassemblerHandle, spawn};
