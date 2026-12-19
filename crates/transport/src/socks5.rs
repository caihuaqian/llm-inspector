//! SOCKS5 代理腿（26-P0 初版；83 号任务二 CONNECT 原样中继；101 号端到端协商）。
//!
//! 被捕获的应用把一个 SOCKS5 代理设成了代理。我们在代理服务器的位置上和它握手，
//! 解出真实目标后进观测管线；到目标的连接仍由原 SOCKS5 代理转发。
//!
//! 101 号起协商从第一步起就对着真实代理做，LIS 不替代理做任何决定：
//! - 应用发的 greeting、认证、请求都原样转给代理，代理的每一个应答都原样回给应用
//! - 代理选了用户名/密码（RFC 1929）：子握手原样中继，成败由代理决定
//! - 只有免密和用户名/密码留下的隧道是裸字节，LIS 才看得见里面的内容
//! - 代理选了别的方法（GSSAPI 等会给隧道套一层密文）或 0xFF：剩下的字节盲隧道透传
//! - 非 CONNECT 的命令（BIND / UDP ASSOCIATE）LIS 解不出目标：同样原样转发后盲隧道
//!
//! 凭据红线：用户名和密码只活在内存里的一个缓冲中，写进代理后立即擦掉；
//! 不进日志、不进观测事件、不落盘。

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use llm_inspector_capture_core::Destination;
use llm_inspector_trace_model::{EndReason, FlowId};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use super::entry::{PipelineCtx, handle_plain_flow, mitm_1to1};
use super::forward::ProxyLeg;
use crate::entry::PeekIo;

/// 握手里每读一轮代理应答的上限（沿用 26-P0 的 75 秒兜底）
const PROXY_REPLY_TIMEOUT: Duration = Duration::from_secs(75);

const NO_AUTH: u8 = 0x00;
const USERNAME_PASSWORD: u8 = 0x02;
/// 代理回的"没有应用能接受的方法"
const NO_ACCEPTABLE: u8 = 0xFF;
const CMD_CONNECT: u8 = 0x01;

/// SOCKS5 打招呼识别：VER=5 + NMETHODS>=1。
/// （TLS ClientHello 以 0x16 0x03 开头、HTTP 是 ASCII——0x05 开头可安全判 SOCKS5）
pub(crate) fn is_greeting(buf: &[u8]) -> bool {
    buf.len() >= 2 && buf[0] == 0x05 && buf[1] >= 1
}

/// 代理的地址。101 号：不再限定环回——要账号密码的代理多半在局域网或远端。
pub(crate) fn proxy_addr(dest: &Destination) -> Option<SocketAddr> {
    match dest {
        Destination::Resolved(addr) => Some(*addr),
        Destination::Hostname(..) => None,
    }
}

