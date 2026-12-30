import Foundation

/// Marks input events the agent injects itself. The guard lets events carrying it through.
let ownEventTag: Int64 = 0xCA1AB1

private let logFormatter: DateFormatter = {
    let f = DateFormatter()
    f.dateFormat = "HH:mm:ss.SSS"
    return f
}()
private let logLock = NSLock()

/// One line per event on stderr. Never log anything the controller typed.
func agentLog(_ message: String) {
    logLock.lock(); defer { logLock.unlock() }
    FileHandle.standardError.write("[\(logFormatter.string(from: Date()))] \(message)\n".data(using: .utf8)!)
}

func monotonicNow() -> TimeInterval { ProcessInfo.processInfo.systemUptime }
