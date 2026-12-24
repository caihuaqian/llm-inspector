//! 单条重组连接的消费侧句柄与数据面。
//!
//! 消费者（capture-linux）拿到 [`Incoming`] 后：
//! 1. 对 `dst` 建**唯一一条**上游 TCP（81 号：成功才让应用看到"已连接"）
//! 2. 成功 → `accept()` 放行扣住的 SYN（栈回 SYN-ACK），之后 `stream` 双向读写
//! 3. 失败 → `refuse()` → 栈回 RST——应用拿到与直连一致的连接拒绝
//!
//! 流适配（85 号 P1）：`ReassembledStream` 直接实现 `AsyncRead + AsyncWrite`
//! （waker 槽唤醒，写方向 4MB 软背压），经 `capture-core::CapturedStream`
//! 喂给与 macOS 完全相同的观测管线。

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;

/// 写方向软背压：from_app 积压超过此值时 poll_write 返回 Pending。
const WRITE_BACKPRESSURE: usize = 4 * 1024 * 1024;

/// 新连接事件：SYN 已到、被门控扣住，等消费者裁决。
pub struct Incoming {
    /// 应用侧地址（包的 src）。
    pub src: SocketAddr,
    /// **原始目的地**（IP 头的 dst，绝不重做 DNS——79 号教训）。
    pub dst: SocketAddr,
    /// 包源附带的进程归属（eBPF/WinDivert FLOW 层；测试为 None）。
    pub process: Option<ProcessInfo>,
    gate: Gate,
    stream: ReassembledStream,
    cancel_rx: tokio::sync::watch::Receiver<bool>,
}

impl Incoming {
    pub(crate) fn new(
        src: SocketAddr,
        dst: SocketAddr,
        process: Option<ProcessInfo>,
        gate: Gate,
        stream: ReassembledStream,
        cancel_rx: tokio::sync::watch::Receiver<bool>,
    ) -> Self {
        Incoming {
            src,
            dst,
            process,
            gate,
            stream,
            cancel_rx,
        }
    }

    /// 等待客户端在 SYN 门控完成前主动放弃连接（收到客户端 RST/FIN 或 SocketClose 通知）。
    ///
    /// 仅当客户端显式放弃时返回；若门控正常进入 `accept`/`refuse` 或栈退出但未置取消标志，
    /// 本 future 保持挂起，确保消费者 `tokio::select!` 不会误触发取消分支。
    pub async fn cancelled(&mut self) {
        if *self.cancel_rx.borrow_and_update() {
            return;
        }
        while self.cancel_rx.changed().await.is_ok() {
            if *self.cancel_rx.borrow() {
                return;
            }
        }
        std::future::pending::<()>().await
    }

    /// 非阻塞检查客户端是否已放弃该门控连接。
    pub fn is_cancelled(&self) -> bool {
        *self.cancel_rx.borrow()
    }

    /// 上游建连成功：放行 SYN（栈立即回 SYN-ACK），返回可读写的应用侧流。
    pub fn accept(self) -> ReassembledStream {
        self.gate.open();
        self.stream
    }

    /// 上游建连失败：回 RST（应用拿到与直连一致的连接拒绝）。
    pub fn refuse(self) {
        self.gate.refuse();
    }
}

/// 进程归属（由平台包源随包附带）。
#[derive(Debug, Clone)]
pub struct ProcessInfo {
    pub pid: u32,
    pub path: String,
}

/// 裁决通道（消费者 → 栈循环；无界——裁决绝不能因背压丢失）。
#[derive(Clone)]
pub(crate) struct Gate {
    tx: mpsc::UnboundedSender<super::stack::ConnCmd>,
    tuple: (SocketAddr, SocketAddr),
}

impl Gate {
    pub(crate) fn new(
        tx: mpsc::UnboundedSender<super::stack::ConnCmd>,
        tuple: (SocketAddr, SocketAddr),
    ) -> Self {
        Gate { tx, tuple }
    }