pub(crate) async fn handle_flow<S>(
    peek: PeekIo<S>,
    proxy: &Destination,
    pre: Option<TcpStream>,
    ctx: &Arc<PipelineCtx>,
    flow: FlowId,
    proc_ident: Option<(u32, String)>,
) -> Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut peek = peek;
    // ① greeting：VER NMETHODS METHODS... 原样转给代理，代理选的方法原样回给应用
    let mut greeting = vec![0u8; 2];
    peek.read_exact(&mut greeting)
        .await
        .map_err(|e| format!("SOCKS5 读 greeting: {e}"))?;
    greeting.resize(2 + greeting[1] as usize, 0);
    peek.read_exact(&mut greeting[2..])
        .await
        .map_err(|e| format!("SOCKS5 读方法列表: {e}"))?;

    let proxy_addr = proxy_addr(proxy).ok_or("SOCKS5 腿无已解析的代理地址")?;
    let mut tcp = match pre {
        Some(s) => s,
        None => TcpStream::connect(proxy_addr)
            .await
            .map_err(|e| format!("连 SOCKS5 代理 {proxy_addr} 失败: {e}"))?,
    };
    tcp.set_nodelay(true).ok();

    tcp.write_all(&greeting).await.map_err(io_step)?;
    let mut choice = [0u8; 2];
    read_proxy(&mut tcp, &mut choice).await?;
    peek.write_all(&choice).await.map_err(io_step)?;
    match choice[1] {
        NO_AUTH => {}
        USERNAME_PASSWORD => {
            let status = relay_username_password(&mut peek, &mut tcp).await?;
            // 代理的真实结论应用已经收到；没过就到此为止
            if status != 0x00 {
                tracing::info!("PROXY_SOCKS5_AUTH_FAILED: status={status:#04x}");
                return Err(format!("SOCKS5 代理拒绝认证（status={status:#04x}）"));
            }
            tracing::debug!("SOCKS5 auth method=0x02 status=ok");
        }
        other => {
            if other != NO_ACCEPTABLE {
                tracing::info!(
                    "SOCKS5 腿：代理选了方法 {other:#04x}，隧道里是密文——剩余字节盲隧道透传"
                );
            }
            return blind(peek, tcp).await;
        }
    }

    // ② 请求：VER CMD RSV ATYP ADDR PORT
    let mut head = [0u8; 4];
    peek.read_exact(&mut head)
        .await
        .map_err(|e| format!("SOCKS5 读请求头: {e}"))?;
    if head[1] != CMD_CONNECT {
        // BIND / UDP ASSOCIATE：LIS 解不出目标，但连接照常——请求头和之后的字节原样透传，
        // 由代理自己去应答
        tracing::info!("SOCKS5 腿：命令 {:#04x} 不是 CONNECT，盲隧道透传", head[1]);
        tcp.write_all(&head).await.map_err(io_step)?;
        return blind(peek, tcp).await;
    }
    let mut request = head.to_vec();
    let (host, port) = match read_target(&mut peek, head[3], &mut request).await {
        Ok(target) => target,
        Err(e) => {
            // 地址类型不认识：已读的请求头先转过去，剩下的原样透传
            tracing::info!("SOCKS5 腿：{e}，盲隧道透传");
            tcp.write_all(&request).await.map_err(io_step)?;
            return blind(peek, tcp).await;
        }
    };
    tcp.write_all(&request).await.map_err(io_step)?;

    // ③ 代理的真实应答原样回给应用；没成功就到此为止（应用已收到真实的拒绝）
    let reply = match read_reply(&mut tcp).await {
        Ok(reply) => reply,
        Err(ReadReply::Broken(e)) => return Err(e),
        Err(ReadReply::Unparsed(partial)) => {
            peek.write_all(&partial).await.map_err(io_step)?;
            return blind(peek, tcp).await;
        }
    };
    peek.write_all(&reply).await.map_err(io_step)?;
    if reply[1] != 0x00 {
        tracing::info!("PROXY_SOCKS5_REFUSED: rep={:#04x}", reply[1]);
        return Err(format!("SOCKS5 代理拒绝 CONNECT（rep={:#04x}）", reply[1]));
    }
    let host = match host {
        Host::Domain(name) => name,
        Host::Ip(ip) => ip.to_string(),
    };
    tracing::debug!(%host, port, "SOCKS5 腿解出目标（代理的真实应答已回给应用）");

    // ④ 隧道就绪。里面的第一个字节决定走哪条腿，与直连腿同一个分诊：
    //    TLS → MITM；其它 → 明文 HTTP
    let first = peek
        .peek(3)
        .await
        .map_err(|e| format!("SOCKS5 隧道分诊: {e}"))?;
    let pin = match host.parse::<IpAddr>() {
        Ok(ip) => Some(SocketAddr::new(ip, port)),
        Err(_) => None,
    };
    let dest = pin.map_or_else(
        || Destination::Hostname(host.clone(), port),
        Destination::Resolved,
    );
    if first.starts_with(&[0x16, 0x03]) {
        mitm_1to1(
            peek,
            &host,
            port,
            pin,
            Some(tcp),
            ProxyLeg::Socks5(proxy_addr),
            "https",
            ctx,
            flow,
            proc_ident,
        )
        .await
    } else {
        handle_plain_flow(peek, &dest, Some(tcp), ctx, flow, proc_ident).await
    }
}

enum Host {
    Domain(String),
    Ip(IpAddr),
}

fn io_step(e: std::io::Error) -> String {
    format!("SOCKS5 握手: {e}")
}

/// 读一轮代理应答（带 75 秒兜底）
async fn read_proxy(tcp: &mut TcpStream, buf: &mut [u8]) -> Result<(), String> {
    tokio::time::timeout(PROXY_REPLY_TIMEOUT, tcp.read_exact(buf))
        .await
        .map_err(|_| "SOCKS5 代理握手超时（75s 兜底）".to_string())?
        .map(|_| ())
        .map_err(io_step)
}

/// RFC 1929 用户名/密码子握手：`VER ULEN UNAME PLEN PASSWD` ↔ `VER STATUS`，两端原样中继。
/// 返回代理回的状态码。凭据缓冲写完即擦；这个函数不记任何日志。
async fn relay_username_password<S>(peek: &mut PeekIo<S>, tcp: &mut TcpStream) -> Result<u8, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // VER(0x01) ULEN UNAME PLEN PASSWD，至多 513 字节
    let mut req = Wipe(vec![0u8; 2]);
    peek.read_exact(&mut req.0)
        .await
        .map_err(|e| format!("SOCKS5 读认证: {e}"))?;
    read_into(peek, req.0[1] as usize, &mut req.0).await?;
    let mut len = [0u8; 1];
    peek.read_exact(&mut len)
        .await
        .map_err(|e| format!("SOCKS5 读认证: {e}"))?;
    req.0.push(len[0]);
    read_into(peek, len[0] as usize, &mut req.0).await?;

    let sent = tcp.write_all(&req.0).await;
    req.clear();
    sent.map_err(io_step)?;
    let mut status = [0u8; 2];
    read_proxy(tcp, &mut status).await?;
    peek.write_all(&status).await.map_err(io_step)?;
    Ok(status[1])
}

