import AppKit
import os

/// Drops hardware keyboard and mouse events for the whole session, lets everything
/// that did not come from hardware (the agent's own remote input) through, and
/// detaches the pointer so it cannot be moved locally.
///
/// The CGEventTap runs on its own high-priority Thread/CFRunLoop so main-thread timers and
/// AppKit work never stall mouse or keyboard input.
final class InputTap {
    private let stateLock = NSLock()
    private var tap: CFMachPort?
    private var source: CFRunLoopSource?
    private var tapRunLoop: CFRunLoop?
    private var tapThread: Thread?
    private var chord = ExitChordDetector()
    private var _dropped = 0
    private var _reenabled = 0
    private var pointerDetached = false
    var onReenabled: ((Int) -> Void)?
    var onExitChord: (() -> Void)?

    var dropped: Int {
        stateLock.lock(); defer { stateLock.unlock() }
        return _dropped
    }

    var reenabled: Int {
        stateLock.lock(); defer { stateLock.unlock() }
        return _reenabled
    }

    private static let types: [CGEventType] = {
        var t: [CGEventType] = [
            .keyDown, .keyUp, .flagsChanged, .leftMouseDown, .leftMouseUp, .rightMouseDown, .rightMouseUp,
            .mouseMoved, .leftMouseDragged, .rightMouseDragged, .scrollWheel,
            .otherMouseDown, .otherMouseUp, .otherMouseDragged,
        ]
        if let media = CGEventType(rawValue: 14) { t.append(media) }  // media and brightness keys
        return t
    }()

    func start() -> Bool {
        let mask: CGEventMask = Self.types.reduce(0) { $0 | (CGEventMask(1) << CGEventMask($1.rawValue)) }
        let ready = DispatchSemaphore(value: 0)
        var created = false

        let thread = Thread { [weak self] in
            guard let self = self else { ready.signal(); return }
            guard let t = CGEvent.tapCreate(
                tap: .cgSessionEventTap, place: .headInsertEventTap, options: .defaultTap, eventsOfInterest: mask,
                callback: { _, type, event, info in
                    guard let info = info else { return Unmanaged.passUnretained(event) }
                    return Unmanaged<InputTap>.fromOpaque(info).takeUnretainedValue().handle(type, event)
                }, userInfo: Unmanaged.passUnretained(self).toOpaque()
            ) else {
                ready.signal()
                return
            }
            let src = CFMachPortCreateRunLoopSource(nil, t, 0)
            let rl = CFRunLoopGetCurrent()
            CFRunLoopAddSource(rl, src, .commonModes)
            CGEvent.tapEnable(tap: t, enable: true)

            self.stateLock.lock()
            self.tap = t
            self.source = src
            self.tapRunLoop = rl
            self.stateLock.unlock()

            created = true
            ready.signal()
            CFRunLoopRun()
        }
        thread.name = "net.calabi.remote-agent.input-tap"
        thread.qualityOfService = .userInteractive
        tapThread = thread
        thread.start()
        ready.wait()

        guard created else {
            tapThread = nil
            return false
        }
        // Dropping events does not stop the pointer, because WindowServer still moves it (hot
        // corners, edge reveals). Detach it from the hardware; injected moves still work.
        pointerDetached = CGAssociateMouseAndMouseCursorPosition(0) == .success
        if !pointerDetached {
            stop()
            return false
        }
        return true
    }

    func stop() {
        if pointerDetached { _ = CGAssociateMouseAndMouseCursorPosition(1); pointerDetached = false }
        stateLock.lock()
        let t = tap; tap = nil
        let s = source; source = nil
        let rl = tapRunLoop; tapRunLoop = nil
        stateLock.unlock()
        if let t = t { CGEvent.tapEnable(tap: t, enable: false) }
        if let rl = rl {
            if let s = s { CFRunLoopRemoveSource(rl, s, .commonModes) }
            CFRunLoopStop(rl)
        }
        tapThread = nil
    }