    fn open(&self) {
        let _ = self
            .tx
            .send(super::stack::ConnCmd::Accept(self.tuple, true));
    }

    fn refuse(&self) {
        let _ = self
            .tx
            .send(super::stack::ConnCmd::Accept(self.tuple, false));
    }
}

/// 连接共享状态（栈循环与消费侧各持一端）。
pub(crate) struct ConnShared {
    /// 栈 → 应用：收到的字节块
    pub to_app: Mutex<VecDeque<Vec<u8>>>,
    /// 应用 → 栈：待发字节（栈 poll 时取走进 smoltcp 发送缓冲）
    pub from_app: Mutex<VecDeque<Vec<u8>>>,
    /// from_app 积压字节数（写背压用）
    pub from_app_bytes: AtomicUsize,
    /// 应用已半关（写端关闭 → 栈发 FIN）
    pub app_eof: AtomicBool,
    /// 栈侧已收 FIN/RST（to_app 读尽后表现为 EOF）
    pub stack_fin: AtomicBool,
    /// 连接已被 RST/错误终结
    pub dead: AtomicBool,
    /// 读方向等待者（poll_read 注册；栈推数据/置 fin/置 dead 时唤醒）
    read_waker: Mutex<Option<Waker>>,
    /// 写方向等待者（poll_write 背压时注册；栈排空 from_app 时唤醒）
    write_waker: Mutex<Option<Waker>>,
}

impl ConnShared {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(ConnShared {
            to_app: Mutex::new(VecDeque::new()),
            from_app: Mutex::new(VecDeque::new()),
            from_app_bytes: AtomicUsize::new(0),
            app_eof: AtomicBool::new(false),
            stack_fin: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            read_waker: Mutex::new(None),
            write_waker: Mutex::new(None),
        })
    }

    /// 唤醒读等待者（数据到达/EOF/重置）。
    pub(crate) fn wake_read(&self) {
        if let Some(w) = self.read_waker.lock().unwrap().take() {
            w.wake();
        }
    }

    /// 唤醒写等待者（背压释放）。
    pub(crate) fn wake_write(&self) {
        if let Some(w) = self.write_waker.lock().unwrap().take() {
            w.wake();
        }
    }

    /// 唤醒全部等待者（终结类事件）。
    pub(crate) fn wake_all(&self) {
        self.wake_read();
        self.wake_write();
    }
}

/// 应用侧 TCP 流：`AsyncRead + AsyncWrite`（管线直连）+ chunk 式 async 读（测试）。
pub struct ReassembledStream {
    shared: Arc<ConnShared>,
    /// drop → app_eof（写端关闭语义）
    _guard: EofGuard,
}

struct EofGuard(Arc<ConnShared>);

impl Drop for EofGuard {
    fn drop(&mut self) {
        self.0.app_eof.store(true, Ordering::SeqCst);
        self.0.wake_all();
    }
}

#[derive(Debug)]
pub enum ReadOutcome {
    Data(Vec<u8>),
    /// 对端 FIN（数据已读尽）
    Fin,
    /// 连接被 RST
    Reset,
}

impl ReassembledStream {
    pub(crate) fn new(shared: Arc<ConnShared>) -> Self {
        let guard = EofGuard(Arc::clone(&shared));
        ReassembledStream {
            shared,
            _guard: guard,
        }
    }

