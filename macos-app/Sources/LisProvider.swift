// 透明捕获扩展：Swift 管理生命周期与非阻塞字节泵，Rust 经 IPC 将连接交给用户态宿主。
// 扩展本身不再初始化 TLS、协议解析、插件或数据库。
import Darwin
import Foundation
import NetworkExtension
import OSLog

typealias LisReadyCallback = @convention(c) (UnsafeMutableRawPointer?, UInt64, Int32) -> Void

// Rust staticlib 的 C ABI（crates/capture-macos/src/lib.rs）
@_silgen_name("lis_start_with_config")
func c_lis_start_with_config(
    _ dataDir: UnsafePointer<CChar>, _ cliJson: UnsafePointer<CChar>?
) -> UnsafeMutableRawPointer?

/// 53 号 + 111 号：接管判定并原子预留 256 并发槽（超额直接返回 0 透明直放，绝不发假 peerReset）
@_silgen_name("lis_should_claim")
func c_lis_should_claim(_ pid: UInt32, _ path: UnsafePointer<CChar>) -> Int32

/// `socketpair` 创建失败未能进入 `lis_attach_flow` 时归还已预留槽位
@_silgen_name("lis_release_slot")
func c_lis_release_slot()

/// 111 号 §3.3：纯异步接管——Rust Tokio 任务在上游建连定论时通过 `onReady` 回调唤醒 Swift，
/// 全程 0 条 GCD / Swift 线程阻塞，同时 100% 保持 81 号 TCP 延迟 open 与零人为短超时语义。
@_silgen_name("lis_attach_flow")
func c_lis_attach_flow(
    _ rt: UnsafeMutableRawPointer?, _ fd: Int32, _ pid: UInt32,
    _ processPath: UnsafePointer<CChar>?, _ srcPort: UInt16,
    _ dstIp: UnsafePointer<CChar>?, _ dstPort: UInt16,
    _ dstHost: UnsafePointer<CChar>?,
    _ onReady: LisReadyCallback?, _ readyCtx: UnsafeMutableRawPointer?
) -> UInt64

@_silgen_name("lis_stop")
func c_lis_stop(_ rt: UnsafeMutableRawPointer?)

private final class ReadyContinuationBox {
    let cont: CheckedContinuation<(UInt64, Int32), Never>
    init(_ cont: CheckedContinuation<(UInt64, Int32), Never>) {
        self.cont = cont
    }
}

/// 121 号方案 B+C：一次性原子门闩，彻底替代 `try await tcpFlow.open` 的隐式 Swift async continuation，
/// 防止 macOS NetworkExtension 在对端并发重置流时二次触发 completionHandler 踩已释放的 AsyncTask (SIGSEGV 0x28)。
private final class OnceGate: @unchecked Sendable {
    private let lock = NSLock()
    private var fired = false
    func tryFire() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if fired { return false }
        fired = true
        return true
    }
}

private let lisReadyTrampoline: LisReadyCallback = { ctx, flowId, verdict in
    guard let ctx else { return }
    let box = Unmanaged<ReadyContinuationBox>.fromOpaque(ctx).takeRetainedValue()
    box.cont.resume(returning: (flowId, verdict))
}

enum ProviderError: Error {
    case rustStartFailed
    case noRemoteEndpoint
}

class TransparentProxyProvider: NETransparentProxyProvider {
    // 36 号：诊断计数器——死前处理了多少流
    let flowCounter = AtomicInt(0)

    final class AtomicInt {
        private let lock = NSLock()
        private var value = 0
        init(_ v: Int) { value = v }
        func load(ordering: MemoryOrder) -> Int {
            lock.lock(); defer { lock.unlock() }
            return value
        }
        func add(_ n: Int) {
            lock.lock(); defer { lock.unlock() }
            value += n
        }
        enum MemoryOrder { case relaxed }
    }
    private var runtime: UnsafeMutableRawPointer?

