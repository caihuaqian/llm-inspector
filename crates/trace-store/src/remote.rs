//! 75 号 Phase 1：观测存储跨进程化（sysext → agent）。
//!
//! 分体：sysext 不再写 sqlite/样本——StoreEvent 经 unix socket 帧发给
//! agent 进程（`llm-inspector agent`），agent 侧复用整套本地 Store 落库。
//!
//! 平台红线（[[cross-platform-strategy]]）：帧编解码器写在泛型
//! AsyncRead/AsyncWrite 上——UDS（macOS/Linux）与 Named Pipe（Windows）
//! 双双适用；本文件只实现 UDS 传输，其他平台的"获取流"另起小模块。
//!
//! 发送端纪律（第零原则）：**有界队列 + 满则丢观测**——丢观测不丢转发。
//! agent 断连：自动重连（2s 间隔），断连期间事件丢弃并计数。

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};

use crate::store::{Store, StoreConfig, StoreEvent, UnknownPolicy};

/// 帧类型（跨平台统一协议：[4B LE 长度][1B 类型][payload]）
mod frame {
    pub const STORE_EVENT: u8 = 0x01;

    /// 编码一帧（payload 前加 5 字节头）
    pub fn encode(kind: u8, payload: &[u8]) -> Vec<u8> {
        let len = payload.len() as u32;
        let mut buf = Vec::with_capacity(5 + payload.len());
        buf.extend_from_slice(&len.to_le_bytes());
        buf.push(kind);
        buf.extend_from_slice(payload);
        buf
    }

    /// 从流读一帧（阻塞语义；泛型——UDS/Named Pipe/测试管道通吃）
    pub fn decode<R: std::io::Read>(r: &mut R) -> std::io::Result<Option<(u8, Vec<u8>)>> {
        let mut head = [0u8; 5];
        match r.read_exact(&mut head) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let len = u32::from_le_bytes(head[..4].try_into().unwrap()) as usize;
        if len > 64 * 1024 * 1024 {
            return Err(std::io::Error::other("帧超 64MB 上限"));
        }
        let mut payload = vec![0u8; len];
        r.read_exact(&mut payload)?;
        Ok(Some((head[4], payload)))
    }
}

/// agent socket 默认路径（data_dir 下）
pub fn agent_socket_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("agent.sock")
}

/// sysext 侧的远程 Store 句柄——API 面与本地 Store 对齐（send /
/// set_samples_cfg / unknown_policy / blobs_dir），观察侧代码无感切换。
pub struct RemoteStore {
    tx: std_mpsc::SyncSender<StoreEvent>,
    /// 策略嗅探：SetSamplesCfg 经过 send 时顺手记下（full_mode_snapshot 判定用）
    policy: Arc<Mutex<UnknownPolicy>>,
    pub blobs_dir: std::path::PathBuf,
    dropped: Arc<AtomicU64>,
}

impl Clone for RemoteStore {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            policy: Arc::clone(&self.policy),
            blobs_dir: self.blobs_dir.clone(),
            dropped: Arc::clone(&self.dropped),
        }
    }
}

impl RemoteStore {
    /// 连 agent（data_dir/agent.sock）。连不上返回 None（调用方回退本地 Store）。
    #[cfg(unix)]
    pub fn connect(data_dir: &Path) -> Option<Self> {
        let path = agent_socket_path(data_dir);
        // sysext 的 blobs 直写本地目录（内容寻址，与 agent 共目录不冲突）
        let blobs_dir = data_dir.join("blobs");
        let _ = std::fs::create_dir_all(&blobs_dir);
        let stream = std::os::unix::net::UnixStream::connect(&path).ok()?;
        let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
        let (tx, rx) = std_mpsc::sync_channel::<StoreEvent>(4096);
        let dropped = Arc::new(AtomicU64::new(0));
        let writer_dropped = Arc::clone(&dropped);
        std::thread::Builder::new()
            .name("lis-remote-store".into())
            .spawn(move || writer_loop(stream, path, rx, writer_dropped))
            .ok()?;
        Some(RemoteStore {
            tx,
            policy: Arc::new(Mutex::new(UnknownPolicy::Sample)),
            blobs_dir,
            dropped,
        })
    }

    #[cfg(not(unix))]
    pub fn connect(_data_dir: &Path) -> Option<Self> {
        None
    }

