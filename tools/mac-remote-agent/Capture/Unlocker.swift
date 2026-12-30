import AppKit
import IOKit.pwr_mgt

/// Unlocks a locked session by typing the account password at the lock screen.
/// Wipe the input buffer on return. Only the pending typing callbacks hold the decoded text.
enum Unlocker {
    static func isLocked() -> Bool {
        guard let d = CGSessionCopyCurrentDictionary() as? [String: Any] else { return false }
        guard let v = d["CGSSessionScreenIsLocked"] else { return false }
        if let b = v as? Bool { return b }
        if let n = v as? Int { return n != 0 }
        return false
    }

    /// Whether the login that made this session has finished: the session exists, and is not locked,
    /// while macOS still shows "logging in". nil when the system does not say.
    static func loginDone() -> Bool? {
        guard let d = CGSessionCopyCurrentDictionary() as? [String: Any] else { return nil }
        return (d["kCGSessionLoginDoneKey"] as? NSNumber)?.boolValue
    }

    private static var assertion: IOPMAssertionID = 0
    static func wakeDisplay() {
        IOPMAssertionDeclareUserActivity("Calabi remote unlock" as CFString, kIOPMUserActiveLocal, &assertion)
    }

    // All transitions, including teardown, run on the capture agent's main queue.
    private static var pending: UUID?
    static func cancel() { pending = nil }

