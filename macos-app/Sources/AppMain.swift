// LLM Inspector 宿主 app（15 号 B2）：安装/激活系统扩展并启动透明代理。
// 用法（由 CLI capture 调起或手动）：
//   LLM-Inspector --filter agy [--data-dir ~/.llm-inspector]
// 过滤规则经 providerConfiguration 进扩展（与扩展生命周期一致）。
import Foundation
import NetworkExtension
import OSLog
import SystemExtensions

let log = Logger(subsystem: "dev.llminspector.app", category: "app")
let networkExtensionIdentifier = "dev.llminspector.app.network-extension"

struct App {
    static func main() async {
        var filter: [String] = []
        var dataDir = NSHomeDirectory().appending("/.llm-inspector")
        var unknown: String?
        var recordHost: String?
        var redact: Bool?
        var args = Array(CommandLine.arguments.dropFirst())
        while !args.isEmpty {
            switch args.removeFirst() {
            case "--filter" where !args.isEmpty:
                // 逗号分隔（与 CLI --process 语义一致；多项=多 include）
                filter += args.removeFirst().split(separator: ",").map(String.init)
            case "--data-dir" where !args.isEmpty:
                dataDir = args.removeFirst()
            case "--unknown" where !args.isEmpty:
                unknown = args.removeFirst()
            case "--record-host" where !args.isEmpty:
                recordHost = args.removeFirst()
            case "--redact":
                redact = true
            default:
                break
            }
        }
        // 53 号：Swift 只转发**显式**参数（缺省键不进 JSON）——
        // 「显式 CLI > 已保存配置 > 默认值」的汇聚全在 Rust 单点完成。
        // 早期红线检查（权威判定在扩展进程的 Rust）：双空才拒绝。
        if filter.isEmpty && Self.savedFilters(dataDir: dataDir).isEmpty {
            FileHandle.standardError.write("LLM Inspector: --filter 必填（无过滤=拒绝；或先在设置页保存监听目标）\n".data(using: .utf8)!)
            exit(2)
        }
        var cliJson: [String: Any] = [:]
        if !filter.isEmpty { cliJson["filters"] = filter }
        if let u = unknown { cliJson["unknown"] = u }
        if let r = recordHost { cliJson["record_host"] = r }
        if let r = redact { cliJson["redact"] = r }
        let cliJsonString = String(data: try! JSONSerialization.data(withJSONObject: cliJson), encoding: .utf8) ?? "{}"

        do {
            try await SystemExtensionInstaller.run()
            try await startProxy(filter: filter, dataDir: dataDir, cliJson: cliJsonString)
            log.info("proxy started, filter=\(filter, privacy: .public) cli=\(cliJson, privacy: .public)")
        } catch {
            FileHandle.standardError.write("LLM Inspector 启动失败: \(error)\n".data(using: .utf8)!)
            exit(1)
        }
    }

    /// 已保存的监听规则（runtime-config.json；结构化/旧字符串形态都取 value）。
    /// 仅供宿主侧红线早期检查——权威判定在扩展进程的 Rust。
    static func savedFilters(dataDir: String) -> [String] {
        let url = URL(fileURLWithPath: dataDir).appendingPathComponent("runtime-config.json")
        guard let data = try? Data(contentsOf: url),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let filters = obj["filters"] as? [Any] else { return [] }
        return filters.compactMap { entry -> String? in
            if let s = entry as? String { return s }
            if let dict = entry as? [String: Any], let v = dict["value"] as? String {
                return "\((dict["mode"] as? String ?? "path")):\(v)"
            }
            return nil
        }
    }

    static func startProxy(filter: [String], dataDir: String, cliJson: String) async throws {
        let saved = try await NETransparentProxyManager.loadAllFromPreferences()
        let manager =
            saved.first(where: { m in
                (m.protocolConfiguration as? NETunnelProviderProtocol)?.providerBundleIdentifier
                    == networkExtensionIdentifier
            }) ?? NETransparentProxyManager()

        let proto = NETunnelProviderProtocol()
        proto.providerBundleIdentifier = networkExtensionIdentifier
        proto.serverAddress = "LLM Inspector" // 占位（不再用于 IPC）
        proto.providerConfiguration = [
            "filter": filter, "data_dir": dataDir, "cli_json": cliJson,
        ] as [String: Any]

        manager.protocolConfiguration = proto
        manager.localizedDescription = "LLM Inspector"
        manager.isEnabled = true
        try await manager.saveToPreferences()
        // 重新 load 后 start（SO 47569982：save 后必须再 load）
        try await manager.loadFromPreferences()
        try manager.connection.startVPNTunnel()
    }
}

class SystemExtensionInstaller: NSObject, OSSystemExtensionRequestDelegate {
    private var continuation: CheckedContinuation<Void, Error>?

    static func run() async throws {
        let inst = SystemExtensionInstaller()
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
        log.info("system extension install: \(result.rawValue)")
        continuation?.resume()
    }

    func request(_ request: OSSystemExtensionRequest, didFailWithError error: Error) {
        log.error("system extension install failed: \(String(describing: error), privacy: .public)")
        continuation?.resume(throwing: error)
    }

    func requestNeedsUserApproval(_ request: OSSystemExtensionRequest) {
        log.info("system extension needs user approval（系统设置里点允许）")
    }

    func request(_ request: OSSystemExtensionRequest,
                 actionForReplacingExtension existing: OSSystemExtensionProperties,
                 withExtension ext: OSSystemExtensionProperties) -> OSSystemExtensionRequest.ReplacementAction {
        .replace // 开发迭代：直接替换旧版本
    }
}

await App.main()
