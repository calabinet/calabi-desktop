import AppKit

/// Turns remote input events into real ones. Every event carries `ownEventTag` so the guard,
/// which drops hardware input, lets it through. Never logs what is typed.
final class Injector {
    var mapper = CoordinateMapper()
    var currentDisplay: UInt32 = 0
    private let source = CGEventSource(stateID: .privateState)
    private var limiter = RateLimiter(perSecond: 1500, burst: 400)
    private var held = HeldInputs()
    private var buttonsDown = Set<UInt8>()
    private var swaps = KeySwaps()
    /// The modifier keys held, for clicks and scrolls (Ctrl+click on Windows is ⌘-click here).
    private var modifiers: UInt64 = 0
    /// Whether Finder is in front with nothing being typed, for Windows file-manager keys.
    var finderFileKeys: () -> Bool = { false }
    private(set) var injected = 0
    private(set) var dropped = 0
    private(set) var malformed = 0
    func noteMalformed() { malformed += 1 }

    private func post(_ e: CGEvent?) {
        guard let e = e else { return }
        e.setIntegerValueField(.eventSourceUserData, value: ownEventTag)
        e.post(tap: .cghidEventTap)
    }

    func pointerLocation() -> CGPoint { CGEvent(source: nil)?.location ?? .zero }

    func handle(_ event: InputEvent, force: Bool = false) {
        if !force && !limiter.allow(now: monotonicNow()) { dropped += 1; return }
        switch event {
        case let .move(display, x, y):
            guard display == currentDisplay, let p = mapper.point(display: display, x: x, y: y) else { dropped += 1; return }
            let type: CGEventType = buttonsDown.contains(0) ? .leftMouseDragged : buttonsDown.contains(1) ? .rightMouseDragged : buttonsDown.isEmpty ? .mouseMoved : .otherMouseDragged
            let button: CGMouseButton = buttonsDown.contains(1) ? .right : buttonsDown.contains(0) ? .left : .center
            post(CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: CGPoint(x: p.x, y: p.y), mouseButton: button))
        case let .button(display, x, y, button, down, clicks):
            guard display == currentDisplay, let p = mapper.point(display: display, x: x, y: y) else { dropped += 1; return }
            let type: CGEventType
            let b: CGMouseButton
            switch button {
            case 0: type = down ? .leftMouseDown : .leftMouseUp; b = .left
            case 1: type = down ? .rightMouseDown : .rightMouseUp; b = .right
            default: type = down ? .otherMouseDown : .otherMouseUp; b = .center
            }
            if down { buttonsDown.insert(button) } else { buttonsDown.remove(button) }
            let e = CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: CGPoint(x: p.x, y: p.y), mouseButton: b)
            e?.setIntegerValueField(.mouseEventClickState, value: Int64(clicks))
            e?.flags = CGEventFlags(rawValue: modifiers)
            post(e)
        case let .scroll(dx, dy, pixels):
            let e = CGEvent(scrollWheelEvent2Source: source, units: pixels ? .pixel : .line, wheelCount: 2, wheel1: dy, wheel2: dx, wheel3: 0)
            e?.flags = CGEventFlags(rawValue: modifiers)
            post(e)
        case let .key(code, down, flags):
            let key = swaps.map(code: code, down: down, flags: flags) {
                finderKey(code: code, flags: flags, finder: true, typing: !finderFileKeys())
            }
            let state = modifierState(code: key.code, down: down, flags: key.flags, held: modifiers)
            modifiers = state.held
            let e = CGEvent(keyboardEventSource: source, virtualKey: CGKeyCode(key.code), keyDown: down)
            e?.flags = CGEventFlags(rawValue: state.post | keyboardFlags(code: key.code))
            post(e)
        case let .text(s):
            typeUnicode(s, gap: 8_000)
        }
        injected += 1
        held.apply(event)
    }

    /// Types text as Unicode, so input-method results and any layout work.
    func typeUnicode(_ s: String, gap: useconds_t) {
        for unit in s.utf16 {
            var c = unit
            for down in [true, false] {
                let e = CGEvent(keyboardEventSource: source, virtualKey: 0, keyDown: down)
                e?.keyboardSetUnicodeString(stringLength: 1, unicodeString: &c)
                // Text carries no modifiers. Left alone, the event takes the source's, which
                // still holds Command after a Command shortcut posted from it.
                e?.flags = []
                post(e)
            }
            usleep(gap)
        }
    }

    /// A left click at a point on the screen, in global coordinates.
    func click(at point: CGPoint) {
        for type in [CGEventType.mouseMoved, .leftMouseDown, .leftMouseUp] {
            let event = CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: point, mouseButton: .left)
            event?.flags = []
            post(event)
            usleep(20_000)
        }
    }

    func pressKey(_ code: CGKeyCode, flags: CGEventFlags = []) {
        for down in [true, false] {
            let event = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: down)
            event?.flags = down ? flags : [] // the release lets the modifier go
            post(event)
            usleep(20_000)
        }
    }

    /// Lets go of everything the remote side still holds (lost connection, session end).
    func releaseAll() {
        for e in held.releaseAll() { handle(e, force: true) }
        buttonsDown.removeAll()
    }
}
