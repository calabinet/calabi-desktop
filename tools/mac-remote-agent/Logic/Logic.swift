import Foundation

// Pure decisions of the guard. No AppKit here, so the tests build anywhere swiftc runs.

enum EventVerdict { case pass, drop }

/// Hardware events have no source process (pid 0). Events synthesised by other
/// processes carry their pid, and the agent's own injected events carry `ownTag`.
func verdict(sourcePid: Int64, userData: Int64, ownTag: Int64) -> EventVerdict {
    if userData == ownTag { return .pass }
    return sourcePid == 0 ? .drop : .pass
}

enum GuardCommand: Equatable {
    case arm, disarm, ping, ending

    static func parse(_ line: String) -> GuardCommand? {
        switch line.trimmingCharacters(in: .whitespaces) {
        case "arm": return .arm
        case "disarm": return .disarm
        case "ping": return .ping
        case "ending": return .ending
        default: return nil
        }
    }
}

/// Local escape gesture: hold Control+Option+Command and press Esc three
/// times within three seconds.
struct ExitChordDetector {
    static let escKeyCode: Int64 = 53
    static let required: UInt64 = 0x40000 | 0x80000 | 0x100000  // control, option, command
    var presses: [TimeInterval] = []
    let needed = 3
    let window: TimeInterval = 3

    mutating func feedKeyDown(keyCode: Int64, flags: UInt64, isRepeat: Bool, now: TimeInterval) -> Bool {
        guard keyCode == Self.escKeyCode, !isRepeat, flags & Self.required == Self.required else { return false }
        presses = presses.filter { now - $0 <= window }
        presses.append(now)
        if presses.count >= needed { presses.removeAll(); return true }
        return false
    }
}

struct DisplaySetChange: Equatable {
    var added: [UInt32]
    var removed: [UInt32]
    var isEmpty: Bool { added.isEmpty && removed.isEmpty }
}

func diffDisplays(old: [UInt32], new: [UInt32]) -> DisplaySetChange {
    DisplaySetChange(added: new.filter { !old.contains($0) }.sorted(), removed: old.filter { !new.contains($0) }.sorted())
}

/// When the guard blacks out the physical displays: the lock
/// screen and the screen saver draw above the overlay, so while either is up the panels go black.
/// Black comes at once; it goes only after the screen has been uncovered for `settle` seconds, so
/// the overlay is surely back above the unlocked desktop before the panels light up.
struct BlackoutPolicy {
    var settle: TimeInterval = 0.5
    private(set) var on = false
    private var clearSince: TimeInterval?

    enum Change: Equatable { case engage, release }

    mutating func update(covered: Bool, now: TimeInterval) -> Change? {
        if covered {
            clearSince = nil
            if !on { on = true; return .engage }
            return nil
        }
        guard on else { return nil }
        if let since = clearSince {
            if now - since >= settle { on = false; clearSince = nil; return .release }
        } else {
            clearSince = now
        }
        return nil
    }
}

/// The daemon pings regularly; silence for longer than `timeout` while armed means fail closed.
struct HeartbeatMonitor {
    let timeout: TimeInterval
    var last: TimeInterval
    mutating func beat(now: TimeInterval) { last = now }
    func expired(now: TimeInterval) -> Bool { now - last > timeout }
}

struct OverlayRect: Equatable {
    var x: Double
    var y: Double
    var width: Double
    var height: Double

    var minX: Double { x }
    var minY: Double { y }
    var maxX: Double { x + width }
    var maxY: Double { y + height }

    func contains(_ inner: OverlayRect) -> Bool {
        minX <= inner.minX && minY <= inner.minY && maxX >= inner.maxX && maxY >= inner.maxY
    }

    func overlaps(_ other: OverlayRect) -> Bool {
        minX < other.maxX && maxX > other.minX && minY < other.maxY && maxY > other.minY
    }
}

/// Computes the Cocoa-coordinate backdrop frame for `screen`.
///
/// In AppKit (Cocoa), +Y points upward while in WindowServer (CoreGraphics), +Y points downward.
/// When a display switches from a higher scale (e.g. 150%, 1280x720 pt) to a lower scale (e.g. 100%,
/// 1920x1080 pt), WindowServer expands the display rightward (+X) and downward (-Cocoa Y / +CG Y).
/// Anchoring from the screen's top-left (minX, maxY) and pre-covering at least `minExtent` rightward
/// and downward (plus `upMargin` upward) keeps the new area covered before any reconfiguration
/// callback runs, and keeps the CoreGraphics frame invariant across scale changes so the backdrop
/// never shrinks or moves.
///
/// When multiple non-mirrored screens exist, macOS ("Displays have separate Spaces") assigns each
/// window to whichever screen has the largest intersection with it, so edges that would encroach on
/// another screen are trimmed back to that neighbor's boundary.
func overlayBackdropRect(
    for screen: OverlayRect,
    among all: [OverlayRect],
    minExtent: Double = 4096,
    margin: Double = 256,
    upMargin: Double = 2560
) -> OverlayRect {
    var left = screen.minX - margin
    var right = max(screen.maxX + margin, screen.minX + minExtent + margin)
    var bottom = min(screen.minY - margin, screen.maxY - minExtent - margin)
    let topPad = screen.height > minExtent ? margin : upMargin
    var top = screen.maxY + topPad

    for other in all where other != screen {
        let cur = OverlayRect(x: left, y: bottom, width: right - left, height: top - bottom)
        guard cur.overlaps(other) else { continue }
        if other.minX >= screen.maxX {
            right = max(screen.maxX, min(right, other.minX))
        } else if other.maxX <= screen.minX {
            left = min(screen.minX, max(left, other.maxX))
        } else if other.minY >= screen.maxY {
            top = max(screen.maxY, min(top, other.minY))
        } else if other.maxY <= screen.minY {
            bottom = min(screen.minY, max(bottom, other.maxY))
        }
    }
    return OverlayRect(x: left, y: bottom, width: right - left, height: top - bottom)
}

