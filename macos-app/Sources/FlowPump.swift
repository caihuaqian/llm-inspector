// TCP flow ↔ socketpair fd 纯非阻塞事件驱动字节泵（111 号 §3.2）。
// 严守 1:1 透明捕获三大不变量：
// 1. 绝不在 NEProvider 内部串行队列或 GCD 线程上执行阻塞 I/O（O_NONBLOCK + kqueue DispatchSource）；
// 2. 双向严格 1-Chunk 在途（1-chunk in-flight），端到端如实传导 TCP 接收窗口背压，零假窗口囤积；
// 3. 双向独立半关闭（Half-Close FIN）与错误保真（RST → peerReset，干净 EOF → nil）。
import Darwin
import Foundation
import NetworkExtension
import OSLog

enum FlowPump {
    /// 建立双向非阻塞泵直到双向均 EOF 或任一侧出错。`fd` 所有权归本会话，在双源安全取消后唯一 close。
    static func attach(flow: NEAppProxyTCPFlow, fd: Int32, flowId: UInt64) {
        let session = FlowPumpSession(flow: flow, fd: fd, flowId: flowId)
        session.start()
    }
}

private final class FlowPumpSession {
    private let flow: NEAppProxyTCPFlow
    private let fd: Int32
    private let flowId: UInt64
    private let queue: DispatchQueue

    private var readSource: DispatchSourceRead?
    private var writeSource: DispatchSourceWrite?
    private var readSuspended = true
    private var writeSuspended = true
    private var remainingSources = 0

    // 出向（App → pumpFd）单块在途状态
    private var pendingOut: Data?
    private var pendingOffset = 0
    private var appSentFin = false

    // 双向独立半关闭状态与唯一销毁锁
    private var outboundDone = false
    private var inboundDone = false
    private var closed = false
    private var selfRetain: FlowPumpSession?

    init(flow: NEAppProxyTCPFlow, fd: Int32, flowId: UInt64) {
        self.flow = flow
        self.fd = fd
        self.flowId = flowId
        self.queue = DispatchQueue(label: "dev.llminspector.flowpump.\(flowId)")
    }

    func start() {
        queue.async { [self] in
            self.configureOnQueue()
        }
    }

    private func configureOnQueue() {
        // 显式开启非阻塞与 SO_NOSIGPIPE，杜绝 write() 在 8KB UDS 缓冲满时睡死线程
        let flags = fcntl(fd, F_GETFL)
        if flags >= 0 {
            _ = fcntl(fd, F_SETFL, flags | O_NONBLOCK)
        }
        var one: Int32 = 1
        _ = setsockopt(
            fd, SOL_SOCKET, SO_NOSIGPIPE, &one,
            socklen_t(MemoryLayout<Int32>.size)
        )

        selfRetain = self
        remainingSources = 2

        let rs = DispatchSource.makeReadSource(fileDescriptor: fd, queue: queue)
        let ws = DispatchSource.makeWriteSource(fileDescriptor: fd, queue: queue)

        rs.setEventHandler { [weak self] in
            self?.onFdReadable()
        }
        rs.setCancelHandler { [weak self] in
            self?.onSourceCancelled()
        }

        ws.setEventHandler { [weak self] in
            self?.drainPendingOutbound()
        }
        ws.setCancelHandler { [weak self] in
            self?.onSourceCancelled()
        }

        readSource = rs
        writeSource = ws

        // 入向立即开始监听可读；出向先拉取首块应用数据，遇 EAGAIN 时再按需开启写事件源
        resumeRead()
        requestNextAppChunk()
    }

    // MARK: - 出向（App → pumpFd）：单块在途背压 + 刷空后精确发送 SHUT_WR

    private func requestNextAppChunk() {
        guard !closed, !outboundDone else { return }
        flow.readData { [weak self] data, error in
            // 立即脱离 NEProvider 内部串行队列（微秒级返回，永不阻塞全机 handleNewFlow）
            guard let self else { return }
            self.queue.async {
                self.onAppRead(data: data, error: error)
            }
        }
    }

    private func onAppRead(data: Data?, error: Error?) {
        guard !closed, !outboundDone else { return }
        if let error {
            log.debug("[flow \(self.flowId)] outbound read error: \(String(describing: error), privacy: .public)")
            abortBoth(with: error)
            return
        }
        if let data, !data.isEmpty {
            pendingOut = data
            pendingOffset = 0
            drainPendingOutbound()
        } else {
            // 应用侧正常半关闭写端（FIN）：待在途字节刷空后对 pumpFd 执行 SHUT_WR，入向继续读响应
            appSentFin = true
            drainPendingOutbound()
        }
    }

