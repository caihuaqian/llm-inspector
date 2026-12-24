//! # capture-core
//!
//! OS Local Capture 的平台无关契约（`docs/05-architecture-decision.md` 契约 3）。
//!
//! 上层（tls-mitm 及以上）只认识本 crate 的类型，**禁止**感知
//! NetworkExtension / pf / WinDivert 等平台实现细节。
//!
//! 依赖方向：本 crate 是链路最上游，不依赖任何兄弟 crate。
//! 两种入口在此统一：
//! - 显式代理入口（Phase 1）：`process = None`，destination 来自 CONNECT——如实，不伪造
//! - 透明入口（Phase 3, B2）：`process = Some(..)`，destination 来自 flow 元数据

use std::net::SocketAddr;
use std::path::PathBuf;

use tokio::io::{AsyncRead, AsyncWrite};

pub mod budget;
pub use budget::{FdBudget, raise_nofile_rlimit};

/// 连接唯一标识（单个 CaptureSession 内单调递增）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId(pub u64);

/// 目标进程身份。字段按能力递减全部可选——获取不到就如实为 None。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub name: Option<String>,
    pub executable: Option<PathBuf>,
}

/// 原始目的地。
///
/// macOS 透明捕获可能拿到**未解析的 hostname**（research/01 §2 Q4），
/// 因此不是所有目的地都能表示为 SocketAddr。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Destination {
    Resolved(SocketAddr),
    Hostname(String, u16),
}

impl Destination {
    pub fn host(&self) -> String {
        match self {
            Destination::Resolved(addr) => addr.ip().to_string(),
            Destination::Hostname(host, _) => host.clone(),
        }
    }

    pub fn port(&self) -> u16 {
        match self {
            Destination::Resolved(addr) => addr.port(),
            Destination::Hostname(_, port) => *port,
        }
    }
}

/// 被捕获连接的字节流。
///
/// 语义（契约 3）：
/// - 读写：`AsyncRead` + `AsyncWrite`
/// - 半关闭：`AsyncWriteExt::shutdown`
/// - 取消：`Drop` 即取消（平台实现负责清理 OS 侧资源）
pub struct CapturedStream(pub Box<dyn AsyncStream>);

/// 内部流抽象：捕获实现交付的双向字节流。
pub trait AsyncStream: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T> AsyncStream for T where T: AsyncRead + AsyncWrite + Send + Unpin {}

impl CapturedStream {
    pub fn new(stream: impl AsyncStream + 'static) -> Self {
        CapturedStream(Box::new(stream))
    }
}

impl AsyncRead for CapturedStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(self.0.as_mut()).poll_read(cx, buf)
    }
}

impl AsyncWrite for CapturedStream {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(self.0.as_mut()).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(self.0.as_mut()).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(self.0.as_mut()).poll_shutdown(cx)
    }
}

/// 一条已被捕获的连接——本契约的中心类型。
pub struct CapturedConnection {
    pub id: ConnectionId,
    /// None = 显式代理入口，或透明入口下归属信息获取失败。均如实。
    pub process: Option<ProcessIdentity>,
    pub source: SocketAddr,
    pub destination: Destination,
    pub stream: CapturedStream,
    /// 81 号 TCP 延迟 open：入口在应用 open 之前已建好的上游 TCP
    /// （对 `Destination` 直连；代理腿=到本机代理的 TCP）。
    /// 观测管道用它做 1:1 上游连接的底层——绝不再发第二次 connect。
    /// None = 入口无预建（CLI/测试/直连回退路径，管道自连）。
    pub preconnected: Option<tokio::net::TcpStream>,
}

/// 捕获过滤（进程维度初筛；请求级识别在解密后由 llm-protocol 负责，见 A11 两级过滤）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureFilter {
    Pid(u32),
    ProcessName(String),
    Any,
}

/// 捕获后端。平台实现（Phase 3 的 capture-macos）与测试桩实现本 trait。
pub trait CaptureBackend {
    /// 启动捕获会话。实现必须排除后端自身的出站连接（回环防护，R05）。
    fn start(
        &self,
        filter: CaptureFilter,
    ) -> impl std::future::Future<Output = anyhow::Result<CaptureSession>> + Send;
}

/// 捕获会话的停止信号（幂等；观察者视角是单次通知）。
pub type CaptureStop = tokio::sync::watch::Sender<bool>;

/// 一次捕获会话（契约 3：事件获取、停止、资源清理）。
///
/// - [`CaptureSession::next_connection`]：逐条取出 OS 交来的连接
/// - `stop` 幂等；`Drop` 时自动触发（后台实现的清理各自监听该信号，
///   平台后端负责恢复系统状态，如隧道下线）
pub struct CaptureSession {
    rx: tokio::sync::mpsc::Receiver<CapturedConnection>,
    stop: CaptureStop,
}

impl CaptureSession {
    pub fn new(rx: tokio::sync::mpsc::Receiver<CapturedConnection>, stop: CaptureStop) -> Self {
        Self { rx, stop }
    }

    /// 取下一条被捕获的连接（会话停止后返回 None）。
    pub async fn next_connection(&mut self) -> Option<CapturedConnection> {
        self.rx.recv().await
    }

    /// 停止捕获（幂等）。
    pub fn stop(&self) {
        let _ = self.stop.send(true);
    }

    pub fn stop_handle(&self) -> CaptureStop {
        self.stop.clone()
    }
}
