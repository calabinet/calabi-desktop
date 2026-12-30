import Foundation

/// Line-oriented client for the agent's local Unix socket. The daemon listens; the
/// agent connects and talks in short text lines.
final class LineSocket {
    private var fd: Int32 = -1
    private let writeLock = NSLock()
    var onLine: ((String) -> Void)?
    var onClose: (() -> Void)?

    func connect(path: String) -> Bool {
        let s = socket(AF_UNIX, SOCK_STREAM, 0)
        if s < 0 { return false }
        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let cap = MemoryLayout.size(ofValue: addr.sun_path)
        guard path.utf8.count < cap else { close(s); return false }
        withUnsafeMutablePointer(to: &addr.sun_path) { p in
            p.withMemoryRebound(to: CChar.self, capacity: cap) { _ = strncpy($0, path, cap - 1) }
        }
        let ok = withUnsafePointer(to: &addr) { p in
            p.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(s, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        if ok != 0 { close(s); return false }
        var noSigPipe: Int32 = 1
        setsockopt(s, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size))
        fd = s
        return true
    }

    /// Reads lines on a background thread until the peer closes, then calls onClose once.
    func startReading() {
        let s = fd
        Thread.detachNewThread { [weak self] in
            var pending = Data()
            var buffer = [UInt8](repeating: 0, count: 4096)
            while true {
                let n = read(s, &buffer, buffer.count)
                if n <= 0 { break }
                pending.append(buffer, count: n)
                while let nl = pending.firstIndex(of: 0x0A) {
                    let line = String(data: pending[pending.startIndex..<nl], encoding: .utf8) ?? ""
                    pending.removeSubrange(pending.startIndex...nl)
                    self?.onLine?(line.trimmingCharacters(in: .whitespacesAndNewlines))
                }
            }
            self?.onClose?()
        }
    }

    func send(_ line: String) {
        writeLock.lock(); defer { writeLock.unlock() }
        guard fd >= 0, let data = (line + "\n").data(using: .utf8) else { return }
        data.withUnsafeBytes { raw in
            var off = 0
            while off < raw.count {
                let n = write(fd, raw.baseAddress! + off, raw.count - off)
                if n <= 0 { return }
                off += n
            }
        }
    }
}
