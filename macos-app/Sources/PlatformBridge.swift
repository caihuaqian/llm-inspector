// Tauri 主进程内的 macOS 扩展桥接；不创建应用入口或后台子进程。
import Foundation
import AppKit
import NetworkExtension
import OSLog
import SystemExtensions
import ServiceManagement

let log = Logger(subsystem: "dev.llminspector.app", category: "app")
let networkExtensionIdentifier = "dev.llminspector.app.network-extension"

@MainActor
private var activationGeneration: UInt64 = 0
@MainActor
private var stopping = false

typealias PlatformCallback = @convention(c) (UnsafeMutableRawPointer?, Int32, UnsafePointer<CChar>?) -> Void

private func complete(_ callback: PlatformCallback, _ context: UnsafeMutableRawPointer?, _ error: Error?) {
    let message = error?.localizedDescription ?? ""
    message.withCString { callback(context, error == nil ? 0 : -1, $0) }
}

@_cdecl("lis_platform_start")
func platformStart(_ directory: UnsafePointer<CChar>, _ callback: @escaping PlatformCallback, _ context: UnsafeMutableRawPointer?) {
    let path = String(cString: directory)
    Task { @MainActor in
        guard !stopping else { complete(callback, context, CancellationError()); return }
        let generation = activationGeneration
        do {
            hostRecord("Tauri 主进程请求激活扩展 build=\(Bundle.main.infoDictionary?["CFBundleVersion"] ?? "?")")
            try await SystemExtensionInstaller.run()
            guard generation == activationGeneration else { throw CancellationError() }
            try await PlatformHost.startProxy(filter: [], dataDir: path, cliJson: "{}", generation: generation)
            complete(callback, context, nil)
        } catch { hostRecord("扩展启动失败：\(error)"); complete(callback, context, error) }
    }
}

@_cdecl("lis_platform_stop")
func platformStop(_ callback: @escaping PlatformCallback, _ context: UnsafeMutableRawPointer?) {
    Task { @MainActor in
        stopping = true
        activationGeneration &+= 1
        do {
            let managers = try await NETransparentProxyManager.loadAllFromPreferences()
            let own = managers.filter { ($0.protocolConfiguration as? NETunnelProviderProtocol)?.providerBundleIdentifier == networkExtensionIdentifier }
            for manager in own { manager.connection.stopVPNTunnel() }
            for _ in 0..<30 {
                if own.allSatisfy({ $0.connection.status == .disconnected || $0.connection.status == .invalid }) { break }
                try await Task.sleep(nanoseconds: 100_000_000)
            }
            guard own.allSatisfy({ $0.connection.status == .disconnected || $0.connection.status == .invalid }) else {
                throw NSError(domain: "LLMInspector", code: 3, userInfo: [NSLocalizedDescriptionKey: "代理会话尚未停止"])
            }
            hostRecord("本产品代理会话已停止")
            complete(callback, context, nil)
        } catch { complete(callback, context, error) }
    }
}

@_cdecl("lis_platform_set_login")
func platformSetLogin(_ enabled: Int32, _ callback: @escaping PlatformCallback, _ context: UnsafeMutableRawPointer?) {
    Task { @MainActor in
        do {
            if #available(macOS 13.0, *) {
                if enabled != 0 { try SMAppService.mainApp.register() }
                else { try SMAppService.mainApp.unregister() }
                complete(callback, context, nil)
            } else {
                throw NSError(domain: "LLMInspector", code: 4, userInfo: [NSLocalizedDescriptionKey: "登录自启需要 macOS 13 或更新版本"])
            }
        } catch { complete(callback, context, error) }
    }
}

@_cdecl("lis_platform_login_enabled")
func platformLoginEnabled() -> Int32 {
    if #available(macOS 13.0, *) { return SMAppService.mainApp.status == .enabled ? 1 : 0 }
    return -1
}

@_cdecl("lis_platform_activate_existing")
func platformActivateExisting() -> Int32 {
    guard let id = Bundle.main.bundleIdentifier,
          let other = NSRunningApplication.runningApplications(withBundleIdentifier: id).first(where: { $0.processIdentifier != ProcessInfo.processInfo.processIdentifier && $0.isFinishedLaunching && !$0.isTerminated }) else { return 0 }
    if let url = other.bundleURL {
        // 同步提交打开请求，避免本次重复实例立即退出后丢失异步回调。
        if !NSWorkspace.shared.open(url) { hostRecord("唤起已有窗口失败") }
    } else { other.activate(options: []) }
    return 1
}

