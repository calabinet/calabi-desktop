import Foundation

// Stand-in for the daemon during tests: listens on a socket, waits for the guard to connect,
// then runs a script. Lines of the script:
//   send TEXT            send one line to the guard
//   expect PREFIX [S]    wait up to S seconds (default 5) for a line starting with PREFIX
//   sleep S
//   pinging S            send ping once a second for S seconds
//   kill9                SIGKILL the guard and report how long until the socket closes
//   expect-eof [S]       wait for the guard to close the connection
// Usage: driver SOCKET_PATH SCRIPT_FILE

func stamp() -> String {
    let f = DateFormatter(); f.dateFormat = "HH:mm:ss.SSS"; return f.string(from: Date())
}
func say(_ s: String) { print("[\(stamp())] \(s)"); fflush(stdout) }

let path = CommandLine.arguments[1]
let script = try! String(contentsOfFile: CommandLine.arguments[2]).split(separator: "\n").map(String.init)

unlink(path)
let ls = socket(AF_UNIX, SOCK_STREAM, 0)
var addr = sockaddr_un()
addr.sun_family = sa_family_t(AF_UNIX)
let cap = MemoryLayout.size(ofValue: addr.sun_path)
withUnsafeMutablePointer(to: &addr.sun_path) { p in
    p.withMemoryRebound(to: CChar.self, capacity: cap) { _ = strncpy($0, path, cap - 1) }
}
_ = withUnsafePointer(to: &addr) { p in
    p.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(ls, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) }
}
chmod(path, 0o666)
listen(ls, 1)
say("listening on \(path)")
let fd = accept(ls, nil, nil)
var peerPid: pid_t = 0
var peerLen = socklen_t(MemoryLayout<pid_t>.size)
getsockopt(fd, SOL_LOCAL, LOCAL_PEERPID, &peerPid, &peerLen)
say("guard connected, pid \(peerPid)")

let lock = NSLock()
var lines: [String] = []
var closedAt: Date?
Thread.detachNewThread {
    var pending = Data(); var buf = [UInt8](repeating: 0, count: 4096)
    while true {
        let n = read(fd, &buf, buf.count)
        if n <= 0 { lock.lock(); closedAt = Date(); lock.unlock(); say("<- connection closed"); return }
        pending.append(buf, count: n)
        while let nl = pending.firstIndex(of: 0x0A) {
            let l = String(data: pending[pending.startIndex..<nl], encoding: .utf8) ?? ""
            pending.removeSubrange(pending.startIndex...nl)
            lock.lock(); lines.append(l); lock.unlock()
            say("<- \(l)")
        }
    }
}
func send(_ s: String) { say("-> \(s)"); _ = (s + "\n").withCString { write(fd, $0, strlen($0)) } }
func waitFor(_ prefix: String, _ timeout: Double) -> Bool {
    let end = Date().addingTimeInterval(timeout)
    while Date() < end {
        lock.lock()
        if let i = lines.firstIndex(where: { $0.hasPrefix(prefix) }) { lines.remove(at: i); lock.unlock(); return true }
        lock.unlock()
        usleep(10_000)
    }
    return false
}
var exitCode: Int32 = 0
for raw in script {
    let parts = raw.split(separator: " ", maxSplits: 2).map(String.init)
    guard let cmd = parts.first, !cmd.hasPrefix("#") else { continue }
    switch cmd {
    case "send": send(parts.dropFirst().joined(separator: " "))
    case "expect":
        let t = parts.count > 2 ? Double(parts[2]) ?? 5 : 5
        if !waitFor(parts[1], t) { say("EXPECT FAILED: \(parts[1])"); exitCode = 1 }
    case "sleep": Thread.sleep(forTimeInterval: Double(parts[1]) ?? 1)
    case "pinging":
        for _ in 0..<Int(Double(parts[1]) ?? 1) { send("ping"); Thread.sleep(forTimeInterval: 1) }
    case "kill9":
        let t0 = Date(); say("kill -9 \(peerPid)"); kill(peerPid, SIGKILL)
        while Date().timeIntervalSince(t0) < 3 { lock.lock(); let c = closedAt; lock.unlock(); if let c = c { say(String(format: "socket closed %.0f ms after kill", c.timeIntervalSince(t0) * 1000)); break }; usleep(1000) }
    case "expect-eof":
        let end = Date().addingTimeInterval(Double(parts.count > 1 ? parts[1] : "5") ?? 5)
        while Date() < end { lock.lock(); let c = closedAt; lock.unlock(); if c != nil { break }; usleep(10_000) }
        lock.lock(); if closedAt == nil { say("EXPECT-EOF FAILED"); exitCode = 1 }; lock.unlock()
    default: say("unknown script command \(cmd)")
    }
}
exit(exitCode)
