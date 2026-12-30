import Foundation

/// Client end of the binary frame protocol (Frame.swift) on a Unix socket.
final class FrameSocket {
    private var fd: Int32 = -1
    private let writeLock = NSLock()
    var onFrame: ((UInt8, [UInt8]) -> Void)?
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

    func startReading() {
        let s = fd
        Thread.detachNewThread { [weak self] in
            var decoder = FrameDecoder()
            var buffer = [UInt8](repeating: 0, count: 64 * 1024)
            while true {
                let n = read(s, &buffer, buffer.count)
                if n <= 0 { break }
                decoder.append(Array(buffer[0..<n]))
                while let f = decoder.next() { self?.onFrame?(f.type, f.payload) }
                if decoder.broken { break }
            }
            self?.onClose?()
        }
    }

    /// Returns false when the connection is gone.
    @discardableResult
    func send(_ frame: [UInt8]) -> Bool {
        writeLock.lock(); defer { writeLock.unlock() }
        guard fd >= 0 else { return false }
        return frame.withUnsafeBytes { raw -> Bool in
            var off = 0
            while off < raw.count {
                let n = write(fd, raw.baseAddress! + off, raw.count - off)
                if n <= 0 { return false }
                off += n
            }
            return true
        }
    }
}
