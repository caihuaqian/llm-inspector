//! mitmproxy 扩展 IPC 的最小 protobuf 编解码（wire 格式见
//! refs/mitmproxy_rs/src/ipc/mitmproxy_ipc.proto；编解码经 scratch/gate0-spike
//! listener 在真实扩展上验证过，此处为其产品化转世）。
//!
//! 固定 tag：
//! - InterceptConf{1: repeated string actions}
//! - NewFlow{1: TcpFlow}  TcpFlow{1: Address, 2: TunnelInfo}
//! - Address{1: string host, 2: varint port}
//! - TunnelInfo{1: varint pid, 2: string process_name}

/// 把 actions 编码为 InterceptConf protobuf。
pub fn encode_intercept_conf(actions: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for a in actions {
        out.push(0x0A); // field 1, wire 2
        append_varint(&mut out, a.len() as u64);
        out.extend_from_slice(a.as_bytes());
    }
    out
}

fn append_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

struct Pb<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Pb<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn more(&self) -> bool {
        self.pos < self.buf.len()
    }
    fn varint(&mut self) -> Option<u64> {
        let (mut result, mut shift) = (0u64, 0u32);
        loop {
            let b = *self.buf.get(self.pos)?;
            self.pos += 1;
            result |= ((b & 0x7F) as u64) << shift;
            if b & 0x80 == 0 {
                return Some(result);
            }
            shift += 7;
            if shift > 63 {
                return None;
            }
        }
    }
    /// wire-type 2 的 payload（调用方保证当前 tag 已消费）
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.varint()? as usize;
        let start = self.pos;
        let end = start.checked_add(len)?;
        if end > self.buf.len() {
            return None;
        }
        self.pos = end;
        Some(&self.buf[start..end])
    }
}

/// NewFlow 握手解码结果。
pub enum NewFlow {
    Tcp {
        host: String,
        port: u32,
        pid: Option<u32>,
        process_name: Option<String>,
    },
    Udp {
        local_host: String,
        local_port: u32,
        pid: Option<u32>,
        process_name: Option<String>,
    },
}