    /// chunk 式异步读（测试用；注意不与 `AsyncReadExt::read` 同名——固有方法会遮蔽 trait）。
    pub async fn read_chunk(&mut self) -> anyhow::Result<ReadOutcome> {
        loop {
            loop {
                let Some(chunk) = self.shared.to_app.lock().unwrap().pop_front() else {
                    break;
                };
                if !chunk.is_empty() {
                    return Ok(ReadOutcome::Data(chunk));
                }
            }
            if self.shared.dead.load(Ordering::SeqCst) {
                return Ok(ReadOutcome::Reset);
            }
            if self.shared.stack_fin.load(Ordering::SeqCst) {
                return Ok(ReadOutcome::Fin);
            }
            let shared = Arc::clone(&self.shared);
            std::future::poll_fn(move |cx| {
                // 先注册后复查，避免丢失唤醒
                let mut slot = shared.read_waker.lock().unwrap();
                let again = shared.to_app.lock().unwrap().front().is_some()
                    || shared.dead.load(Ordering::SeqCst)
                    || shared.stack_fin.load(Ordering::SeqCst);
                if again {
                    return Poll::Ready(());
                }
                *slot = Some(cx.waker().clone());
                Poll::Pending
            })
            .await;
        }
    }

    /// 写数据（进 from_app 队列，栈 poll 取走；受软背压约束）。
    pub async fn write(&mut self, buf: Vec<u8>) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;
        self.write_all(&buf).await?;
        Ok(())
    }

    /// 半关：应用侧发 FIN（写端关闭，读端仍可用）。drop 也有同效。
    pub fn shutdown_write(&mut self) {
        self.shared.app_eof.store(true, Ordering::SeqCst);
        self.shared.wake_all();
    }
}

impl AsyncRead for ReassembledStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let shared = &self.shared;
        // ① 队列里有数据：尽量灌满 buf（跨 chunk 拼接；残余回队头）
        {
            let mut queue = shared.to_app.lock().unwrap();
            let mut filled = false;
            while let Some(front) = queue.front() {
                let room = buf.remaining();
                if room == 0 {
                    break;
                }
                if front.len() <= room {
                    let chunk = queue.pop_front().unwrap();
                    buf.put_slice(&chunk);
                    filled = true;
                } else {
                    let take = room.min(front.len());
                    let mut chunk = queue.pop_front().unwrap();
                    buf.put_slice(&chunk[..take]);
                    queue.push_front(chunk.split_off(take));
                    filled = true;
                    break;
                }
            }
            if filled {
                return Poll::Ready(Ok(()));
            }
        }
        // ② 无数据：终结态判定（先 fin 后 dead——FIN 后到达的数据已不可能）
        if shared.dead.load(Ordering::SeqCst) {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "重组连接已被重置",
            )));
        }
        if shared.stack_fin.load(Ordering::SeqCst) {
            return Poll::Ready(Ok(())); // EOF（数据已读尽）
        }
        // ③ 注册 waker 后复查（防丢失唤醒），再 Pending
        {
            let mut slot = shared.read_waker.lock().unwrap();
            let again = shared.to_app.lock().unwrap().front().is_some()
                || shared.dead.load(Ordering::SeqCst)
                || shared.stack_fin.load(Ordering::SeqCst);
            if again {
                return Poll::Ready(Ok(()));
            }
            *slot = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}

impl AsyncWrite for ReassembledStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let shared = &self.shared;
        if shared.dead.load(Ordering::SeqCst) {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "重组连接已被重置",
            )));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        // 软背压：积压超限时等栈排空（注册后复查，防丢唤醒）
        if shared.from_app_bytes.load(Ordering::SeqCst) >= WRITE_BACKPRESSURE {
            let mut slot = shared.write_waker.lock().unwrap();
            if shared.from_app_bytes.load(Ordering::SeqCst) >= WRITE_BACKPRESSURE {
                *slot = Some(cx.waker().clone());
                return Poll::Pending;
            }
        }
        let n = buf.len();
        // 入队和计数必须在同一把锁下完成，栈线程才能按实际发送量扣减。
        let chunk = buf.to_vec();
        let mut queue = shared.from_app.lock().unwrap();
        queue.push_back(chunk);
        shared.from_app_bytes.fetch_add(n, Ordering::SeqCst);
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(())) // 队列写即达（可靠传输由栈保证）
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.shutdown_write();
        Poll::Ready(Ok(()))
    }
}
