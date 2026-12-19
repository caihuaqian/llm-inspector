// 宿主生命周期落文件，便于无法读取系统统一日志时核对激活和替换过程。
import Foundation

func hostRecord(_ message: String) {
    var directory = NSHomeDirectory() + "/.llm-inspector"
    if let i = CommandLine.arguments.firstIndex(of: "--data-dir"), i + 1 < CommandLine.arguments.count {
        directory = CommandLine.arguments[i + 1]
    }
    let url = URL(fileURLWithPath: directory).appendingPathComponent("host.log")
    do {
        try FileManager.default.createDirectory(atPath: directory, withIntermediateDirectories: true)
        if let size = try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize, size > 512 * 1024 {
            let previous = url.appendingPathExtension("1")
            try? FileManager.default.removeItem(at: previous)
            try FileManager.default.moveItem(at: url, to: previous)
        }
        if !FileManager.default.fileExists(atPath: url.path) { FileManager.default.createFile(atPath: url.path, contents: nil) }
        let file = try FileHandle(forWritingTo: url)
        defer { try? file.close() }
        try file.seekToEnd()
        try file.write(contentsOf: Data("\(Date().timeIntervalSince1970) pid=\(ProcessInfo.processInfo.processIdentifier) \(message)\n".utf8))
    } catch { FileHandle.standardError.write(Data("宿主日志写入失败：\(error)\n".utf8)) }
}
