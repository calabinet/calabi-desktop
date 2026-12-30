import AppKit
import CoreGraphics

/// Vendor number of the agent's own virtual display (Capture/VirtualScreen.swift). It is the
/// capture source and must never be blacked out.
let calabiVirtualDisplayVendor: UInt32 = 0xCA1A

/// Blacks out the physical displays by setting their gamma tables to zero.
/// This covers what no window can: the lock screen,
/// the screen saver and the login window draw above every application window, but the gamma table
/// sits between the frame buffer and the panel, so the capture of the virtual display and the
/// system's Screen Sharing still get the real picture.
///
/// The system resets gamma when the console session switches (a login), so while engaged the
/// tables are checked every 50 ms and put back. When the process ends the system restores the
/// tables by itself; a crash therefore cannot leave a Mac with black screens.
final class GammaBlackout {
    private var timer: Timer?
    private var blacked = Set<CGDirectDisplayID>()
    private(set) var engaged = false
    private(set) var resets = 0
    private let interval: TimeInterval
    private let blind: Bool

    /// `interval` is how often the tables are checked; a reset shows the screen until then. `blind`
    /// writes the zero table every time without trusting the read-back: right after a display change
    /// the read-back in the process that made it still said black while the screen was lit for
    /// 0.08–0.12 s (real Mac, 2026-12-16). Writing the same table again changes nothing on screen.
    init(interval: TimeInterval = 0.05, blind: Bool = false) { self.interval = interval; self.blind = blind }

    static func physicalDisplays() -> [CGDirectDisplayID] {
        var n: UInt32 = 0
        guard CGGetOnlineDisplayList(0, nil, &n) == .success, n > 0 else { return [] }
        var ids = [CGDirectDisplayID](repeating: 0, count: Int(n))
        guard CGGetOnlineDisplayList(n, &ids, &n) == .success else { return [] }
        return ids.prefix(Int(n)).filter { CGDisplayVendorNumber($0) != calabiVirtualDisplayVendor }
    }

    /// Largest value in the display's current table; 0 is fully black. nil when it cannot be read.
    static func tableMax(_ d: CGDirectDisplayID) -> Float? {
        let cap = CGDisplayGammaTableCapacity(d)
        guard cap > 0 else { return nil }
        var r = [CGGammaValue](repeating: 0, count: Int(cap)), g = r, b = r
        var count: UInt32 = 0
        guard CGGetDisplayTransferByTable(d, cap, &r, &g, &b, &count) == .success else { return nil }
        let k = Int(count)
        return max(r.prefix(k).max() ?? 0, g.prefix(k).max() ?? 0, b.prefix(k).max() ?? 0)
    }

    private static func zero(_ d: CGDirectDisplayID) -> Bool {
        let cap = max(CGDisplayGammaTableCapacity(d), 2)
        let z = [CGGammaValue](repeating: 0, count: Int(cap))
        return CGSetDisplayTransferByTable(d, cap, z, z, z) == .success
    }

    /// Blacks out every physical display now and keeps them black until `release`. Returns false
    /// when no display could be blacked out.
    @discardableResult
    func engage(reason: String) -> Bool {
        if !engaged {
            engaged = true
            blacked = []
            resets = 0
            agentLog("blackout on (\(reason))")
        }
        let ok = enforce()
        if timer == nil {
            let t = Timer(timeInterval: interval, repeats: true) { [weak self] _ in self?.enforce() }
            RunLoop.main.add(t, forMode: .common)
            timer = t
        }
        return ok
    }

    /// Puts the zero table back on every physical display that lost it (a session switch, a new
    /// display, a display mode change). Returns true when at least one display is black. Also called
    /// right after a display change this process makes, so the reset does not wait for the timer.
    @discardableResult
    func enforce() -> Bool {
        guard engaged else { return false }
        var any = false
        for d in GammaBlackout.physicalDisplays() {
            if blacked.contains(d), let m = GammaBlackout.tableMax(d), m <= 0.001 { any = true; if !blind { continue } }
            else if blacked.contains(d) { resets += 1 }
            if GammaBlackout.zero(d) { blacked.insert(d); any = true }
        }
        return any
    }