    private func handle(_ type: CGEventType, _ event: CGEvent) -> Unmanaged<CGEvent>? {
        if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
            stateLock.lock()
            let t = tap
            _reenabled += 1
            let count = _reenabled
            stateLock.unlock()
            if let t = t { CGEvent.tapEnable(tap: t, enable: true) }
            DispatchQueue.main.async { [weak self] in self?.onReenabled?(count) }
            return Unmanaged.passUnretained(event)
        }
        let pid = event.getIntegerValueField(.eventSourceUnixProcessID)
        let tag = event.getIntegerValueField(.eventSourceUserData)
        if verdict(sourcePid: pid, userData: tag, ownTag: ownEventTag) == .pass {
            return Unmanaged.passUnretained(event)
        }
        stateLock.lock()
        _dropped += 1
        stateLock.unlock()
        // The escape gesture is read from the hardware events that are about to be dropped.
        if type == .keyDown {
            if event.getIntegerValueField(.keyboardEventKeycode) == ExitChordDetector.escKeyCode {
                // Only Esc is logged, to tell why the gesture did or did not fire; never other keys.
                let f = event.flags.rawValue
                Logger(subsystem: "net.calabi.remote-agent", category: "guard")
                    .notice("esc keyDown flags=\(f, privacy: .public)")
            }
            let isRepeat = event.getIntegerValueField(.keyboardEventAutorepeat) != 0
            if chord.feedKeyDown(keyCode: event.getIntegerValueField(.keyboardEventKeycode),
                                 flags: event.flags.rawValue, isRepeat: isRepeat, now: monotonicNow()) {
                DispatchQueue.main.async { [weak self] in self?.onExitChord?() }
            }
        }
        return nil
    }
}

// Hiding the pointer from a background process (the guard is never the active app). Both are private
// but long-standing; the hide belongs to this process, so the pointer comes back by itself if it ends.
@_silgen_name("_CGSDefaultConnection") private func _CGSDefaultConnection() -> Int32
@_silgen_name("CGSSetConnectionProperty") private func CGSSetConnectionProperty(_ c: Int32, _ target: Int32, _ key: CFString, _ value: CFTypeRef) -> Int32

/// The pointer is hidden while the session runs: the real screens mirror the remote one, so the
/// pointer the controller moves would otherwise move on the Mac, above the overlay. The controller
/// draws its own. Measured on a real Mac, 2026-12-16: hidden on the screens and in the picture.
enum PointerHider {
    private static var hidden = false

    static func hide() {
        guard !hidden else { return }
        let c = _CGSDefaultConnection()
        _ = CGSSetConnectionProperty(c, c, "SetsCursorInBackground" as CFString, kCFBooleanTrue)
        hidden = CGDisplayHideCursor(CGMainDisplayID()) == .success
        if !hidden { agentLog("the pointer could not be hidden") }
    }

    /// The system shows the pointer again on its own: when the display wakes, the screen unlocks or the
    /// displays change (measured on a real Mac, 2026-12-16: hidden at the start, shown again 0.3 s later
    /// as the display woke). Checked with the guard's 50 ms timer and hidden again when it is visible.
    static func enforce() {
        guard hidden, let visible = isVisible, visible() != 0 else { return }
        if CGDisplayHideCursor(CGMainDisplayID()) == .success { reshown += 1 }
    }
    private(set) static var reshown = 0
    // CGCursorIsVisible is marked unavailable in the SDK but still answers; looked up at run time.
    private typealias VisibleFn = @convention(c) () -> Int32
    private static let isVisible: VisibleFn? = {
        guard let p = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "CGCursorIsVisible") else { return nil }
        return unsafeBitCast(p, to: VisibleFn.self)
    }()

    static func show() {
        guard hidden else { return }
        _ = CGDisplayShowCursor(CGMainDisplayID())
        hidden = false
    }
}