/// 从应用读满 `n` 字节追加进 `out`
async fn read_into<S: AsyncRead + Unpin>(
    peek: &mut PeekIo<S>,
    n: usize,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let start = out.len();
    out.resize(start + n, 0);
    peek.read_exact(&mut out[start..])
        .await
        .map(|_| ())
        .map_err(|e| format!("SOCKS5 读认证: {e}"))
}

/// 离开作用域时把内容擦掉的缓冲
struct Wipe(Vec<u8>);

impl Wipe {
    fn clear(&mut self) {
        self.0.fill(0);
    }
}

impl Drop for Wipe {
    fn drop(&mut self) {
        self.clear();
    }
}

/// 读 CONNECT 请求里的目标地址；消费的字节同时追加进 `raw`（原样转发用）
async fn read_target<S: AsyncRead + Unpin>(
    peek: &mut S,
    atyp: u8,
    raw: &mut Vec<u8>,
) -> Result<(Host, u16), String> {
    let host = match atyp {
        0x01 => Host::Ip(IpAddr::from(take_array::<4>(peek, raw).await?)),
        0x04 => Host::Ip(IpAddr::from(take_array::<16>(peek, raw).await?)),
        0x03 => {
            let len = take_array::<1>(peek, raw).await?[0] as usize;
            let mut name = vec![0u8; len];
            peek.read_exact(&mut name)
                .await
                .map_err(|e| format!("SOCKS5 读目标: {e}"))?;
            raw.extend_from_slice(&name);
            Host::Domain(String::from_utf8(name).map_err(|_| "SOCKS5 域名非 UTF-8")?)
        }
        other => return Err(format!("SOCKS5 ATYP 未知（{other:#04x}）")),
    };
    let p = take_array::<2>(peek, raw).await?;
    Ok((host, u16::from_be_bytes(p)))
}

async fn take_array<const N: usize>(
    peek: &mut (impl AsyncRead + Unpin),
    raw: &mut Vec<u8>,
) -> Result<[u8; N], String> {
    let mut b = [0u8; N];
    peek.read_exact(&mut b)
        .await
        .map_err(|e| format!("SOCKS5 读目标: {e}"))?;
    raw.extend_from_slice(&b);
    Ok(b)
}

enum ReadReply {
    /// 读不下去（对端断了、超时）
    Broken(String),
    /// 应答里的地址类型不认识：已经读到的前 4 字节，剩下只能原样透传
    Unparsed(Vec<u8>),
}

/// 读全代理对 CONNECT 的应答：VER REP RSV ATYP BND.ADDR BND.PORT
async fn read_reply(tcp: &mut TcpStream) -> Result<Vec<u8>, ReadReply> {
    let mut r = vec![0u8; 4];
    read_proxy(tcp, &mut r).await.map_err(ReadReply::Broken)?;
    let rest = match r[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut len = [0u8; 1];
            read_proxy(tcp, &mut len).await.map_err(ReadReply::Broken)?;
            r.push(len[0]);
            len[0] as usize + 2
        }
        _ => return Err(ReadReply::Unparsed(r)),
    };
    let start = r.len();
    r.resize(start + rest, 0);
    read_proxy(tcp, &mut r[start..])
        .await
        .map_err(ReadReply::Broken)?;
    Ok(r)
}

/// 剩余字节双向透传：连接两头直通，LIS 零观测
async fn blind<S>(mut peek: PeekIo<S>, mut tcp: TcpStream) -> Result<EndReason, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    tokio::io::copy_bidirectional(&mut peek, &mut tcp)
        .await
        .map_err(|e| format!("SOCKS5 盲隧道中继: {e}"))?;
    Ok(EndReason::Eof)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 101 号阻塞点 2：代理地址不再限定环回
    #[test]
    fn proxy_address_accepts_non_loopback() {
        let far: SocketAddr = "10.1.2.3:1080".parse().unwrap();
        assert_eq!(proxy_addr(&Destination::Resolved(far)), Some(far));
        let local: SocketAddr = "127.0.0.1:1080".parse().unwrap();
        assert_eq!(proxy_addr(&Destination::Resolved(local)), Some(local));
        assert_eq!(
            proxy_addr(&Destination::Hostname("proxy.lan".into(), 1080)),
            None
        );
    }

    #[test]
    fn greeting_recognised() {
        assert!(is_greeting(&[0x05, 0x01, 0x00]));
        assert!(
            !is_greeting(&[0x05, 0x00]),
            "NMETHODS 为 0 不是合法的 greeting"
        );
        assert!(!is_greeting(&[0x16, 0x03, 0x01]), "TLS ClientHello");
        assert!(!is_greeting(b"CON"));
    }

    /// 凭据缓冲擦得干净（离开作用域时走的是同一个 clear）
    #[test]
    fn wipe_clears_buffer() {
        let mut req = Wipe(vec![1, 2, 3, 4]);
        req.clear();
        assert!(req.0.iter().all(|b| *b == 0));
    }
}