    /// Gives the displays their normal colours back.
    func release(reason: String) {
        guard engaged else { return }
        engaged = false
        timer?.invalidate()
        timer = nil
        blacked = []
        CGDisplayRestoreColorSyncSettings()
        agentLog("blackout off (\(reason)), resets put back: \(resets)")
    }

    /// Keeps pumping the main run loop (so the gamma enforcement timer keeps firing) until every
    /// physical display reports asleep, or `timeout` elapses. Used right before process exit so
    /// macOS's per-process gamma restore happens only after the panel is already dark.
    func waitUntilDisplaysSleep(timeout: TimeInterval = 2.5) {
        guard engaged else { return }
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            let displays = GammaBlackout.physicalDisplays()
            if !displays.isEmpty && displays.allSatisfy({ CGDisplayIsAsleep($0) != 0 }) {
                agentLog("blackout: all physical displays asleep")
                return
            }
            enforce()
            RunLoop.main.run(mode: .default, before: Date().addingTimeInterval(0.05))
        }
        agentLog("blackout: sleep wait timed out after \(timeout)s")
    }
}

/// Whether the session's screen is locked (the lock screen is up).
func sessionScreenLocked() -> Bool {
    guard let d = CGSessionCopyCurrentDictionary() as? [String: Any] else { return false }
    return (d["CGSSessionScreenIsLocked"] as? Bool) ?? false
}

/// Locks the current graphical session immediately (equivalent to Control-Command-Q) without
/// putting the display to sleep yet, so WindowServer replaces the desktop framebuffer with the
/// lock screen before any display reconfiguration runs.
@discardableResult
func lockScreenImmediately() -> Bool {
    guard let handle = dlopen("/System/Library/PrivateFrameworks/login.framework/Versions/Current/login", RTLD_LAZY),
          let sym = dlsym(handle, "SACLockScreenImmediate") else {
        agentLog("SACLockScreenImmediate unavailable")
        return false
    }
    typealias LockFn = @convention(c) () -> Void
    unsafeBitCast(sym, to: LockFn.self)()
    agentLog("requested immediate screen lock")
    return true
}

/// Whether the screen saver is running; it draws above every window, like the lock screen.
/// Expensive to poll because `runningApplications` queries LaunchServices for every process;
/// use `ScreenSaverMonitor` in loops instead.
func screenSaverRunning() -> Bool {
    NSWorkspace.shared.runningApplications.contains { $0.bundleIdentifier == "com.apple.ScreenSaver.Engine" }
}

/// Tracks whether macOS Screen Saver is running without polling LaunchServices.
/// Seeds once on `start()` and updates from NSWorkspace + DistributedNotificationCenter events.
final class ScreenSaverMonitor {
    private static let bundleID = "com.apple.ScreenSaver.Engine"
    private(set) var running = false
    private var workspaceTokens: [NSObjectProtocol] = []
    private var distTokens: [NSObjectProtocol] = []
    var onChange: (() -> Void)?

    func start() {
        stop()
        running = screenSaverRunning()
        let ws = NSWorkspace.shared.notificationCenter
        workspaceTokens.append(ws.addObserver(
            forName: NSWorkspace.didLaunchApplicationNotification, object: nil, queue: .main
        ) { [weak self] note in
            guard let app = note.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication,
                  app.bundleIdentifier == Self.bundleID else { return }
            self?.setRunning(true)
        })
        workspaceTokens.append(ws.addObserver(
            forName: NSWorkspace.didTerminateApplicationNotification, object: nil, queue: .main
        ) { [weak self] note in
            guard let app = note.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication,
                  app.bundleIdentifier == Self.bundleID else { return }
            self?.setRunning(false)
        })
        let dist = DistributedNotificationCenter.default()
        distTokens.append(dist.addObserver(
            forName: NSNotification.Name("com.apple.screensaver.didstart"), object: nil, queue: .main
        ) { [weak self] _ in
            self?.setRunning(true)
        })
        distTokens.append(dist.addObserver(
            forName: NSNotification.Name("com.apple.screensaver.didstop"), object: nil, queue: .main
        ) { [weak self] _ in
            self?.setRunning(false)
        })
    }

