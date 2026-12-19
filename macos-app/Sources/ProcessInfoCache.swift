// audit token → (pid, path) 有界线程安全缓存（111 号 §3.4）。
// 严守透明归属红线：Key 必须保持完整 32 字节 audit_token_t（含 XNU pidversion 进程代数），
// 严禁退化为按 pid 索引，彻底免疫短命进程退出后的 PID 回绕复用串号。
import Darwin
import Foundation

struct ProcessInfo {
    var pid: UInt32
    var path: String?
}

let PROC_PIDPATHINFO_MAXSIZE = UInt32(MAXPATHLEN * 4)

final class ProcessInfoCache {
    private static let lock = NSLock()
    private static let maxEntries = 4096
    private static var cache: [Data: ProcessInfo] = [:]

    static func getInfo(fromAuditToken tokenData: Data?) -> ProcessInfo? {
        guard let tokenData,
              tokenData.count == MemoryLayout<audit_token_t>.size
        else { return nil }

        lock.lock()
        if let cached = cache[tokenData] {
            lock.unlock()
            return cached
        }
        lock.unlock()

        let token = tokenData.withUnsafeBytes { buf in
            buf.baseAddress!.assumingMemoryBound(to: audit_token_t.self).pointee
        }
        let pid = audit_token_to_pid(token)

        let path: String? = withUnsafeTemporaryAllocation(
            of: UInt8.self,
            capacity: Int(PROC_PIDPATHINFO_MAXSIZE)
        ) { buf in
            guard let base = buf.baseAddress else { return nil }
            if proc_pidpath(pid, base, PROC_PIDPATHINFO_MAXSIZE) > 0 {
                return String(cString: base)
            }
            return nil
        }

        let procInfo = ProcessInfo(pid: UInt32(pid), path: path)

        lock.lock()
        if cache.count >= maxEntries {
            cache.removeAll(keepingCapacity: true)
        }
        cache[tokenData] = procInfo
        lock.unlock()

        return procInfo
    }
}