    pub fn send(&self, ev: StoreEvent) {
        if let StoreEvent::SetSamplesCfg(cfg) = &ev {
            if let Ok(mut g) = self.policy.lock() {
                *g = cfg.policy;
            }
        }
        if self.tx.try_send(ev).is_err() {
            // 有界队列满：丢观测不丢转发（第零原则）
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn unknown_policy(&self) -> UnknownPolicy {
        *self.policy.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_samples_cfg(&self, cfg: crate::store::SamplesCfg) {
        self.send(StoreEvent::SetSamplesCfg(Box::new(cfg)));
    }

    pub fn dropped_events(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// 发送线程：序列化 → 帧 → socket；断连重连（2s），断连期丢弃
#[cfg(unix)]
fn writer_loop(
    initial: std::os::unix::net::UnixStream,
    path: std::path::PathBuf,
    rx: std_mpsc::Receiver<StoreEvent>,
    dropped: Arc<AtomicU64>,
) {
    use std::io::Write;
    use std::time::{Duration, Instant};
    let mut stream = Some(initial);
    let mut retry_at = Instant::now();
    let mut latest_cfg = None;
    loop {
        if stream.is_none() && Instant::now() >= retry_at {
            if let Ok(mut connected) = std::os::unix::net::UnixStream::connect(&path) {
                let _ = connected.set_write_timeout(Some(Duration::from_secs(2)));
                let restored = latest_cfg.as_ref().is_none_or(|cfg| {
                    serde_json::to_vec(cfg).ok().is_some_and(|p| {
                        connected
                            .write_all(&frame::encode(frame::STORE_EVENT, &p))
                            .is_ok()
                    })
                });
                if restored {
                    stream = Some(connected);
                }
            }
            retry_at = Instant::now() + Duration::from_secs(2);
        }
        let ev = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(ev) => ev,
            Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std_mpsc::RecvTimeoutError::Disconnected) => return,
        };
        if let StoreEvent::SetSamplesCfg(cfg) = &ev {
            latest_cfg = Some(StoreEvent::SetSamplesCfg(cfg.clone()));
        }
        let sent = stream.as_mut().is_some_and(|s| {
            serde_json::to_vec(&ev)
                .ok()
                .is_some_and(|p| s.write_all(&frame::encode(frame::STORE_EVENT, &p)).is_ok())
        });
        if !sent {
            dropped.fetch_add(1, Ordering::Relaxed);
            stream = None;
        }
    }
}

/// agent 侧服务：监听 socket，收帧 → StoreEvent → 本地 Store。
/// 一个 agent 服务一个 sysext（单客户端循环 accept）。
#[cfg(unix)]
pub fn serve_agent(data_dir: &Path) -> anyhow::Result<()> {
    let path = agent_socket_path(data_dir);
    let _ = std::fs::remove_file(&path); // 旧 socket 残留
    let listener = std::os::unix::net::UnixListener::bind(&path)?;
    // 权限：同用户可连（root 的 sysext 也能）
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660));
    }
    let cfg = StoreConfig {
        unknown_policy: Some(UnknownPolicy::Sample),
        ..Default::default()
    };
    let store = Store::open_with(data_dir, cfg)?;
    println!("agent: listening on {}", path.display());
    for conn in listener.incoming() {
        let Ok(mut conn) = conn else { continue };
        println!("agent: sysext connected");
        loop {
            match frame::decode(&mut conn) {
                Ok(Some((kind, payload))) => {
                    if kind != frame::STORE_EVENT {
                        continue; // 未来控制消息等
                    }
                    match serde_json::from_slice::<StoreEvent>(&payload) {
                        Ok(ev) => store.send(ev),
                        Err(e) => eprintln!("agent: 帧解析失败 {e}"),
                    }
                }
                Ok(None) => {
                    println!("agent: sysext disconnected");
                    break;
                }
                Err(e) => {
                    eprintln!("agent: 读帧错误 {e}");
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn serve_agent(_data_dir: &Path) -> anyhow::Result<()> {
    let _ = frame::STORE_EVENT;
    let _ = frame::encode;
    let _ = frame::decode::<std::io::Empty>;
    anyhow::bail!("serve_agent UDS 服务仅用于 Unix 平台")
}

/// 75 号 Phase 1：Store 端点切换器——观察侧代码只持有这个，
/// agent 在（socket 可连）→ Remote（观测落 agent 进程）；
/// agent 不在 → Local（回退现状，零回归）。API 面与 Store 对齐。
pub enum StoreEndpoint {
    Local(Store),
    Remote(RemoteStore),
}

impl Clone for StoreEndpoint {
    fn clone(&self) -> Self {
        match self {
            StoreEndpoint::Local(s) => StoreEndpoint::Local(s.clone()),
            StoreEndpoint::Remote(r) => StoreEndpoint::Remote(r.clone()),
        }
    }
}

impl StoreEndpoint {
    /// data_dir：先试 Remote，连不上退 Local
    pub fn open_with_fallback(data_dir: &Path, cfg: StoreConfig) -> anyhow::Result<Self> {
        if let Some(r) = RemoteStore::connect(data_dir) {
            println!("store: REMOTE 模式（agent 已连接，观测数据出 sysext）");
            return Ok(StoreEndpoint::Remote(r));
        }
        println!("store: LOCAL 模式（无 agent，回退进程内落库）");
        Ok(StoreEndpoint::Local(Store::open_with(data_dir, cfg)?))
    }

    pub fn send(&self, ev: StoreEvent) {
        match self {
            StoreEndpoint::Local(s) => s.send(ev),
            StoreEndpoint::Remote(r) => r.send(ev),
        }
    }

    pub fn unknown_policy(&self) -> UnknownPolicy {
        match self {
            StoreEndpoint::Local(s) => s.unknown_policy(),
            StoreEndpoint::Remote(r) => r.unknown_policy(),
        }
    }

    pub fn set_samples_cfg(&self, cfg: crate::store::SamplesCfg) {
        match self {
            StoreEndpoint::Local(s) => s.set_samples_cfg(cfg),
            StoreEndpoint::Remote(r) => r.set_samples_cfg(cfg),
        }
    }

    pub fn blobs_dir(&self) -> std::path::PathBuf {
        match self {
            StoreEndpoint::Local(s) => s.blobs_dir.clone(),
            StoreEndpoint::Remote(r) => r.blobs_dir.clone(),
        }
    }

    /// 排空本地写线程（测试用；Remote 模式无操作——发送线程随进程）
    pub fn close(&mut self) {
        if let StoreEndpoint::Local(s) = self {
            s.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::net::{UnixListener, UnixStream};
    #[cfg(unix)]
    use std::time::{Duration, Instant};

    fn cfg() -> crate::store::SamplesCfg {
        crate::store::SamplesCfg {
            policy: UnknownPolicy::Full,
            redact: true,
            record_host: Some("example.test".into()),
        }
    }

    #[cfg(unix)]
    #[test]
    fn remote_policy_is_sent_and_shared_between_clones() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let listener = UnixListener::bind(agent_socket_path(dir.path())).unwrap();
        let remote = RemoteStore::connect(dir.path()).unwrap();
        let other = remote.clone();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        remote.set_samples_cfg(cfg());
        assert!(matches!(other.unknown_policy(), UnknownPolicy::Full));
        let (_, payload) = frame::decode(&mut peer).unwrap().unwrap();
        match serde_json::from_slice::<StoreEvent>(&payload).unwrap() {
            StoreEvent::SetSamplesCfg(c) => {
                assert!(c.redact);
                assert_eq!(c.record_host.as_deref(), Some("example.test"));
            }
            _ => panic!("expected configuration frame"),
        }
    }

    #[test]
    fn local_policy_hot_update_is_visible_to_observer_clones() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let observer = store.clone();
        store.set_samples_cfg(cfg());
        assert!(matches!(observer.unknown_policy(), UnknownPolicy::Full));
        drop(observer);
        store.close();
    }

    #[cfg(unix)]
    #[test]
    fn reconnect_survives_idle_uses_original_path_and_restores_policy() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = agent_socket_path(dir.path());
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (initial, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (tx, rx) = std_mpsc::sync_channel(16);
        let dropped = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&dropped);
        let worker = std::thread::spawn(move || writer_loop(initial, path, rx, count));
        tx.send(StoreEvent::SetSamplesCfg(Box::new(cfg()))).unwrap();
        frame::decode(&mut peer).unwrap().unwrap();
        peer.shutdown(std::net::Shutdown::Both).unwrap();
        drop(peer);
        tx.send(StoreEvent::SessionEnd {
            runtime_keys: vec!["before-reconnect".into()],
            ts_end: 1,
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut reconnected = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "sender did not reconnect");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept: {e}"),
            }
        };
        reconnected.set_nonblocking(false).unwrap();
        reconnected
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let (_, restored) = frame::decode(&mut reconnected).unwrap().unwrap();
        assert!(matches!(
            serde_json::from_slice::<StoreEvent>(&restored).unwrap(),
            StoreEvent::SetSamplesCfg(_)
        ));
        // 写入失败后通道暂时空闲，发送线程也必须继续等待后续事件。
        std::thread::sleep(Duration::from_millis(150));
        tx.send(StoreEvent::SessionEnd {
            runtime_keys: vec!["after-reconnect".into()],
            ts_end: 2,
        })
        .unwrap();
        let (_, payload) = frame::decode(&mut reconnected).unwrap().unwrap();
        assert!(matches!(
            serde_json::from_slice::<StoreEvent>(&payload).unwrap(),
            StoreEvent::SessionEnd { ts_end: 2, .. }
        ));
        assert!(dropped.load(Ordering::Relaxed) >= 1);
        drop(tx);
        worker.join().unwrap();
    }
}