    func stop() {
        let ws = NSWorkspace.shared.notificationCenter
        for t in workspaceTokens { ws.removeObserver(t) }
        workspaceTokens.removeAll()
        let dist = DistributedNotificationCenter.default()
        for t in distTokens { dist.removeObserver(t) }
        distTokens.removeAll()
    }

    private func setRunning(_ next: Bool) {
        guard running != next else { return }
        running = next
        onChange?()
    }
}

/// `calabi-capture --blackout`: run by the daemon (root, outside every login session) while
/// the Mac sits at the login window and through the hand-over to a desktop. It keeps the physical
/// displays black until its standard input closes (the daemon let go or died) or it is signalled,
/// and never longer than `limit` seconds.
func runBlackout(limit: TimeInterval) -> Never {
    // Checked every 10 ms: at the end of a session the real screens leave the mirror and change
    // mode, which resets their tables; at 50 ms the desktop showed for about 0.1 s (real Mac, 2026-12-16).
    let blackout = GammaBlackout(interval: 0.01, blind: true)
    func finish(_ why: String) -> Never {
        blackout.release(reason: why)
        exit(0)
    }
    for sig in [SIGTERM, SIGINT, SIGHUP] {
        signal(sig, SIG_IGN)
        let src = DispatchSource.makeSignalSource(signal: sig, queue: .main)
        src.setEventHandler { finish("signal \(sig)") }
        src.resume()
        signalSources.append(src)
    }
    // Standard input is a pipe from the daemon: it reaches end-of-file when the daemon closes it
    // or exits, whichever comes first.
    let stdinSource = DispatchSource.makeReadSource(fileDescriptor: 0, queue: .main)
    stdinSource.setEventHandler {
        var buf = [UInt8](repeating: 0, count: 64)
        if read(0, &buf, buf.count) <= 0 { finish("released by the service") }
    }
    stdinSource.resume()
    DispatchQueue.main.asyncAfter(deadline: .now() + limit) { finish("time limit") }
    let ok = blackout.engage(reason: "service")
    print(ok ? "on" : "none")
    fflush(stdout)
    RunLoop.main.run()
    exit(0)
}

/// `--layout`: one JSON line describing the physical displays as the system arranges them (points)
/// with their pixel sizes, for the login window mode, where the system's Screen Sharing sends all
/// displays as one picture and only the main display has the login window.
/// Mirrored displays and our own virtual display are left out.
func runLayout() -> Never {
    var screens: [[String: Any]] = []
    for d in GammaBlackout.physicalDisplays() where CGDisplayMirrorsDisplay(d) == kCGNullDirectDisplay {
        let b = CGDisplayBounds(d)
        let mode = CGDisplayCopyDisplayMode(d)
        screens.append([
            "main": CGDisplayIsMain(d) != 0,
            "x": Double(b.origin.x), "y": Double(b.origin.y),
            "w": Double(b.size.width), "h": Double(b.size.height),
            "pw": mode?.pixelWidth ?? 0, "ph": mode?.pixelHeight ?? 0,
        ])
    }
    if let data = try? JSONSerialization.data(withJSONObject: ["screens": screens]), let line = String(data: data, encoding: .utf8) {
        print(line)
    } else {
        print("{\"screens\":[]}")
    }
    fflush(stdout)
    exit(0)
}
