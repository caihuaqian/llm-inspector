//! # capture-spike
//!
//! 研发用捕获后端（10 号）：直接消费 **mitmproxy macOS 扩展** 的 unix socket IPC，
//! 把每个被捕获的 flow 包装成 `CapturedConnection`（契约 3）。
//!
//! - 数据路径与 refs/mitmproxy_rs `src/packet_sources/macos.rs` 同构（research/01）
//! - wire 协议见 [`ipc`]（真实扩展上验证过的手工编解码）
//! - TCP 握手后为裸字节；UDP flow 不在本后端消费范围（LLM 场景 TCP only）
//! - 产品后端（15 号 B2：自有 Swift 壳 + Rust staticlib）实现同一
//!   `CaptureBackend` trait，管道无差别——这是 R04 验收项的落地
//!
//! 使用前提（研发环境）：/Applications 下有签好名的 Mitmproxy Redirector.app
//!（scratch/gate0-spike/redirector-lo @ v2.1，含显式 loopback 规则），
//! 且 `systemextensionsctl developer on`。

pub mod ipc;

use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use anyhow::Context;
use anyhow::{Result, anyhow};
#[cfg(unix)]
use llm_inspector_capture_core::{
    CapturedStream, ConnectionId, Destination, ProcessIdentity,
};
use llm_inspector_capture_core::{CaptureBackend, CaptureFilter, CaptureSession, CapturedConnection};
#[cfg(unix)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

pub struct SpikeBackend {
    /// unix socket 路径（必须位于 /tmp/，宿主 app 会检查前缀）。
    pub socket_path: PathBuf,
    /// 宿主 app 可执行文件路径（用于拉起扩展重连）。
    pub redirector_app: PathBuf,
}

impl SpikeBackend {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        SpikeBackend {
            socket_path: socket_path.into(),
            redirector_app: PathBuf::from(
                "/Applications/Mitmproxy Redirector.app/Contents/MacOS/Mitmproxy Redirector",
            ),
        }
    }

    /// 默认研发路径。
    pub fn default_socket() -> PathBuf {
        PathBuf::from("/tmp/mitmproxy-spike")
    }
}

#[cfg(unix)]
fn filter_actions(filter: &CaptureFilter) -> Vec<String> {
    match filter {
        CaptureFilter::Pid(pid) => vec![pid.to_string()],
        CaptureFilter::ProcessName(name) => vec![name.clone()],
        // provider 语义（InterceptConf.swift）：defaultAction = actions[0] 是否 "!" 开头；
        // 空列表会让 provider 越界且默认不拦。拦一切 = 排除一个不存在的进程名。
        CaptureFilter::Any => vec!["!#lis-none#".to_string()],
    }
}

#[cfg(not(unix))]
impl CaptureBackend for SpikeBackend {
    async fn start(&self, _filter: CaptureFilter) -> Result<CaptureSession> {
        Err(anyhow!("SpikeBackend 仅用于 macOS/Unix 研发环境"))
    }
}

#[cfg(unix)]
impl CaptureBackend for SpikeBackend {
    async fn start(&self, filter: CaptureFilter) -> Result<CaptureSession> {
        // 双实例防呆（2026-12-05 事故）：旧实例活着时，两边的 File::create 会互踩
        // traces.jsonl / sqlite。socket 能连上 = 有活实例 → 拒启。
        if tokio::net::UnixStream::connect(&self.socket_path)
            .await
            .is_ok()
        {
            anyhow::bail!(
                "已有 capture 实例在运行（{} 可连通）。请先停止旧实例：\
                 pkill -x llm-inspector，或 bash scripts/lis-off.sh",
                self.socket_path.display()
            );
        }
        let _ = std::fs::remove_file(&self.socket_path);
        let listener = UnixListener::bind(&self.socket_path)
            .with_context(|| format!("绑定 {} 失败", self.socket_path.display()))?;

        // 拉起宿主 app：激活（或重连）扩展，控制通道会连到我们的 socket
        let status = tokio::process::Command::new(&self.redirector_app)
            .arg(&self.socket_path)
            .status()
            .await
            .context("启动 Mitmproxy Redirector.app 失败")?;
        if !status.success() {
            return Err(anyhow!("redirector app 退出码异常: {status:?}"));
        }

        // 第一条连接 = 控制通道；5s 内必须出现
        let mut control =
            tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                .await
                .context("等待扩展控制通道超时")?
                .context("控制通道 accept 失败")?
                .0;

        let actions = filter_actions(&filter);
        let conf = ipc::encode_intercept_conf(&actions);
        send_frame(&mut control, &conf)
            .await
            .context("下发 InterceptConf 失败")?;
        tracing::info!(?actions, socket = %self.socket_path.display(), "SpikeBackend 已启动，过滤规则已下发");
        // 控制通道保持打开（扩展侧持续读取；关闭会导致隧道下线）
        tokio::spawn(hold_control(control));

        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let next_id = Arc::new(AtomicU64::new(1));

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => {
                        tracing::info!("SpikeBackend 停止：关闭监听（系统网络状态由扩展自恢复）");
                        break;
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { continue };
                        let tx2 = tx.clone();
                        let next = Arc::clone(&next_id);
                        tokio::spawn(async move {
                            if let Some(FlowOutcome::Tcp(conn)) = handle_flow(stream, next).await {
                                let _ = tx2.send(conn).await;
                            }
                        });
                    }
                }
            }
        });

        Ok(CaptureSession::new(rx, stop_tx))
    }
}

