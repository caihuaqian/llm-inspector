// B2 核心扩展（15 号）：Swift 只做生命周期 + 流移交，业务全在 Rust staticlib。
// 与 spike（mitmproxy 扩展 + unix socket IPC）的本质区别：管道跑在扩展进程内，
// 每条流经 socketpair 直通 Rust（无 IPC 数据面，A01 单进程模型）。
import Darwin
import Foundation
import NetworkExtension
import OSLog

// Rust staticlib 的 C ABI（crates/capture-macos/src/lib.rs）
@_silgen_name("lis_start")
func c_lis_start(_ dataDir: UnsafePointer<CChar>) -> UnsafeMutableRawPointer?

@_silgen_name("lis_start_ex")
func c_lis_start_ex(
    _ dataDir: UnsafePointer<CChar>, _ policy: Int32, _ redact: Int32,
    _ recordHost: UnsafePointer<CChar>?
) -> UnsafeMutableRawPointer?

@_silgen_name("lis_attach_flow")
func c_lis_attach_flow(
    _ rt: UnsafeMutableRawPointer?, _ fd: Int32, _ pid: UInt32,
    _ processPath: UnsafePointer<CChar>?, _ srcPort: UInt16,
    _ dstIp: UnsafePointer<CChar>?, _ dstPort: UInt16,
    _ dstHost: UnsafePointer<CChar>?
) -> UInt64

@_silgen_name("lis_stop")
func c_lis_stop(_ rt: UnsafeMutableRawPointer?)

// 48 号：过滤规则热读取（Rust watcher 更新，本 provider 每流比对版本号）
@_silgen_name("lis_filters_version")
func c_lis_filters_version() -> UInt64

@_silgen_name("lis_current_filters_json")
func c_lis_current_filters_json() -> UnsafeMutablePointer<CChar>?

@_silgen_name("lis_free_cstring")
func c_lis_free_cstring(_ s: UnsafeMutablePointer<CChar>?)

// 36 号补盲：flow claim 可见性——accepted/rejected 全局计数（Rust 心跳读取）
final class FlowClaimCounter {
    private static let lock = NSLock()
    private static var _accepted = 0
    private static var _rejected = 0
    static func accept() { lock.lock(); _accepted += 1; lock.unlock() }
    static func reject() { lock.lock(); _rejected += 1; lock.unlock() }
    static func snapshot() -> (Int, Int) { lock.lock(); defer { lock.unlock() }; return (_accepted, _rejected) }
}

