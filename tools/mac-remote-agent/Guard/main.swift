import AppKit
var signalSources: [DispatchSourceSignal] = []

// calabi-guard: covers every display with a black window, drops local keyboard and mouse
// input, and fails closed (locks the screen) whenever anything goes wrong.

var socketPath = ""
var failAction = "sleep"          // "none" is for tests, so they do not lock the machine
var heartbeatTimeout: TimeInterval = 6
var args = Array(CommandLine.arguments.dropFirst())
while !args.isEmpty {
    let a = args.removeFirst()
    switch a {
    case "--socket": socketPath = args.isEmpty ? "" : args.removeFirst()
    case "--fail-action": failAction = args.isEmpty ? "sleep" : args.removeFirst()
    case "--heartbeat-timeout": heartbeatTimeout = TimeInterval(args.isEmpty ? "6" : args.removeFirst()) ?? 6
    default: FileHandle.standardError.write("unknown argument \(a)\n".data(using: .utf8)!); exit(64)
    }
}
if socketPath.isEmpty { FileHandle.standardError.write("usage: calabi-guard --socket PATH [--fail-action sleep|none] [--heartbeat-timeout SECONDS]\n".data(using: .utf8)!); exit(64) }

let app = NSApplication.shared
app.setActivationPolicy(.accessory)

let link = LineSocket()
let overlays = OverlayManager()
let inputTap = InputTap()
var armed = false
var ending = false
var closing = false
var heartbeat = HeartbeatMonitor(timeout: heartbeatTimeout, last: monotonicNow())
// The lock screen and the screen saver draw above the overlay; while one of them is up the
// physical displays are blacked out through their gamma tables.
let blackout = GammaBlackout()
let screenSaverMonitor = ScreenSaverMonitor()
var blackoutPolicy = BlackoutPolicy()
var badgeSchedule = BadgeRevealSchedule(initialShow: 10.0, blackDuration: 60.0, revealDuration: 5.0)
var blackoutTimer: Timer?
var spaceBlackoutTimer: Timer?
var spaceBlackoutActive = false
var spaceBlackoutDeadline: TimeInterval = 0

func syncGammaBlackout(now: TimeInterval = monotonicNow(), reason: String) {
    guard !ending && !closing else { return }
    let suppressed = blackoutPolicy.on || spaceBlackoutActive
    let showBadge = badgeSchedule.shouldShowBadge(now: now, suppressed: suppressed)
    let wantBlack = suppressed || !showBadge
    if wantBlack {
        // Hide the badge window while gamma blackout is active so display mode/scale changes
        // (which momentarily bypass the hardware gamma LUT on Apple Silicon) only ever see the
        // solid-black backdrop underneath instead of flashing the badge icon/text.
        overlays.setBadgesVisible(false)
        if !blackout.engaged {
            let why = suppressed ? reason : "periodic blackout"
            if !blackout.engage(reason: why) { agentLog("blackout: no display could be blacked out (\(why))") }
        }
    } else {
        overlays.setBadgesVisible(true)
        if blackout.engaged {
            blackout.release(reason: "badge reveal")
        }
    }
}

/// Briefly holds the physical displays black through hardware gamma during a Space / native
/// fullscreen transition, then restores gamma to reveal the badge overlay again. Extending only
/// pushes the deadline forward so a shorter Space-change pulse never truncates a 1.5s pre-trigger.
func pulseSpaceBlackout(duration: TimeInterval = 0.6, reason: String = "space transition") {
    guard !ending && !closing && !blackoutPolicy.on else { return }
    let now = monotonicNow()
    spaceBlackoutDeadline = max(spaceBlackoutDeadline, now + duration)
    spaceBlackoutActive = true
    syncGammaBlackout(reason: reason)
    spaceBlackoutTimer?.invalidate()
    let remaining = max(0.05, spaceBlackoutDeadline - now)
    let t = Timer(timeInterval: remaining, repeats: false) { _ in
        spaceBlackoutTimer = nil
        spaceBlackoutDeadline = 0
        guard spaceBlackoutActive else { return }
        spaceBlackoutActive = false
        syncGammaBlackout(reason: "space settled")
    }
    RunLoop.main.add(t, forMode: .common)
    spaceBlackoutTimer = t
}

func updateBlackout() {
    let now = monotonicNow()
    let covered = sessionScreenLocked() || screenSaverMonitor.running
    var reason = "periodic blackout"
    switch blackoutPolicy.update(covered: covered, now: now) {
    case .engage?:
        spaceBlackoutTimer?.invalidate()
        spaceBlackoutTimer = nil
        spaceBlackoutActive = false
        spaceBlackoutDeadline = 0
        reason = "lock screen or screen saver"
        link.send("blackout state=on")
    case .release?:
        spaceBlackoutTimer?.invalidate()
        spaceBlackoutTimer = nil
        spaceBlackoutActive = false
        spaceBlackoutDeadline = 0
        reason = "unlocked"
        link.send("blackout state=off")
    case nil: break
    }
    syncGammaBlackout(now: now, reason: reason)
}

