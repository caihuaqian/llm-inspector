// 进程过滤规则（移植自 redirector-lo，去 protobuf——[String] 直接来自 providerConfiguration）
import Foundation

enum Action {
    case include(Pattern)
    case exclude(Pattern)

    init(from string: String) {
        if string.hasPrefix("!") {
            self = .exclude(Pattern(from: String(string.dropFirst())))
        } else {
            self = .include(Pattern(from: string))
        }
    }
}

enum Pattern {
    case pid(UInt32)
    case process(String)

    init(from string: String) {
        if let pid = UInt32(string) {
            self = .pid(pid)
        } else {
            self = .process(string)
        }
    }

    func matches(_ processInfo: ProcessInfo) -> Bool {
        switch self {
        case .pid(let pid):
            return processInfo.pid == pid
        case .process(let name):
            if let processName = processInfo.path {
                return processName.contains(name)
            } else {
                return false
            }
        }
    }
}

/// 是否拦截某进程的流。空规则 = 不拦（安全默认；拦一切需显式 "!xxx"）。
class InterceptConf {
    private let defaultAction: Bool
    private let actions: [Action]

    init(actions: [String]) {
        self.defaultAction = actions.first?.hasPrefix("!") ?? false
        self.actions = actions.map { Action(from: $0) }
    }

    func shouldIntercept(_ processInfo: ProcessInfo) -> Bool {
        var intercept = self.defaultAction
        for action in self.actions {
            switch action {
            case .include(let pattern):
                intercept = intercept || pattern.matches(processInfo)
            case .exclude(let pattern):
                intercept = intercept && !pattern.matches(processInfo)
            }
        }
        return intercept
    }
}
