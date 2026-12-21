//! 每条被捕获连接使用独立的双向传输通道，仅建立连接的握手使用帧编码。
//! 应用字节保持正常的流式背压和半关闭语义。
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const OPEN_FLOW: u8 = 3;
pub const ACCEPTED: u8 = 4;
/// 81 号：agent 对 OrigAddr 的真实建连失败——扩展收到后不 open（应用
/// 看到与直连一致的连接失败）。payload = 失败原因（仅诊断用）。
pub const REJECTED: u8 = 5;
pub const MAX_METADATA: usize = 64 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub struct FlowOpen {
    pub flow: u64,
    pub pid: u32,
    pub process_path: Option<String>,
    pub source: std::net::SocketAddr,
    pub host: String,
    pub port: u16,
}

pub fn socket_path(dir: &Path) -> PathBuf {
    dir.join("agent-flow.sock")
}

/// Windows Named Pipe 名称：基于规范化 `data_dir` 计算稳定 64 位散列，
/// 既允许同一机器多个隔离测试目录并发运行，也保证普通用户宿主与提权捕获前端推导出同一端点。
pub fn pipe_name(dir: &Path) -> String {
    let resolved = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let norm = resolved
        .to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase();
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in norm.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!(r"\\.\pipe\lis-agent-flow-{hash:016x}")
}

#[cfg(unix)]
pub struct IpcListener {
    inner: tokio::net::UnixListener,
}

#[cfg(unix)]
impl IpcListener {
    pub fn bind(dir: &Path) -> io::Result<Self> {
        let path = socket_path(dir);
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        let inner = tokio::net::UnixListener::bind(&path)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self { inner })
    }

    pub async fn accept(&mut self) -> io::Result<tokio::net::UnixStream> {
        let (stream, _) = self.inner.accept().await?;
        Ok(stream)
    }
}

#[cfg(unix)]
pub async fn connect_endpoint(dir: &Path) -> io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(socket_path(dir)).await
}

#[cfg(windows)]
pub struct IpcListener {
    name: String,
    next: tokio::net::windows::named_pipe::NamedPipeServer,
}

#[cfg(windows)]
impl IpcListener {
    pub fn bind(dir: &Path) -> io::Result<Self> {
        let name = pipe_name(dir);
        let next = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .in_buffer_size(65536)
            .out_buffer_size(65536)
            .create(&name)?;
        Ok(Self { name, next })
    }

    /// Cancel-safe inside `tokio::select!`: only `.connect().await` suspends;
    /// replacement instance is pre-created immediately after a client attaches.
    pub async fn accept(
        &mut self,
    ) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        self.next.connect().await?;
        let replacement = tokio::net::windows::named_pipe::ServerOptions::new()
            .reject_remote_clients(true)
            .in_buffer_size(65536)
            .out_buffer_size(65536)
            .create(&self.name)?;
        Ok(std::mem::replace(&mut self.next, replacement))
    }
}

#[cfg(windows)]
pub async fn connect_endpoint(
    dir: &Path,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    let name = pipe_name(dir);
    let mut attempts = 0u32;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(&name) {
            Ok(client) => return Ok(client),
            // ERROR_PIPE_BUSY = 231
            Err(e) if e.raw_os_error() == Some(231) && attempts < 100 => {
                attempts += 1;
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            Err(e) => return Err(e),
        }
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(
    stream: &mut W,
    kind: u8,
    payload: &[u8],
) -> io::Result<()> {
    if payload.len() > MAX_METADATA {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC metadata too large",
        ));
    }
    stream
        .write_all(&(payload.len() as u32).to_le_bytes())
        .await?;
    stream.write_u8(kind).await?;
    stream.write_all(payload).await?;
    stream.flush().await
}

pub async fn read_frame<R: AsyncRead + Unpin>(stream: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let len = stream.read_u32_le().await? as usize;
    if len > MAX_METADATA {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC metadata too large",
        ));
    }
    let kind = stream.read_u8().await?;
    let mut payload = vec![0; len];
    stream.read_exact(&mut payload).await?;
    Ok((kind, payload))
}

pub async fn open_flow<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    meta: &FlowOpen,
) -> io::Result<()> {
    let payload = serde_json::to_vec(meta).map_err(io::Error::other)?;
    write_frame(stream, OPEN_FLOW, &payload).await?;
    let (kind, body) = read_frame(stream).await?;
    if kind == REJECTED {
        // agent 对 OrigAddr 的建连失败——调用方（扩展）不得重试/兜底（1:1）
        let reason = String::from_utf8_lossy(&body).into_owned();
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("agent rejected flow: {reason}"),
        ));
    }
    if kind != ACCEPTED || !body.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "agent rejected flow",
        ));
    }
    Ok(())
}

pub async fn receive_flow<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<FlowOpen> {
    let (kind, payload) = read_frame(stream).await?;
    if kind != OPEN_FLOW {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected flow metadata",
        ));
    }
    let meta: FlowOpen = serde_json::from_slice(&payload).map_err(io::Error::other)?;
    if meta.host.is_empty() || meta.port == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid destination",
        ));
    }
    Ok(meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn handshake_keeps_following_bytes_and_half_close() {
        let (mut a, mut b) = tokio::io::duplex(16);
        let server = tokio::spawn(async move {
            let meta = receive_flow(&mut b).await.unwrap();
            assert_eq!(meta.host, "localhost");
            write_frame(&mut b, ACCEPTED, &[]).await.unwrap();
            let mut bytes = Vec::new();
            b.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(bytes, b"request");
            b.write_all(b"response").await.unwrap();
            b.shutdown().await.unwrap();
        });
        let meta = FlowOpen {
            flow: 1,
            pid: 42,
            process_path: None,
            source: "127.0.0.1:1".parse().unwrap(),
            host: "localhost".into(),
            port: 443,
        };
        open_flow(&mut a, &meta).await.unwrap();
        a.write_all(b"request").await.unwrap();
        a.shutdown().await.unwrap();
        let mut result = Vec::new();
        a.read_to_end(&mut result).await.unwrap();
        assert_eq!(result, b"response");
        server.await.unwrap();
    }
    #[tokio::test]
    async fn rejects_oversized_frame_before_allocating() {
        let mut bytes = &b"\xff\xff\xff\xff"[..];
        assert_eq!(
            read_frame(&mut bytes).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