func startBlackoutWatch() {
    screenSaverMonitor.onChange = { updateBlackout() }
    screenSaverMonitor.start()
    // Before "armed" goes out: a session that starts on a locked Mac is black before the daemon
    // wakes the display or lets go of its own blackout.
    updateBlackout()
    blackoutTimer?.invalidate()
    let t = Timer(timeInterval: 0.05, repeats: true) { _ in updateBlackout(); PointerHider.enforce() }
    RunLoop.main.add(t, forMode: .common)
    blackoutTimer = t
}

/// Lock the screen first, leave the overlays up while the display goes to sleep, then exit.
/// Dropping the overlays first would show the desktop for the moment the lock takes to apply.
func failClosed(_ reason: String) {
    if closing { return }
    closing = true
    agentLog("FAIL CLOSED: \(reason)")
    link.send("fail reason=\(reason.replacingOccurrences(of: " ", with: "_"))")
    LocalAudio.restoreAll()
    if armed && failAction == "sleep" {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/pmset")
        p.arguments = ["displaysleepnow"]
        try? p.run()
        p.waitUntilExit()
        Thread.sleep(forTimeInterval: 1.5)
    }
    exit(armed ? 3 : 2)
}

func disarmAndExit() {
    if closing { return }
    closing = true
    inputTap.stop()
    PointerHider.show()
    overlays.stop()
    // The daemon locks the Mac before it disarms. When `ending` was received, the daemon's own
    // blackout helper holds the physical displays black until they sleep; calling
    // CGDisplayRestoreColorSyncSettings() here would undo that blackout and flash the desktop.
    blackoutTimer?.invalidate()
    screenSaverMonitor.stop()
    spaceBlackoutTimer?.invalidate()
    spaceBlackoutTimer = nil
    spaceBlackoutActive = false
    if !ending {
        blackout.release(reason: "disarm")
    }
    LocalAudio.restoreAll()   // the capture process silenced the Mac for the session; it may have died
    if PointerHider.reshown > 0 { agentLog("pointer hidden again \(PointerHider.reshown) time(s)") }
    link.send("disarmed dropped=\(inputTap.dropped)")
    usleep(100_000)
    exit(0)
}

func arm() {
    if armed { link.send("armed displays=\(overlays.displayIDs.count)"); return }
    // Display changes (including closing the lid in clamshell mode or unplugging an external
    // monitor) keep the session running without proactively locking the Mac;
    // OverlayManager covers every active display.
    overlays.onDisplaysChanged = { ids in
        link.send("displays n=\(ids.count)")
    }
    overlays.onSpaceChanged = {
        pulseSpaceBlackout()
    }
    inputTap.onReenabled = { count in
        agentLog("event tap was disabled by the system and has been re-enabled (\(count))")
        link.send("tap-reenabled count=\(count)")
    }
    inputTap.onExitChord = {
        agentLog("local exit gesture")
        link.send("local-exit")
        failClosed("local exit gesture")
    }
    let armStart = monotonicNow()
    startBlackoutWatch()
    let blackoutReady = monotonicNow()
    overlays.start()
    let overlayReady = monotonicNow()
    armed = true  // from here on any failure must lock the screen
    guard !overlays.windows.isEmpty else { failClosed("no overlay window could be created"); return }
    guard inputTap.start() else { failClosed("input blocking could not be enabled (missing permission?)"); return }
    let inputReady = monotonicNow()
    PointerHider.hide()
    heartbeat.beat(now: monotonicNow())
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.25) {
        guard overlays.allVisible else { failClosed("overlay not visible on every display"); return }
        agentLog("armed: \(overlays.displayIDs.count) display(s)")
        let visible = monotonicNow()
        link.send("armed displays=\(overlays.displayIDs.count)"
            + " blackout_ms=\(Int((blackoutReady - armStart) * 1000))"
            + " overlay_ms=\(Int((overlayReady - blackoutReady) * 1000))"
            + " input_ms=\(Int((inputReady - overlayReady) * 1000))"
            + " visible_ms=\(Int((visible - inputReady) * 1000))")
    }
}

link.onLine = { line in
    DispatchQueue.main.async {
        switch GuardCommand.parse(line) {
        case .arm?: arm()
        case .disarm?: disarmAndExit()
        case .ping?: heartbeat.beat(now: monotonicNow()); link.send("pong")
        case .ending?:
            ending = true
            spaceBlackoutTimer?.invalidate()
            spaceBlackoutTimer = nil
            spaceBlackoutActive = false
            overlays.hideBadges()
        case nil: agentLog("ignored unknown command")
        }
    }
}
link.onClose = {
    DispatchQueue.main.async {
        if armed { failClosed("connection to the service was lost") }
        else { agentLog("connection closed before arming; exiting"); exit(0) }
    }
}

guard link.connect(path: socketPath) else {
    agentLog("cannot connect to \(socketPath)")
    exit(2)
}
link.startReading()
link.send("hello pid=\(getpid())")

Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { _ in
    if armed && heartbeat.expired(now: monotonicNow()) { failClosed("no heartbeat from the service") }
}
for sig in [SIGTERM, SIGINT, SIGHUP] {
    signal(sig, SIG_IGN)
    let source = DispatchSource.makeSignalSource(signal: sig, queue: .main)
    source.setEventHandler { failClosed("terminated by signal \(sig)") }
    source.resume()
    signalSources.append(source)
}
agentLog("guard started, waiting for arm")
app.run()
