import AppKit

// Finder's "Paste Remote Files" for files copied on the controller. The
// Finder extension and its host app, CalabiRemoteFiles.app, are the ones remote Windows uses
// (tools/rdp-finder-menu): the extension shows the item while the pasteboard carries the offer's
// mark, and the host passes the click on over a loopback socket with a session token. The capture
// process starts the host as its child for a session that copies files, answers it here, and stops it
// at the end. Paths are never logged.
final class FinderMenu {
    /// Pastes the offer into the folder open as the descriptor; false when it cannot now. Main queue.
    var paste: ((String, Int32) -> Bool)?

    private var listener: Int32 = -1
    private var token = ""
    private var host: Process?

    /// Where the host is in an installed Calabi: next to CalabiRemoteAgent.app.
    private static var app: URL {
        Bundle.main.bundleURL.deletingLastPathComponent().appendingPathComponent("CalabiRemoteFiles.app")
    }

    func start() {
        guard host == nil, listener < 0 else { return }
        let app = FinderMenu.app
        let exe = app.appendingPathComponent("Contents/MacOS/RemoteFiles")
        guard FileManager.default.isExecutableFile(atPath: exe.path) else {
            agentLog("no Finder menu host here; files paste with ⌘V only")
            return
        }
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_addr.s_addr = in_addr_t(INADDR_LOOPBACK).bigEndian
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        guard fd >= 0 else { return }
        _ = fcntl(fd, F_SETFD, FD_CLOEXEC)
        var size = socklen_t(MemoryLayout<sockaddr_in>.size)
        let bound = withUnsafeMutablePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, size) == 0 && listen(fd, 8) == 0 && getsockname(fd, $0, &size) == 0
            }
        }
        guard bound else { close(fd); return }
        listener = fd
        token = UUID().uuidString + UUID().uuidString
        let port = UInt16(bigEndian: address.sin_port)
        let token = self.token
        let serving = dup(fd)
        DispatchQueue.global(qos: .utility).async { [weak self] in
            // Register and enable the extension and the host's URL scheme, as remote Windows does.
            for (tool, args) in [("/usr/bin/pluginkit", ["-a", app.appendingPathComponent("Contents/PlugIns/RemoteMenu.appex").path]),
                                 ("/usr/bin/pluginkit", ["-e", "use", "-i", "net.calabi.rdp-finder-menu.extension"]),
                                 ("/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister", ["-f", app.path])] {
                let p = Process()
                p.executableURL = URL(fileURLWithPath: tool)
                p.arguments = args
                p.standardOutput = FileHandle.nullDevice
                p.standardError = FileHandle.nullDevice
                if (try? p.run()) != nil { p.waitUntilExit() }
            }
            DispatchQueue.main.async { self?.launch(exe, port: port, token: token) }
            while true {
                let client = accept(serving, nil, nil)
                if client < 0 { if errno == EINTR { continue } else { break } }
                // One request at a time; the host sends one at a time.
                FinderMenu.serve(client, token: token) { op, request in self?.answer(op, request) ?? ["ok": false] }
            }
            close(serving)
        }
    }

    private func launch(_ exe: URL, port: UInt16, token: String) {
        guard listener >= 0, host == nil else { return }
        let p = Process()
        p.executableURL = exe
        var env = ProcessInfo.processInfo.environment
        env["CALABI_FP_PORT"] = String(port)
        env["CALABI_FP_TOKEN"] = token
        p.environment = env
        p.standardInput = FileHandle.nullDevice
        p.standardOutput = FileHandle.nullDevice
        p.standardError = FileHandle.nullDevice
        do { try p.run(); host = p; agentLog("Finder menu host started") } catch { agentLog("Finder menu host did not start") }
    }

    /// Called off the main queue for each request of the host.
    private func answer(_ op: String, _ request: [String: Any]) -> [String: Any] {
        switch op {
        case "catalog":
            // The host's heartbeat: it quits when the session is gone.
            return ["ok": true, "files": [Any]()]
        case "paste":
            guard let offer = request["offer"] as? String, let path = request["destination"] as? String,
                  validPasteDestination(path) else {
                agentLog("Finder menu paste rejected: invalid destination or offer")
                return ["ok": false]
            }
            // Opening may wait for the person to allow the folder: not on the main queue.
            let dir = open(path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
            if dir < 0 {
                let err = errno
                if err == EPERM || err == EACCES {
                    // Protected folders (e.g. ~/Downloads, ~/Desktop, ~/Documents) may be denied
                    // to the background agent by macOS TCC. Fall back to receiving into our cache
                    // folder and pasting via NSPasteboard + ⌘V so Finder itself writes the files.
                    agentLog("Finder menu folder open denied (errno=\(err)); falling back to pasteboard paste")
                    var accepted = false
                    DispatchQueue.main.sync { accepted = self.paste?(offer, -1) ?? false }
                    return ["ok": accepted]
                }
                agentLog("Finder menu folder open failed (errno=\(err))")
                return ["ok": false]
            }
            var accepted = false
            DispatchQueue.main.sync { accepted = self.paste?(offer, dir) ?? { close(dir); return false }() }
            return ["ok": accepted]
        default:
            return ["ok": false]
        }
    }

    static func serve(_ fd: Int32, token: String, answer: (String, [String: Any]) -> [String: Any]) {
        defer { close(fd) }
        var timeout = timeval(tv_sec: 15, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
        var one: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
        var line: [UInt8] = []
        var byte: UInt8 = 0
        while line.count < 16384 {
            let n = read(fd, &byte, 1)
            if n < 0 && errno == EINTR { continue }
            if n != 1 { break }
            if byte == 10 { break }
            line.append(byte)
        }
        var reply: [String: Any] = ["ok": false]
        if byte == 10, let request = (try? JSONSerialization.jsonObject(with: Data(line))) as? [String: Any],
           let given = request["token"] as? String, sameToken(given, token), let op = request["op"] as? String {
            reply = answer(op, request)
        }
        var out = [UInt8]((try? JSONSerialization.data(withJSONObject: reply)) ?? Data("{}".utf8))
        out.append(10)
        var sent = 0
        while sent < out.count {
            let n = out[sent...].withUnsafeBytes { write(fd, $0.baseAddress, $0.count) }
            if n < 0 && errno == EINTR { continue }
            if n <= 0 { break }
            sent += n
        }
    }

    /// Session end: the host quits and its lock is released.
    func stop() {
        if listener >= 0 { shutdown(listener, SHUT_RDWR); close(listener); listener = -1 }
        if let p = host, p.isRunning { p.terminate() }
        host = nil
    }
}