pub fn decode_new_flow(buf: &[u8]) -> Option<NewFlow> {
    let mut top = Pb::new(buf);
    let kind = top.varint()?;
    let payload = top.bytes()?;
    let (addr_tag, tunnel_tag) = match kind {
        0x0A => (0x0A, 0x12), // TcpFlow{1: Address, 2: TunnelInfo}
        0x12 => (0x0A, 0x1A), // UdpFlow{1: Address(local), 3: TunnelInfo}
        _ => return None,
    };

    let (mut host, mut port, mut pid, mut name) = (String::new(), 0u32, None, None);
    let mut t = Pb::new(payload);
    while t.more() {
        match t.varint()? {
            tag if tag == addr_tag => {
                let mut a = Pb::new(t.bytes()?);
                while a.more() {
                    match a.varint()? {
                        0x0A => host = String::from_utf8_lossy(a.bytes()?).into_owned(),
                        0x10 => port = a.varint()? as u32,
                        _ => return None,
                    }
                }
            }
            tag if tag == tunnel_tag => {
                let mut a = Pb::new(t.bytes()?);
                while a.more() {
                    match a.varint()? {
                        0x08 => pid = Some(a.varint()? as u32),
                        0x12 => name = Some(String::from_utf8_lossy(a.bytes()?).into_owned()),
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
    }
    Some(match kind {
        0x0A => NewFlow::Tcp {
            host,
            port,
            pid,
            process_name: name,
        },
        _ => NewFlow::Udp {
            local_host: host,
            local_port: port,
            pid,
            process_name: name,
        },
    })
}

/// UdpPacket{1: bytes data, 2: Address remote} 编码（回包用）。
pub fn encode_udp_packet(data: &[u8], host: &str, port: u32) -> Vec<u8> {
    let mut addr = vec![0x0A];
    append_varint(&mut addr, host.len() as u64);
    addr.extend_from_slice(host.as_bytes());
    addr.push(0x10);
    append_varint(&mut addr, port as u64);

    let mut out = vec![0x0A];
    append_varint(&mut out, data.len() as u64);
    out.extend_from_slice(data);
    out.push(0x12);
    append_varint(&mut out, addr.len() as u64);
    out.extend_from_slice(&addr);
    out
}

/// UdpPacket 解码（收包用）。
pub fn decode_udp_packet(buf: &[u8]) -> Option<(Vec<u8>, String, u32)> {
    let mut p = Pb::new(buf);
    let (mut data, mut host, mut port) = (None, String::new(), 0u32);
    while p.more() {
        match p.varint()? {
            0x0A => data = Some(p.bytes()?.to_vec()),
            0x12 => {
                let mut a = Pb::new(p.bytes()?);
                while a.more() {
                    match a.varint()? {
                        0x0A => host = String::from_utf8_lossy(a.bytes()?).into_owned(),
                        0x10 => port = a.varint()? as u32,
                        _ => return None,
                    }
                }
            }
            _ => return None,
        }
    }
    Some((data?, host, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intercept_conf_roundtrip_shape() {
        let bytes = encode_intercept_conf(&["codex".into(), "!123".into()]);
        assert_eq!(bytes[0], 0x0A);
        assert_eq!(bytes[1], 5);
        assert_eq!(&bytes[2..7], b"codex");
    }

    #[test]
    fn new_flow_decode_tcp() {
        // 手工构造：TcpFlow{Address{"localhost",8080}, TunnelInfo{42,"curl"}}
        let mut addr = vec![0x0A, 9];
        addr.extend_from_slice(b"localhost");
        addr.push(0x10); // field 2, varint
        append_varint(&mut addr, 8080);

        let mut ti = Vec::new();
        ti.push(0x08);
        let mut v = Vec::new();
        append_varint(&mut v, 42);
        ti.extend_from_slice(&v);
        ti.push(0x12);
        ti.push(4);
        ti.extend_from_slice(b"curl");

        let mut tcp = Vec::new();
        tcp.push(0x0A);
        let mut l = Vec::new();
        append_varint(&mut l, addr.len() as u64);
        tcp.extend_from_slice(&l);
        tcp.extend_from_slice(&addr);
        tcp.push(0x12);
        let mut l2 = Vec::new();
        append_varint(&mut l2, ti.len() as u64);
        tcp.extend_from_slice(&l2);
        tcp.extend_from_slice(&ti);

        let mut msg = Vec::new();
        msg.push(0x0A);
        let mut l3 = Vec::new();
        append_varint(&mut l3, tcp.len() as u64);
        msg.extend_from_slice(&l3);
        msg.extend_from_slice(&tcp);

        let NewFlow::Tcp {
            host,
            port,
            pid,
            process_name,
        } = decode_new_flow(&msg).expect("decode")
        else {
            panic!("应为 TCP 变体");
        };
        assert_eq!(host, "localhost");
        assert_eq!(port, 8080);
        assert_eq!(pid, Some(42));
        assert_eq!(process_name.as_deref(), Some("curl"));
    }

    #[test]
    fn udp_variant_decoded() {
        // UdpFlow 变体现在也能解（本地地址 + TunnelInfo field 3）
        // 构造：UdpFlow{local=Address{"127.0.0.1",0}, TunnelInfo{7}}
        let mut addr = vec![0x0A, 9];
        addr.extend_from_slice(b"127.0.0.1");
        addr.push(0x10); // port 0 单字节 varint 0
        addr.push(0x00);
        let mut ti = vec![0x08];
        ti.push(7);
        let mut udp = Vec::new();
        udp.push(0x0A);
        let mut l = Vec::new();
        append_varint(&mut l, addr.len() as u64);
        udp.extend_from_slice(&l);
        udp.extend_from_slice(&addr);
        udp.push(0x1A); // field 3: TunnelInfo
        let mut l2 = Vec::new();
        append_varint(&mut l2, ti.len() as u64);
        udp.extend_from_slice(&l2);
        udp.extend_from_slice(&ti);
        let mut msg = vec![0x12]; // NewFlow field 2 = UdpFlow
        let mut l3 = Vec::new();
        append_varint(&mut l3, udp.len() as u64);
        msg.extend_from_slice(&l3);
        msg.extend_from_slice(&udp);

        let NewFlow::Udp {
            local_host,
            local_port,
            pid,
            ..
        } = decode_new_flow(&msg).expect("decode udp")
        else {
            panic!("应为 UDP 变体");
        };
        assert_eq!(local_host, "127.0.0.1");
        assert_eq!(local_port, 0);
        assert_eq!(pid, Some(7));
    }

    #[test]
    fn unknown_variant_rejected() {
        assert!(decode_new_flow(&[0x1A, 0x00]).is_none()); // field 3 未知
    }
}