#[cfg(unix)]
async fn hold_control(mut control: UnixStream) {
    // 挂住控制通道直到对端关闭（扩展停止）
    let mut sink = [0u8; 512];
    loop {
        match control.read(&mut sink).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    tracing::debug!("控制通道关闭");
}

#[cfg(unix)]
async fn send_frame(stream: &mut UnixStream, payload: &[u8]) -> std::io::Result<()> {
    stream
        .write_all(&(payload.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(payload).await
}

#[cfg(unix)]
async fn read_frame(stream: &mut UnixStream) -> std::io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match stream.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

/// flow 处理结果：TCP 交给管道；UDP 在本函数内直通完毕（v1 不观测，如实）。
pub enum FlowOutcome {
    Tcp(CapturedConnection),
    Passthrough,
}

/// 每条 flow 连接：读 NewFlow 握手 → TCP 产出 CapturedConnection / UDP 直通中继。
#[cfg(unix)]
async fn handle_flow(mut stream: UnixStream, next_id: Arc<AtomicU64>) -> Option<FlowOutcome> {
    let frame = match read_frame(&mut stream).await {
        Ok(Some(f)) => f,
        _ => return None,
    };
    let flow = ipc::decode_new_flow(&frame)?;

    match flow {
        ipc::NewFlow::Tcp {
            host,
            port,
            pid,
            process_name,
        } => tcp_connection(host, port, pid, process_name, stream, next_id).map(FlowOutcome::Tcp),
        ipc::NewFlow::Udp { .. } => {
            udp_relay(stream).await;
            Some(FlowOutcome::Passthrough)
        }
    }
}

#[cfg(unix)]
fn tcp_connection(
    host: String,
    port: u32,
    pid: Option<u32>,
    process_name: Option<String>,
    stream: UnixStream,
    next_id: Arc<AtomicU64>,
) -> Option<CapturedConnection> {
    let id = ConnectionId(next_id.fetch_add(1, Ordering::Relaxed));
    let process = pid.map(|pid| ProcessIdentity {
        pid,
        name: process_name.clone(),
        executable: process_name.map(PathBuf::from),
    });
    let destination = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => Destination::Resolved(std::net::SocketAddr::new(ip, port as u16)),
        Err(_) => Destination::Hostname(host.clone(), port as u16),
    };
    tracing::debug!(id = id.0, dest = %host, port, ?pid, "SpikeBackend: TCP 新连接");
    Some(CapturedConnection {
        id,
        process,
        source: "127.0.0.1:0".parse().unwrap(),
        destination,
        stream: CapturedStream::new(stream),
        preconnected: None,
    })
}

/// UDP 请求-响应直通（DNS 场景足够；scratch listener 验证过的模式）。
#[cfg(unix)]
async fn udp_relay(mut stream: UnixStream) {
    let socket = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut buf = [0u8; 4096];
    loop {
        let frame = match read_frame(&mut stream).await {
            Ok(Some(f)) => f,
            _ => break,
        };
        let Some((data, host, port)) = ipc::decode_udp_packet(&frame) else {
            continue;
        };
        let raddr = format!("{host}:{port}");
        if socket.send_to(&data, &raddr).await.is_err() {
            continue;
        }
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            socket.recv_from(&mut buf),
        )
        .await
        {
            Ok(Ok((n, peer))) => {
                let resp =
                    ipc::encode_udp_packet(&buf[..n], &peer.ip().to_string(), peer.port() as u32);
                if write_frame(&mut stream, &resp).await.is_err() {
                    break;
                }
            }
            _ => tracing::debug!(%raddr, "UDP 无响应，丢包"),
        }
    }
}

#[cfg(unix)]
async fn write_frame(stream: &mut UnixStream, payload: &[u8]) -> std::io::Result<()> {
    stream
        .write_all(&(payload.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(payload).await
}
