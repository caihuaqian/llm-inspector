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
        var unknown = "sample"
        var recordHost = ""
        var redact = false
        var args = Array(CommandLine.arguments.dropFirst())
        var unknownWasDefault = true // 是否未显式传参（缺省回退到已保存配置）
        var redactWasSet = false
        while !args.isEmpty {
            switch args.removeFirst() {
            case "--filter" where !args.isEmpty:
                // 逗号分隔（与 CLI --process 语义一致；多项=多 include）
                filter += args.removeFirst().split(separator: ",").map(String.init)
            case "--data-dir" where !args.isEmpty:
                dataDir = args.removeFirst()
            case "--unknown" where !args.isEmpty:
                unknown = args.removeFirst()
                unknownWasDefault = false
            case "--record-host" where !args.isEmpty:
                recordHost = args.removeFirst()
            case "--redact":
                redact = true
                redactWasSet = true
            default:
                break
            }
        }
        // 48 号：--filter 缺省时读已保存的运行配置（重启免参）；仍无 → 拒绝启动
        // （无过滤 capture 的安全红线不变）。unknown/record_host/redact 同理
        // 补缺省——保证「显式 CLI 参数 > 已保存配置 > 默认值」单一方向汇聚。
        let saved = Self.savedConfig(dataDir: dataDir)
        if filter.isEmpty { filter = saved.filters }
        if unknownWasDefault { unknown = saved.unknown }
        if recordHost.isEmpty { recordHost = saved.recordHost }
        if !redactWasSet { redact = saved.redact }
        if filter.isEmpty {
            FileHandle.standardError.write("LLM Inspector: --filter 必填（无过滤=拒绝；或先在设置页保存监听目标）\n".data(using: .utf8)!)
            exit(2)
        }
        // 显式 CLI 参数 → converge 到 filters.json（Rust 侧 boot 与保存配置同源不打架）
        Self.persistFilters(filter, dataDir: dataDir)

        do {
            try await SystemExtensionInstaller.run()
            try await startProxy(filter: filter, dataDir: dataDir, unknown: unknown,
                                 recordHost: recordHost, redact: redact)
            log.info("proxy started, filter=\(filter, privacy: .public)")
        } catch {
            FileHandle.standardError.write("LLM Inspector 启动失败: \(error)\n".data(using: .utf8)!)
            exit(1)
        }
    }

    /// 已保存的运行配置（runtime-config.json；解析失败/缺失 = 空缺省）。
    static func savedConfig(dataDir: String) -> (filters: [String], unknown: String, recordHost: String, redact: Bool) {
        let url = URL(fileURLWithPath: dataDir).appendingPathComponent("runtime-config.json")
        guard let data = try? Data(contentsOf: url),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            return ([], "sample", "", false)
        }
        return (
            obj["filters"] as? [String] ?? [],
            obj["unknown"] as? String ?? "sample",
            obj["record_host"] as? String ?? "",
            obj["redact"] as? Bool ?? false
        )
    }

    /// CLI 过滤规则落 filters.json（Rust lis_start_ex 的 boot 源；原子写）。
    static func persistFilters(_ filters: [String], dataDir: String) {
        let dir = URL(fileURLWithPath: dataDir)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let tmp = dir.appendingPathComponent("filters.json.tmp")
        let dst = dir.appendingPathComponent("filters.json")
        guard let data = try? JSONSerialization.data(withJSONObject: filters) else { return }
        if (try? data.write(to: tmp)) != nil {
            try? FileManager.default.moveItem(at: tmp, to: dst)
        }
    }

    static func startProxy(filter: [String], dataDir: String, unknown: String,
                           recordHost: String, redact: Bool) async throws {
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
            "filter": filter, "data_dir": dataDir,
            "unknown": unknown, "record_host": recordHost, "redact": redact,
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
