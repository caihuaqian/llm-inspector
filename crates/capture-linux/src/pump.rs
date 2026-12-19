//! 双向泵：TUN fd ⇄ 重组栈通道。
//!
//! 应用包：eBPF 绑定 → 内核从 lis0 出 → `device.read` → `stack.packets`
//! 回程包：栈 `outbound` → `device.write` → 内核注入 → 应用 socket 收到
//!
//! 注：用 `tokio::io::split`（纯 async 拼接，无 fd 操作）分读写半柄——
//! tun crate 自带的 split() 在 Linux+tokio 会炸（参考实现注释同款）。

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use llm_inspector_tcp_reassembly::ReassemblerHandle;

pub(crate) fn spawn(
    device: tun::AsyncDevice,
    stack: ReassemblerHandle,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let (mut reader, mut writer) = tokio::io::split(device);
        let packets = stack.packets;
        let mut outbound = stack.outbound;
        let mut rx_buf = vec![0u8; 65536 + 4];
        let mut tx_buf: Vec<u8> = Vec::new();

        let result: std::io::Result<()> = loop {
            tokio::select! {
                _ = stop.changed() => break Ok(()),
                r = reader.read(&mut rx_buf) => {
                    let n = match r {
                        Ok(n) if n > 0 => n,
                        Ok(_) => continue,
                        Err(e) => break Err(e),
                    };
                    if packets.send(rx_buf[..n].to_vec()).await.is_err() {
                        break Ok(()); // 栈退出
                    }
                }
                pkt = outbound.recv(), if tx_buf.is_empty() => {
                    match pkt {
                        Some(p) => tx_buf = p,
                        None => break Ok(()), // 栈退出
                    }
                }
                r = writer.write_all(&tx_buf), if !tx_buf.is_empty() => {
                    match r {
                        Ok(()) => { tx_buf.clear(); }
                        Err(e) => break Err(e),
                    }
                }
            }
        };
        if let Err(e) = result {
            tracing::error!("TUN 泵退出: {e:?}");
        }
        // reader/writer 半柄在此 drop → TUN fd 关闭 → lis0 消失
    });
}