// MARK: - The Mac's own sound while its sound plays on the controller

/// One output device's state before a session silenced it, kept in a file until it is put back.
struct SavedAudioState: Codable, Equatable {
    var uid: String        // the device's persistent id (its object id changes when it comes back)
    var mute: UInt32?      // nil: the device has no mute control
    var volume: Float32?   // nil: no volume control
    var at: Double         // seconds since 1970, when it was noted
}

enum AudioRestoreBook {
    /// Entries for a device that is not there are kept this long, for when it comes back.
    static let keepMissing: Double = 7 * 24 * 3600

    /// Notes a device's original state. A device already noted keeps its first entry: that is the
    /// owner's state, the later ones are what the session itself set.
    static func note(_ list: [SavedAudioState], _ entry: SavedAudioState) -> [SavedAudioState] {
        list.contains(where: { $0.uid == entry.uid }) ? list : list + [entry]
    }

    /// What stays in the file after a restore pass: devices that were not there to restore, unless
    /// they were noted too long ago.
    static func afterRestore(_ list: [SavedAudioState], present: Set<String>, now: Double) -> [SavedAudioState] {
        list.filter { !present.contains($0.uid) && now - $0.at < keepMissing }
    }
}

/// How to silence an output device: its mute control, else its volume, else it cannot be silenced
/// (the sound then plays on both sides and the controller says so).
enum SilenceMethod: Equatable { case mute, volume, none }
func silenceMethod(canMute: Bool, canSetVolume: Bool) -> SilenceMethod {
    canMute ? .mute : canSetVolume ? .volume : .none
}

/// Returns true for macOS's standard Enter/Exit Full Screen shortcuts (⌃⌘F or F11).
func isFullscreenShortcut(keyCode: Int64, flags: UInt64) -> Bool {
    let ctrl: UInt64 = 0x40000
    let cmd: UInt64 = 0x100000
    let opt: UInt64 = 0x80000
    let shift: UInt64 = 0x20000
    let mods = flags & (ctrl | cmd | opt | shift)
    if keyCode == 3 && mods == (ctrl | cmd) { return true }
    if keyCode == 103 && mods == 0 { return true } // F11
    return false
}

/// Returns true for menu item titles that toggle native macOS full screen.
func isFullscreenMenuTitle(_ title: String?) -> Bool {
    guard let t = title?.lowercased(), !t.isEmpty else { return false }
    return t.contains("full screen") || t.contains("fullscreen") || t.contains("全屏")
}

/// Schedules periodic badge visibility over hardware gamma blackout:
/// shows the "being used remotely" badge for `initialShow` seconds right after the session unlocks,
/// then keeps physical displays under hardware gamma blackout for `blackDuration` seconds and
/// reveals the badge for `revealDuration` seconds each cycle. Any active suppression (lock screen,
/// browser/player frontmost, or fullscreen transition) immediately forces hardware gamma blackout.
struct BadgeRevealSchedule {
    let initialShow: TimeInterval
    let blackDuration: TimeInterval
    let revealDuration: TimeInterval
    private var phaseStart: TimeInterval?
    private var showing = true
    private var initialDone = false

    init(initialShow: TimeInterval = 10.0, blackDuration: TimeInterval = 60.0, revealDuration: TimeInterval = 5.0) {
        self.initialShow = initialShow
        self.blackDuration = blackDuration
        self.revealDuration = revealDuration
    }

    mutating func shouldShowBadge(now: TimeInterval, suppressed: Bool) -> Bool {
        if suppressed {
            if phaseStart != nil && showing {
                showing = false
                initialDone = true
                phaseStart = now
            }
            return false
        }
        guard let start = phaseStart else {
            phaseStart = now
            showing = true
            initialDone = false
            return true
        }
        let elapsed = now - start
        if showing {
            let limit = initialDone ? revealDuration : initialShow
            if elapsed >= limit {
                showing = false
                initialDone = true
                phaseStart = now
                return false
            }
            return true
        } else {
            if elapsed >= blackDuration {
                showing = true
                phaseStart = now
                return true
            }
            return false
        }
    }
}

/// Returns true when the on-screen window list contains a real full-size macOS lock-screen /
/// screen-saver shield window (owner `loginwindow`, `LockScreen`, or `ScreenSaverEngine` at
/// screen-saver layer or above, opaque, and at least 300×200 pt).
func hasOnScreenLockWindow(_ windows: [[String: Any]]) -> Bool {
    let owners: Set<String> = ["loginwindow", "lockscreen", "screensaverengine"]
    for w in windows {
        guard let owner = (w["kCGWindowOwnerName"] as? String)?.lowercased(),
              owners.contains(owner) else { continue }
        let layer = (w["kCGWindowLayer"] as? NSNumber)?.intValue ?? 0
        guard layer >= 1000 else { continue }
        let alpha = (w["kCGWindowAlpha"] as? NSNumber)?.doubleValue ?? 1.0
        guard alpha >= 0.95 else { continue }
        if let bounds = w["kCGWindowBounds"] as? [String: Any] {
            let width = (bounds["Width"] as? NSNumber)?.doubleValue ?? 0
            let height = (bounds["Height"] as? NSNumber)?.doubleValue ?? 0
            if width >= 300 && height >= 200 { return true }
        }
    }
    return false
}