    // Send only fixed status codes, together in the final result. Never include
    // AX values, coordinates, keystrokes or per-character timing in diagnostics.
    static func unlock(password: inout [UInt8], injector: Injector,
                       completion: @escaping (Bool, String, [String]) -> Void) {
        defer { wipe(&password) }
        guard pending == nil else { return }
        guard isLocked(), !password.isEmpty else {
            completion(false, "not-locked", ["not_locked"])
            return
        }
        guard AXIsProcessTrusted() else {
            completion(false, "focus-unconfirmed", ["locked", "ax_denied"])
            return
        }
        // The password would go nowhere: say why instead of calling it wrong.
        guard !VirtualScreen.lidKeepsDark else {
            completion(false, "lid-closed", ["locked", "lid_closed"])
            return
        }
        let id = UUID()
        pending = id
        var steps = ["locked", "ax_trusted"]
        let started = monotonicNow()
        let text = String(decoding: password, as: UTF8.self)
        func finish(_ ok: Bool, _ reason: String = "") {
            guard pending == id else { return }
            pending = nil
            completion(ok, reason, steps)
        }
        func manual(_ step: String) {
            steps.append(step)
            finish(false, "focus-unconfirmed")
        }
        func stillLocked() -> Bool {
            guard pending == id else { return false }
            guard isLocked() else { finish(true); return false }
            return true
        }
        func check(_ remaining: Int) {
            guard stillLocked() else { return }
            if remaining == 0 { finish(false, "still-locked"); return }
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) { check(remaining - 1) }
        }
        func mayType(_ field: AXUIElement) -> Bool {
            guard stillLocked() else { return false }
            let state = focusState(field)
            guard stillLocked() else { return false }
            guard monotonicNow() - started < 10 else { manual("input_timeout"); return false }
            guard state == .confirmed else { manual("focus_lost"); return false }
            return true
        }
        func typeNext(_ remaining: Substring, _ field: AXUIElement) {
            if let character = remaining.first {
                guard mayType(field) else { return }
                injector.typeUnicode(String(character), gap: 0)
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.025) { typeNext(remaining.dropFirst(), field) }
            } else {
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) {
                    guard mayType(field) else { return }
                    injector.pressKey(36)
                    steps.append("submitted")
                    check(50)
                }
            }
        }
        func confirm(_ field: AXUIElement, attempt: Int) {
            guard stillLocked() else { return }
            let state = focusState(field)
            guard stillLocked() else { return }
            guard monotonicNow() - started < 6 else { manual("focus_timeout"); return }
            if state == .confirmed {
                steps.append("focus_confirmed")
                injector.pressKey(0, flags: .maskCommand) // Replace leftover text.
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) { typeNext(text[...], field) }
                return
            }
            // One focus request and at most one click. Neither is proof of focus.
            if attempt == 0 {
                let result = AXUIElementSetAttributeValue(field, kAXFocusedAttribute as CFString, kCFBooleanTrue)
                steps.append(result == .success ? "focus_set" : "focus_set_failed")
            } else if attempt == 1 {
                if let point = center(field), isSecure(field) {
                    guard stillLocked() else { return }
                    injector.click(at: point)
                    steps.append("clicked")
                } else {
                    steps.append("click_unavailable")
                }
            } else if attempt >= 4 {
                manual(state == .unavailable ? "focus_unavailable" : "focus_mismatch")
                return
            }
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.2) { confirm(field, attempt: attempt + 1) }
        }
        func locate() {
            guard stillLocked() else { return }
            // AX traversal can stall while loginwindow wakes. Keep the main queue
            // available for heartbeat, session teardown and display changes.
            DispatchQueue.global(qos: .userInitiated).async {
                let result = passwordField()
                DispatchQueue.main.async {
                    guard stillLocked() else { return }
                    switch result {
                    case .found(let field):
                        steps.append("field_found")
                        confirm(field, attempt: 0)
                    case .missing(let reason):
                        if monotonicNow() - started >= 4 {
                            manual(reason)
                        } else {
                            DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) { locate() }
                        }
                    }
                }
            }
        }
        wakeDisplay()
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.2) { locate() }
    }

    private enum Lookup {
        case found(AXUIElement)
        case missing(String)
    }
    private enum Focus { case confirmed, mismatch, unavailable }

    private static func read(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
        var value: CFTypeRef?
        return AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success ? value : nil
    }

    private static func isSecure(_ field: AXUIElement) -> Bool {
        guard read(field, kAXSubroleAttribute) as? String == "AXSecureTextField" else { return false }
        // A focused-element reference can cross process boundaries.
        var pid: pid_t = 0
        return AXUIElementGetPid(field, &pid) == .success &&
            NSRunningApplication(processIdentifier: pid)?.bundleIdentifier == "com.apple.loginwindow"
    }

    private static func focusState(_ field: AXUIElement) -> Focus {
        let system = AXUIElementCreateSystemWide()
        AXUIElementSetMessagingTimeout(system, 0.1)
        guard let focused = read(system, kAXFocusedUIElementAttribute),
              CFGetTypeID(focused) == AXUIElementGetTypeID() else { return .unavailable }
        guard CFEqual(focused, field), isSecure(field) else { return .mismatch }
        if let focusedFlag = read(field, kAXFocusedAttribute) as? Bool, !focusedFlag { return .mismatch }
        return .confirmed
    }

    // Only search loginwindow. A secure field in another app is never a target.
    private static func passwordField() -> Lookup {
        let deadline = monotonicNow() + 0.65
        var queue = NSRunningApplication.runningApplications(withBundleIdentifier: "com.apple.loginwindow")
            .map { AXUIElementCreateApplication($0.processIdentifier) }
        guard !queue.isEmpty else { return .missing("loginwindow_missing") }
        let appCount = queue.count
        var seen = 0
        var readable = false
        while seen < queue.count, seen < 400, monotonicNow() < deadline {
            let element = queue[seen]
            seen += 1
            AXUIElementSetMessagingTimeout(element, 0.1)
            if isSecure(element) { return .found(element) }
            for name in [kAXFocusedUIElementAttribute, kAXWindowsAttribute, kAXChildrenAttribute] {
                if name != kAXChildrenAttribute && seen > appCount { continue }
                guard let value = read(element, name) else { continue }
                readable = true
                if CFGetTypeID(value) == AXUIElementGetTypeID() {
                    let focused = value as! AXUIElement
                    AXUIElementSetMessagingTimeout(focused, 0.1)
                    if isSecure(focused) { return .found(focused) }
                } else if let children = value as? [AXUIElement] {
                    queue.append(contentsOf: children.prefix(max(0, 400 - queue.count)))
                }
            }
        }
        if seen < queue.count { return .missing("search_limit") }
        return .missing(readable ? "field_missing" : "ax_unreadable")
    }

    private static func center(_ field: AXUIElement) -> CGPoint? {
        guard let position = read(field, kAXPositionAttribute), let size = read(field, kAXSizeAttribute),
              CFGetTypeID(position) == AXValueGetTypeID(), CFGetTypeID(size) == AXValueGetTypeID() else { return nil }
        var origin = CGPoint.zero
        var extent = CGSize.zero
        guard AXValueGetValue(position as! AXValue, .cgPoint, &origin),
              AXValueGetValue(size as! AXValue, .cgSize, &extent), extent.width > 0, extent.height > 0 else { return nil }
        return CGPoint(x: origin.x + extent.width / 2, y: origin.y + extent.height / 2)
    }

    private static func wipe(_ bytes: inout [UInt8]) {
        bytes.withUnsafeMutableBytes { _ = memset_s($0.baseAddress, $0.count, 0, $0.count) }
        bytes.removeAll()
    }
}