    private func drainPendingOutbound() {
        guard !closed, !outboundDone else { return }

        if let data = pendingOut {
            var blocked = false
            var fatalErrno: Int32?

            data.withUnsafeBytes { (raw: UnsafeRawBufferPointer) in
                guard let base = raw.baseAddress else { return }
                while pendingOffset < raw.count {
                    let n = Darwin.write(fd, base + pendingOffset, raw.count - pendingOffset)
                    if n > 0 {
                        pendingOffset += n
                    } else if n < 0 && errno == EINTR {
                        continue
                    } else if n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK) {
                        blocked = true
                        break
                    } else {
                        fatalErrno = errno
                        break
                    }
                }
            }

            if let err = fatalErrno {
                log.debug("[flow \(self.flowId)] outbound write errno=\(err)")
                abortBoth(with: Self.peerResetError())
                return
            }

            if blocked {
                // 8KB UDS 缓冲已满：不阻塞任何线程，同时暂停续调 flow.readData 将真实背压回传给原应用
                resumeWrite()
                return
            }

            pendingOut = nil
            pendingOffset = 0
        }

        // 当前块已 100% 刷入内核缓冲，挂起写事件源防空转
        suspendWrite()

        if appSentFin {
            _ = Darwin.shutdown(fd, SHUT_WR)
            outboundDone = true
            flow.closeReadWithError(nil)
            log.debug("[flow \(self.flowId)] outbound EOF (half-close SHUT_WR)")
            checkBothSidesDone()
        } else {
            requestNextAppChunk()
        }
    }

    // MARK: - 入向（pumpFd → App）：单块在途背压 + 独立入向半关闭

    private func onFdReadable() {
        guard !closed, !inboundDone else { return }

        var chunk: Data?
        var hitEof = false
        var fatalErrno: Int32?

        withUnsafeTemporaryAllocation(of: UInt8.self, capacity: 32 * 1024) { buf in
            guard let base = buf.baseAddress else { return }
            while true {
                let n = Darwin.read(fd, base, buf.count)
                if n > 0 {
                    chunk = Data(bytes: base, count: n)
                    break
                } else if n == 0 {
                    hitEof = true
                    break
                } else if errno == EINTR {
                    continue
                } else if errno == EAGAIN || errno == EWOULDBLOCK {
                    break
                } else {
                    fatalErrno = errno
                    break
                }
            }
        }

        if let err = fatalErrno {
            log.debug("[flow \(self.flowId)] inbound read errno=\(err)")
            abortBoth(with: Self.peerResetError())
            return
        }

        if hitEof {
            // 上游发来正常 FIN：仅关闭写向应用的一半（投递 EOF），不强关可能仍在上传的出向
            inboundDone = true
            suspendRead()
            flow.closeWriteWithError(nil)
            log.debug("[flow \(self.flowId)] inbound EOF")
            checkBothSidesDone()
            return
        }

        if let data = chunk {
            // 暂停继续读 fd，直到 flow.write 完成向应用交付，保证入向真实流控背压
            suspendRead()
            flow.write(data) { [weak self] error in
                guard let self else { return }
                self.queue.async {
                    self.onAppWriteComplete(error: error)
                }
            }
        }
    }

    private func onAppWriteComplete(error: Error?) {
        guard !closed else { return }
        if let error {
            log.debug("[flow \(self.flowId)] flow write error: \(String(describing: error), privacy: .public)")
            abortBoth(with: error)
            return
        }
        if !inboundDone {
            resumeRead()
        }
    }

    // MARK: - DispatchSource 启停与安全回收（遵守 libdispatch 禁释放挂起对象铁律）

    private func resumeRead() {
        guard readSuspended, !closed, let rs = readSource else { return }
        readSuspended = false
        rs.resume()
    }

    private func suspendRead() {
        guard !readSuspended, !closed, let rs = readSource else { return }
        readSuspended = true
        rs.suspend()
    }

    private func resumeWrite() {
        guard writeSuspended, !closed, let ws = writeSource else { return }
        writeSuspended = false
        ws.resume()
    }

    private func suspendWrite() {
        guard !writeSuspended, !closed, let ws = writeSource else { return }
        writeSuspended = true
        ws.suspend()
    }

    private func checkBothSidesDone() {
        if outboundDone && inboundDone {
            teardownSources()
        }
    }

    private func abortBoth(with error: Error) {
        guard !closed else { return }
        flow.closeReadWithError(error)
        flow.closeWriteWithError(error)
        teardownSources()
    }

    private func teardownSources() {
        guard !closed else { return }
        closed = true
        pendingOut = nil

        if let rs = readSource {
            if readSuspended {
                readSuspended = false
                rs.resume()
            }
            rs.cancel()
        }
        if let ws = writeSource {
            if writeSuspended {
                writeSuspended = false
                ws.resume()
            }
            ws.cancel()
        }
    }

    private func onSourceCancelled() {
        remainingSources -= 1
        if remainingSources == 0 {
            _ = Darwin.close(fd)
            readSource = nil
            writeSource = nil
            selfRetain = nil
        }
    }

    private static func peerResetError() -> NSError {
        NSError(
            domain: NEAppProxyErrorDomain,
            code: NEAppProxyFlowError.peerReset.rawValue
        )
    }
}
