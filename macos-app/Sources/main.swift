// LIS 系统扩展入口（B2：Swift 壳 + Rust staticlib，15 号）
import Foundation
import NetworkExtension
import OSLog

let log = Logger(subsystem: "dev.llminspector.app.network-extension", category: "extension")

autoreleasepool {
    let version = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "?"
    log.info("starting LIS network extension \(version, privacy: .public)")
    NEProvider.startSystemExtensionMode()
}

dispatchMain()