@MainActor
private enum PlatformHost {
    static func startProxy(filter: [String], dataDir: String, cliJson: String, generation: UInt64) async throws {
        let saved = try await NETransparentProxyManager.loadAllFromPreferences()
        let matching = saved.filter { m in
                (m.protocolConfiguration as? NETunnelProviderProtocol)?.providerBundleIdentifier
                    == networkExtensionIdentifier
            }
        hostRecord("本产品代理配置数量=\(matching.count)")
        let manager = matching.first ?? NETransparentProxyManager()
        if manager.connection.status != .disconnected && manager.connection.status != .invalid {
            manager.connection.stopVPNTunnel()
            for _ in 0..<30 {
                if manager.connection.status == .disconnected || manager.connection.status == .invalid { break }
                try await Task.sleep(nanoseconds: 100_000_000)
            }
            guard manager.connection.status == .disconnected || manager.connection.status == .invalid else {
                throw NSError(domain: "LLMInspector", code: 2, userInfo: [NSLocalizedDescriptionKey: "旧代理尚未停止，请稍后重试"])
            }
        }
        // 只收敛本产品的重复配置，避免旧配置自动连接；不改其他 VPN/代理。
        for duplicate in matching.dropFirst() {
            duplicate.connection.stopVPNTunnel()
            try await duplicate.removeFromPreferences()
        }

        let proto = NETunnelProviderProtocol()
        proto.providerBundleIdentifier = networkExtensionIdentifier
        proto.serverAddress = "LLM Inspector" // 占位（不再用于 IPC）
        proto.providerConfiguration = [
            "filter": filter, "data_dir": dataDir, "cli_json": cliJson,
        ] as [String: Any]

        manager.protocolConfiguration = proto
        manager.localizedDescription = "LLM Inspector"
        manager.isEnabled = true
        manager.isOnDemandEnabled = false
        try await manager.saveToPreferences()
        // 重新 load 后 start（SO 47569982：save 后必须再 load）
        try await manager.loadFromPreferences()
        // 停机可能与异步保存/加载交错；退出后的旧启动任务不得重新启用会话。
        guard generation == activationGeneration else { throw CancellationError() }
        try manager.connection.startVPNTunnel()
        hostRecord("已请求启动代理 status=\(manager.connection.status.rawValue)")
    }
}

class SystemExtensionInstaller: NSObject, OSSystemExtensionRequestDelegate {
    private static var activeInstaller: SystemExtensionInstaller?
    private var continuation: CheckedContinuation<Void, Error>?

    @MainActor static func run() async throws {
        let inst = SystemExtensionInstaller()
        activeInstaller = inst
        try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, Error>) in
            inst.continuation = cont
            let request = OSSystemExtensionRequest.activationRequest(
                forExtensionWithIdentifier: networkExtensionIdentifier,
                queue: DispatchQueue.main
            )
            request.delegate = inst
            OSSystemExtensionManager.shared.submitRequest(request)
        }
    }

    func request(_ request: OSSystemExtensionRequest, didFinishWithResult result: OSSystemExtensionRequest.Result) {
        hostRecord("扩展激活完成 result=\(result.rawValue)")
        log.info("system extension install: \(result.rawValue)")
        if result == .completed { continuation?.resume() }
        else { continuation?.resume(throwing: NSError(domain: "LLMInspector", code: 1, userInfo: [NSLocalizedDescriptionKey: "系统要求重启后完成扩展替换"])) }
        continuation = nil
        SystemExtensionInstaller.activeInstaller = nil
    }

    func request(_ request: OSSystemExtensionRequest, didFailWithError error: Error) {
        hostRecord("扩展激活失败：\(error)")
        log.error("system extension install failed: \(String(describing: error), privacy: .public)")
        continuation?.resume(throwing: error)
        continuation = nil
        SystemExtensionInstaller.activeInstaller = nil
    }

    func requestNeedsUserApproval(_ request: OSSystemExtensionRequest) {
        hostRecord("扩展激活等待用户批准")
        log.info("system extension needs user approval（系统设置里点允许）")
    }

    func request(_ request: OSSystemExtensionRequest,
                 actionForReplacingExtension existing: OSSystemExtensionProperties,
                 withExtension ext: OSSystemExtensionProperties) -> OSSystemExtensionRequest.ReplacementAction {
        hostRecord("扩展替换 existing=\(existing.bundleVersion) new=\(ext.bundleVersion)")
        // 同版本允许替换开发构建，但新宿主不再主动将扩展降级。
        return ext.bundleVersion.compare(existing.bundleVersion, options: .numeric) == .orderedAscending ? .cancel : .replace
    }
}

