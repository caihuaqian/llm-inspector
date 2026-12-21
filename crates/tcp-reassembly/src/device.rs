//! 虚拟设备：把 IP 包从队列喂进 smoltcp，出包发回通道。
//!
//! 架构参考 mitmproxy_rs（MIT，本地 refs/），独立实现。

use std::collections::VecDeque;

use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;
use tokio::sync::mpsc::Sender;

/// 入包队列（包源/门控放行写入；栈 poll 消费）。
pub type InboundQueue = std::sync::Arc<std::sync::Mutex<VecDeque<Vec<u8>>>>;

/// 出包出口：栈产生的包（SYN-ACK/ACK/数据/RST）交给包源注入。
pub type OutboundTx = Sender<Vec<u8>>;

/// smoltcp 的虚拟网卡：rx 从 [`InboundQueue`] 拉，tx 写 [`OutboundTx`]。
pub struct VirtualDevice {
    inbound: InboundQueue,
    outbound: OutboundTx,
}

impl VirtualDevice {
    pub fn new(inbound: InboundQueue, outbound: OutboundTx) -> Self {
        VirtualDevice { inbound, outbound }
    }

    /// 直注入包（SYN 门控放行时把扣住的 SYN 喂给栈）。
    pub fn inject(&mut self, packet: Vec<u8>) {
        self.inbound.lock().unwrap().push_back(packet);
    }
}

impl Device for VirtualDevice {
    type RxToken<'a>
        = QueueRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = ChannelTxToken
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let packet = self.inbound.lock().unwrap().pop_front()?;
        if self.outbound.is_closed() {
            return None;
        }
        Some((
            QueueRxToken { packet },
            ChannelTxToken {
                outbound: self.outbound.clone(),
            },
        ))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        if self.outbound.is_closed() {
            return None;
        }
        Some(ChannelTxToken {
            outbound: self.outbound.clone(),
        })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ip;
        // 对齐 TUN 场景 MTU（wintun/tun 常见 1400-1500）
        caps.max_transmission_unit = 1420;
        // 入包来自本机内核（Linux TUN GSO/offload、Windows WinDivert 回环/网卡卸载常带 0 或伪首部校验和），
        // 仅在出包（Tx）方向由 smoltcp 计算完整校验和，避免入包被误丢弃。
        caps.checksum.ipv4 = smoltcp::phy::Checksum::Tx;
        caps.checksum.tcp = smoltcp::phy::Checksum::Tx;
        caps
    }
}

pub struct QueueRxToken {
    packet: Vec<u8>,
}

impl RxToken for QueueRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.packet)
    }
}

pub struct ChannelTxToken {
    outbound: OutboundTx,
}

impl TxToken for ChannelTxToken {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut packet = vec![0u8; len];
        let result = f(&mut packet);
        // try_send：栈循环不 await；满 = 包源拥塞，丢包由 TCP 重传兜底
        let _ = self.outbound.try_send(packet);
        result
    }
}
