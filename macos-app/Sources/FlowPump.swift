// TCP flow ↔ socketpair fd 字节泵（壳层机械拷贝，无业务逻辑）。
// 出向：flow.readData → write(fd)；入向：FileHandle readability → flow.write。
import Darwin
import Foundation
import NetworkExtension
import OSLog

enum FlowPump {
    /// 建立双向泵直到任一方向 EOF/错误。fd 归本函数所有（结束即 close）。
    static func attach(flow: NEAppProxyTCPFlow, fd: Int32, flowId: UInt64) {
        let handle = FileHandle(fileDescriptor: fd, closeOnDealloc: true)

        // 出向：应用 → Rust
        pumpOutbound(flow: flow, fd: fd, handle: handle, flowId: flowId)
        // 入向：Rust → 应用
        pumpInbound(flow: flow, handle: handle, flowId: flowId)
    }

    private static func pumpOutbound(
        flow: NEAppProxyTCPFlow, fd: Int32, handle: FileHandle, flowId: UInt64
    ) {
        flow.readData { data, error in
            if error == nil, let data, !data.isEmpty {
                data.withUnsafeBytes { (raw: UnsafeRawBufferPointer) in
                    var written = 0
                    while written < raw.count {
                        let n = write(fd, raw.baseAddress! + written, raw.count - written)
                        if n > 0 {
                            written += n
                        } else if errno == EINTR {
                            continue
                        } else {
                            log.error("[DEATH-DIAG][flow \(flowId)] outbound write errno=\(errno) written=\(written)")
                            return finish(handle: handle, flow: flow)
                        }
                    }
                }
                pumpOutbound(flow: flow, fd: fd, handle: handle, flowId: flowId)
            } else {
                // 应用侧写结束：对 Rust 半关闭（shutdown 写端），不再续读
                shutdown(fd, SHUT_WR)
                log.debug("[flow \(flowId)] outbound EOF")
            }
        }
    }

    private static func pumpInbound(flow: NEAppProxyTCPFlow, handle: FileHandle, flowId: UInt64) {
        handle.readabilityHandler = { h in
            let chunk = h.availableData
            if chunk.isEmpty {
                // Rust 侧关闭：读 EOF
                log.debug("[flow \(flowId)] inbound EOF")
                h.readabilityHandler = nil
                flow.closeReadWithError(nil)
                flow.closeWriteWithError(nil)
                return
            }
            flow.write(chunk) { error in
                if let error {
                    log.error("[DEATH-DIAG][flow \(flowId)] flow write: \(String(describing: error), privacy: .public)")
                    h.readabilityHandler = nil
                    _ = try? h.close()
                }
            }
        }
    }

    private static func finish(handle: FileHandle, flow: NEAppProxyTCPFlow) {
        handle.readabilityHandler = nil
        _ = try? handle.close()
        flow.closeReadWithError(nil)
        flow.closeWriteWithError(nil)
    }
}