@_cdecl("lis_flow_claim_stats")
func c_lis_flow_claim_stats(accepted: UnsafeMutablePointer<Int32>, rejected: UnsafeMutablePointer<Int32>) {
    let (a, r) = FlowClaimCounter.snapshot()
    accepted.pointee = Int32(a)
    rejected.pointee = Int32(r)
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
    private var spec: InterceptConf?
    /// 48 号：当前 spec 对应的 Rust 过滤版本（变了才重拉 JSON——每流零解析开销）
    private var specVersion: UInt64 = UInt64.max
    private let specLock = NSLock()

    /// 热更新后的过滤规则（Rust watcher 写、本方法读；失败沿用旧规则）。
    private func currentSpec() -> InterceptConf? {
        specLock.lock()
        defer { specLock.unlock() }
        let v = c_lis_filters_version()
        if let cached = spec, v == specVersion { return cached }
        guard let json = c_lis_current_filters_json() else { return spec }
        defer { c_lis_free_cstring(json) }
        let filters = String(cString: json)
            .data(using: .utf8)
            .flatMap { try? JSONSerialization.jsonObject(with: $0) as? [String] } ?? []
        specVersion = v
        spec = InterceptConf(actions: filters)
        log.info("48 号：过滤规则已热更新 v\(v, privacy: .public) rules=\(filters, privacy: .public)")
        return spec
    }

    override func startProxy(options: [String: Any]? = nil) async throws {
        log.info("starting LLM Inspector provider...")

        // 过滤与数据目录经 providerConfiguration 下发（与扩展生命周期一致）
        let config = (protocolConfiguration as? NETunnelProviderProtocol)?.providerConfiguration
        let filterActions = config?["filter"] as? [String] ?? []
        let dataDir = config?["data_dir"] as? String
            ?? NSHomeDirectory().appending("/.llm-inspector")
        // 48 号：boot 用 CLI 下发规则；运行中由 Rust watcher 热更新（currentSpec）
        self.spec = InterceptConf(actions: filterActions)
        self.specVersion = UInt64.max // 强制首流时重拉一次（watcher 可能已应用新配置）

        // 存储策略（33 号）：0=sample 1=full 2=off
        let policyNum: Int32
        switch (config?["unknown"] as? String ?? "sample") {
        case "full": policyNum = 1
        case "off": policyNum = 2
        default: policyNum = 0
        }
        let redact: Int32 = (config?["redact"] as? Bool ?? false) ? 1 : 0
        let recordHost = (config?["record_host"] as? String) ?? ""

        guard let rt = dataDir.withCString({ dirIn in
            recordHost.withCString { hostIn in
                c_lis_start_ex(dirIn, policyNum, redact, recordHost.isEmpty ? nil : hostIn)
            }
        }) else {
            log.error("lis_start failed (data_dir=\(dataDir, privacy: .public))")
            throw ProviderError.rustStartFailed
        }
        self.runtime = rt
        log.info("rust pipeline up, filter=\(filterActions, privacy: .public)")

        let proxySettings = NETransparentProxyNetworkSettings(tunnelRemoteAddress: "127.0.0.1")
        // 通配规则（prefix 0）按 Apple 语义不匹配 loopback（appliesToLoopback = NO）。
        // 观测 127.0.0.1/::1 需显式 loopback 规则（19 号实测结论）。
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
        // 36 号：静默死亡排查——记录完整 reason + 时间戳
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
        // 48 号：规则经 Rust watcher 热更新（对之后的新连接生效；旧连接不受影响）
        guard let spec = currentSpec(), self.runtime != nil else {
            FlowClaimCounter.reject()
            log.debug("no spec/runtime, passthrough")
            return false
        }
        guard let processInfo = ProcessInfoCache.getInfo(fromAuditToken: flow.metaData.sourceAppAuditToken) else {
            FlowClaimCounter.reject()
            return false // 归属未知 → 放行（R05：不伪造）
        }
        guard spec.shouldIntercept(processInfo) else {
            FlowClaimCounter.reject()
            return false // 非目标进程 → 系统直连
        }
        guard let tcpFlow = flow as? NEAppProxyTCPFlow else {
            FlowClaimCounter.reject()
            log.debug("non-TCP flow passthrough（R05：UDP 不支持，如实放行）")
            return false
        }
        guard let remote = tcpFlow.remoteEndpoint as? NWHostEndpoint else {
            FlowClaimCounter.reject()
            log.debug("no host endpoint, passthrough")
            return false
        }

        FlowClaimCounter.accept()
        flowCounter.add(1)
        log.info("[DEATH-DIAG] intercept flow#\(self.flowCounter.load(ordering: .relaxed)) pid=\(processInfo.pid) dst=\(remote.hostname, privacy: .public):\(remote.port, privacy: .public)")

        Task {
            do {
                try await tcpFlow.open(withLocalEndpoint: nil)
                try self.handToRust(tcpFlow, processInfo: processInfo, remote: remote)
            } catch {
                log.error("flow error: \(String(describing: error), privacy: .public)")
                tcpFlow.closeReadWithError(error)
                tcpFlow.closeWriteWithError(error)
            }
        }
        return true
    }

    /// socketpair：一端交 Rust（lis_attach_flow 接管所有权），另一端留给字节泵。
    private func handToRust(
        _ flow: NEAppProxyTCPFlow, processInfo: ProcessInfo, remote: NWHostEndpoint
    ) throws {
        var fds: [Int32] = [0, 0]
        let rc = fds.withUnsafeMutableBufferPointer {
            socketpair(AF_UNIX, SOCK_STREAM, 0, $0.baseAddress)
        }
        guard rc == 0 else {
            throw ProviderError.noRemoteEndpoint
        }
        let rustFd = fds[0]
        let pumpFd = fds[1]

        let port = UInt16(remote.port) ?? 0
        let flowId = remote.hostname.withCString { hostIn in
            c_lis_attach_flow(
                self.runtime, rustFd, processInfo.pid,
                processInfo.path as String?, 0,
                "0.0.0.0", port, hostIn
            )
        }
        guard flowId > 0 else {
            close(pumpFd)
            log.error("lis_attach_flow rejected")
            throw ProviderError.rustStartFailed
        }

        // 字节泵：flow ↔ pumpFd（Rust 端由 lis_attach_flow 设非阻塞，本端保持阻塞）
        FlowPump.attach(flow: flow, fd: pumpFd, flowId: flowId)
    }
}