    override func startProxy(options: [String: Any]? = nil) async throws {
        log.info("starting LLM Inspector provider...")

        let config = (protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration
        let dataDir = config?["data_dir"] as? String
            ?? NSHomeDirectory().appending("/.llm-inspector")
        let cliJson = config?["cli_json"] as? String ?? "{}"

        guard let rt = dataDir.withCString({ dirIn in
            cliJson.withCString { cliIn in
                c_lis_start_with_config(dirIn, cliIn)
            }
        }) else {
            log.error("lis_start_with_config failed (data_dir=\(dataDir, privacy: .public))")
            throw ProviderError.rustStartFailed
        }
        self.runtime = rt
        log.info("rust pipeline up, cli=\(cliJson, privacy: .public)")

        let proxySettings = NETransparentProxyNetworkSettings(tunnelRemoteAddress: "127.0.0.1")
        // 通配规则（prefix 0）按 Apple 语义不匹配 loopback（appliesToLoopback = NO）。
        // 观测 127.0.0.1/::1 需显式 loopback 规则（19 号实测结论）。
        // 111 号 §3.1：保持 protocol: .any 原样不动，为后续 102 号 UDP / QUIC 捕获保留内核入口。
        proxySettings.includedNetworkRules = [
            NENetworkRule(
                remoteNetwork: nil, remotePrefix: 0,
                localNetwork: nil, localPrefix: 0,
                protocol: .any, direction: .outbound
            ),
            NENetworkRule(
                remoteNetwork: NWHostEndpoint(hostname: "127.0.0.1", port: "0"),
                remotePrefix: 32, localNetwork: nil, localPrefix: 0,
                protocol: .any, direction: .outbound
            ),
            NENetworkRule(
                remoteNetwork: NWHostEndpoint(hostname: "::1", port: "0"),
                remotePrefix: 128, localNetwork: nil, localPrefix: 0,
                protocol: .any, direction: .outbound
            ),
        ]
        try await setTunnelNetworkSettings(proxySettings)
        log.info("tunnel settings applied")
    }

    override func stopProxy(with reason: NEProviderStopReason) async {
        let formatter = DateFormatter()
        formatter.dateFormat = "HH:mm:ss.SSS"
        log.info("[DEATH-DIAG] stopProxy at \(formatter.string(from: Date()), privacy: .public) reason=\(String(describing: reason), privacy: .public) rawValue=\(reason.rawValue) flowsSeen=\(self.flowCounter.load(ordering: .relaxed))")
        print("[DEATH-DIAG] stopProxy reason=\(reason.rawValue) at \(formatter.string(from: Date()))")
        if let rt = self.runtime {
            c_lis_stop(rt)
            self.runtime = nil
        }
    }

    override func handleNewFlow(_ flow: NEAppProxyFlow) -> Bool {
        guard self.runtime != nil else {
            return false
        }
        // 111 号 §3.1：在 102 号 UDP 捕获落地前，前置纳秒级跳过非 TCP 流（免去无谓 proc_pidpath 与读锁）
        guard let tcpFlow = flow as? NEAppProxyTCPFlow,
              let remote = tcpFlow.remoteEndpoint as? NWHostEndpoint
        else {
            return false
        }
        guard let processInfo = ProcessInfoCache.getInfo(fromAuditToken: flow.metaData.sourceAppAuditToken) else {
            return false // 归属未知 → 放行（R05：不伪造）
        }
        let path = processInfo.path ?? ""
        let claimed = path.withCString { cPath in
            c_lis_should_claim(processInfo.pid, cPath)
        } != 0
        guard claimed else {
            return false // 非目标进程或 256 并发槽已满 → 系统原样直连
        }

        flowCounter.add(1)
        log.info("[DEATH-DIAG] intercept flow#\(self.flowCounter.load(ordering: .relaxed)) pid=\(processInfo.pid) dst=\(remote.hostname, privacy: .public):\(remote.port, privacy: .public)")

        Task {
            // 81 号 + 111 号：先建 socketpair 并通过纯异步回调等待上游真实建连完成（0 阻塞线程）；
            // 收到 ready == 1 才调 tcpFlow.open，失败按 peerReset 关流（Happy Eyeballs 自愈照常）。
            var fds: [Int32] = [0, 0]
            let rc = fds.withUnsafeMutableBufferPointer {
                socketpair(AF_UNIX, SOCK_STREAM, 0, $0.baseAddress)
            }
            guard rc == 0 else {
                c_lis_release_slot()
                log.error("socketpair 失败")
                Self.closeRefused(tcpFlow)
                return
            }
            let rustFd = fds[0]
            let pumpFd = fds[1]

            let (flowId, ready) = await self.attachRustAsync(
                rustFd: rustFd, processInfo: processInfo, remote: remote
            )
            guard ready == 1, flowId > 0 else {
                log.info("[flow ready] \(remote.hostname, privacy: .public):\(remote.port, privacy: .public) 上游建连失败——不 open（诚实报连接失败）")
                close(pumpFd)
                Self.closeRefused(tcpFlow)
                return
            }
            let openGate = OnceGate()
            tcpFlow.open(withLocalEndpoint: nil) { error in
                guard openGate.tryFire() else {
                    log.warning("[121-GUARD] duplicate tcpFlow.open completion ignored flow#\(flowId) err=\(String(describing: error), privacy: .public)")
                    return
                }
                if let error {
                    close(pumpFd)
                    log.error("flow error: \(String(describing: error), privacy: .public)")
                    tcpFlow.closeReadWithError(error)
                    tcpFlow.closeWriteWithError(error)
                } else {
                    FlowPump.attach(flow: tcpFlow, fd: pumpFd, flowId: flowId)
                }
            }
        }
        return true
    }

    /// 将 `rustFd` 移交 Rust Tokio 运行时，并异步挂起等待上游真实建连就绪回调（0 GCD 线程占用）。
    private func attachRustAsync(
        rustFd: Int32, processInfo: ProcessInfo, remote: NWHostEndpoint
    ) async -> (UInt64, Int32) {
        let rt = self.runtime
        let port = UInt16(remote.port) ?? 0
        let pathStr = processInfo.path ?? ""
        let hostStr = remote.hostname
        return await withCheckedContinuation { cont in
            let box = ReadyContinuationBox(cont)
            let ctx = Unmanaged.passRetained(box).toOpaque()
            _ = hostStr.withCString { hostIn in
                pathStr.withCString { pathIn in
                    "0.0.0.0".withCString { ipIn in
                        c_lis_attach_flow(
                            rt, rustFd, processInfo.pid,
                            pathIn, 0,
                            ipIn, port, hostIn,
                            lisReadyTrampoline, ctx
                        )
                    }
                }
            }
        }
    }

    private static func closeRefused(_ tcpFlow: NEAppProxyTCPFlow) {
        let refused = NSError(
            domain: NEAppProxyErrorDomain,
            code: NEAppProxyFlowError.peerReset.rawValue
        )
        tcpFlow.closeReadWithError(refused)
        tcpFlow.closeWriteWithError(refused)
    }
}
