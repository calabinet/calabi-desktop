import AppKit
import QuartzCore

/// Borderless window that never lets AppKit clamp or shift its oversized frame onto a smaller screen.
final class UnconstrainedOverlayWindow: NSWindow {
    override func constrainFrameRect(_ frameRect: NSRect, to screen: NSScreen?) -> NSRect {
        frameRect
    }
}

/// Pure solid-black layer-hosting view: CoreAnimation composites a solid CALayer color without
/// allocating a full-size bitmap backing store, even for a large backdrop window.
final class BackdropView: NSView {
    override init(frame: NSRect) {
        super.init(frame: frame)
        let host = CALayer()
        host.frame = NSRect(origin: .zero, size: frame.size)
        host.backgroundColor = NSColor.black.cgColor
        host.isOpaque = true
        host.autoresizingMask = [.layerWidthSizable, .layerHeightSizable]
        layer = host
        wantsLayer = true
        layerContentsRedrawPolicy = .never
    }
    required init?(coder: NSCoder) { fatalError() }
    override var isOpaque: Bool { true }
    override func layout() {
        super.layout()
        layer?.frame = bounds
    }
}

/// Transparent decoration window with the Calabi icon and one line of text in the middle, sitting
/// directly above the solid black backdrop so a screen covered by the guard cannot be mistaken for
/// a sleeping display. Dim and slowly moving, which also spares OLED panels.
final class BadgeView: NSView {
    private let icon = NSImageView()
    private let label = NSTextField(labelWithString: "")
    private var slot = 0
    private var timer: Timer?
    // Offsets (in points) the badge rests at, changed every couple of minutes.
    private static let offsets: [(CGFloat, CGFloat)] = [(0, 0), (60, 30), (-50, 45), (-60, -30), (45, -50)]

    static func message() -> String {
        let zh = (Locale.preferredLanguages.first ?? "").hasPrefix("zh")
        return zh ? "此电脑正在被远程使用" : "This computer is being used remotely"
    }

    override init(frame: NSRect) {
        super.init(frame: frame)
        wantsLayer = true
        layer?.backgroundColor = NSColor.clear.cgColor
        if let path = Bundle.main.path(forResource: "overlay-icon", ofType: "png"), let img = NSImage(contentsOfFile: path) {
            icon.image = img
            icon.imageScaling = .scaleProportionallyUpOrDown
            icon.alphaValue = 0.55
            addSubview(icon)
        }
        label.stringValue = BadgeView.message()
        label.textColor = NSColor(white: 0.55, alpha: 1)
        label.font = NSFont.systemFont(ofSize: 15, weight: .regular)
        label.alignment = .center
        addSubview(label)
        timer = Timer.scheduledTimer(withTimeInterval: 150, repeats: true) { [weak self] _ in
            guard let self = self else { return }
            self.slot = (self.slot + 1) % BadgeView.offsets.count
            self.needsLayout = true
        }
    }
    required init?(coder: NSCoder) { fatalError() }
    deinit { timer?.invalidate() }

    override func layout() {
        super.layout()
        let side = min(max(min(bounds.width, bounds.height) * 0.14, 96), 200)
        let (dx, dy) = BadgeView.offsets[slot]
        let cx = bounds.midX + dx, cy = bounds.midY + dy
        icon.frame = NSRect(x: cx - side / 2, y: cy - side / 2 + 14, width: side, height: side)
        label.sizeToFit()
        label.frame = NSRect(x: cx - label.frame.width / 2, y: icon.frame.minY - 14 - label.frame.height, width: label.frame.width, height: label.frame.height)
    }
}

private let overlayReconfigCallback: CGDisplayReconfigurationCallBack = { _, flags, userInfo in
    guard let userInfo = userInfo else { return }
    let manager = Unmanaged<OverlayManager>.fromOpaque(userInfo).takeUnretainedValue()
    if flags.contains(.beginConfigurationFlag) {
        if Thread.isMainThread { manager.prepareReconfiguration() }
        else { DispatchQueue.main.sync { manager.prepareReconfiguration() } }
        return
    }
    DispatchQueue.main.async { manager.rebuild(reason: "display callback") }
}

/// Covers every display with an oversized solid-black backdrop window (so scaling from high to low
/// never exposes an uncovered corner or bottom strip) plus a screen-sized transparent badge window.
final class OverlayManager {
    private struct ScreenOverlay {
        let backdrop: UnconstrainedOverlayWindow
        let badge: UnconstrainedOverlayWindow
    }

    private var entries: [CGDirectDisplayID: ScreenOverlay] = [:]
    private var knownDisplays: [UInt32] = []
    private var callbackContext: UnsafeMutableRawPointer?
    private var screenObserver: NSObjectProtocol?
    private var spaceObserver: NSObjectProtocol?
    private var frontTimer: Timer?
    var onDisplaysChanged: (([UInt32]) -> Void)?
    var onSpaceChanged: (() -> Void)?

    var windows: [CGDirectDisplayID: NSWindow] { entries.mapValues(\.backdrop) }
    var displayIDs: [UInt32] { entries.keys.sorted() }

    private func id(of screen: NSScreen) -> CGDirectDisplayID? {
        screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? CGDirectDisplayID
    }

    private func toOverlayRect(_ r: NSRect) -> OverlayRect {
        OverlayRect(x: Double(r.origin.x), y: Double(r.origin.y), width: Double(r.size.width), height: Double(r.size.height))
    }

    private func toNSRect(_ r: OverlayRect) -> NSRect {
        NSRect(x: r.x, y: r.y, width: r.width, height: r.height)
    }

    private func bringToFront(_ entry: ScreenOverlay) {
        entry.backdrop.orderFrontRegardless()
        if !badgesHidden { entry.badge.order(.above, relativeTo: entry.backdrop.windowNumber) }
    }

    private func bringAllToFront() {
        for entry in entries.values { bringToFront(entry) }
    }

    /// Set once the session is ending: only the plain black backdrops stay. While the real screens
    /// leave the mirror the overlays are moved around, and the badge of the screen that is going
    /// away showed next to the new one for a frame (two icons, real Mac, 2026-12-16).
    private(set) var badgesHidden = false

    func setBadgesVisible(_ visible: Bool) {
        let hide = !visible
        guard badgesHidden != hide else { return }
        badgesHidden = hide
        for entry in entries.values {
            if hide {
                entry.badge.orderOut(nil)
            } else {
                entry.badge.order(.above, relativeTo: entry.backdrop.windowNumber)
            }
        }
    }

    func hideBadges() {
        guard !badgesHidden else { return }
        setBadgesVisible(false)
        agentLog("session ending: icons and text taken off the overlays")
    }

    private func makeOverlay(for screen: NSScreen, backdropRect: NSRect) -> ScreenOverlay {
        // The highest level there is: an input method's candidate window (the typed text and the
        // candidates) sat above the shielding level and showed on the covered screen (real Mac, 2026-12-14).
        let level = NSWindow.Level(rawValue: Int(CGWindowLevelForKey(.maximumWindow)))
        let behavior: NSWindow.CollectionBehavior = [.canJoinAllSpaces, .stationary, .fullScreenAuxiliary, .ignoresCycle]

        let backdrop = UnconstrainedOverlayWindow(contentRect: backdropRect, styleMask: .borderless, backing: .buffered, defer: false)
        backdrop.maxSize = NSSize(width: 10000, height: 10000)
        backdrop.backgroundColor = .black
        backdrop.isOpaque = true
        backdrop.contentView = BackdropView(frame: NSRect(origin: .zero, size: backdropRect.size))
        backdrop.level = level
        backdrop.collectionBehavior = behavior
        backdrop.hasShadow = false
        // The overlay is only a cover. Mouse events must pass through it to the windows below, or
        // the controller's clicks and scrolling land on the cover and do nothing (found on the real
        // Mac, 2026-12-14). The local mouse is blocked by the input tap, not by this window.
        backdrop.ignoresMouseEvents = true
        backdrop.isMovable = false
        backdrop.isReleasedWhenClosed = false

        let badge = UnconstrainedOverlayWindow(contentRect: screen.frame, styleMask: .borderless, backing: .buffered, defer: false)
        badge.maxSize = NSSize(width: 10000, height: 10000)
        badge.backgroundColor = .clear
        badge.isOpaque = false
        badge.contentView = BadgeView(frame: NSRect(origin: .zero, size: screen.frame.size))
        badge.level = level
        badge.collectionBehavior = behavior
        badge.hasShadow = false
        badge.ignoresMouseEvents = true
        badge.isMovable = false
        badge.isReleasedWhenClosed = false

        let entry = ScreenOverlay(backdrop: backdrop, badge: badge)
        bringToFront(entry)
        return entry
    }

    /// Brings the windows in line with the screens that exist now. Idempotent, so the
    /// several notifications one hot-plug produces are harmless.
    func rebuild(reason: String) {
        let pairs: [(CGDirectDisplayID, NSScreen, OverlayRect)] = NSScreen.screens.compactMap { screen in
            guard let did = id(of: screen) else { return nil }
            return (did, screen, toOverlayRect(screen.frame))
        }
        let allRects = pairs.map(\.2)
        let activeIDs = Set(pairs.map(\.0))

        // Reuse an existing overlay from a display that is leaving (for example, when real screens
        // start mirroring a new virtual display) so the screen is never uncovered for a frame and
        // ScreenCaptureKit keeps excluding the same CGWindowID.
        var reusableIDs = entries.keys.filter { !activeIDs.contains($0) }.sorted()

        CATransaction.begin()
        CATransaction.setDisableActions(true)
        for (did, screen, rect) in pairs {
            let backdropRect = toNSRect(overlayBackdropRect(for: rect, among: allRects))
            if let entry = entries[did] {
                if entry.backdrop.frame != backdropRect {
                    entry.backdrop.setFrame(backdropRect, display: true)
                }
                if entry.badge.frame != screen.frame {
                    entry.badge.setFrame(screen.frame, display: true)
                }
                bringToFront(entry)
            } else if let oldID = reusableIDs.first, let entry = entries.removeValue(forKey: oldID) {
                reusableIDs.removeFirst()
                if entry.backdrop.frame != backdropRect {
                    entry.backdrop.setFrame(backdropRect, display: true)
                }
                if entry.badge.frame != screen.frame {
                    entry.badge.setFrame(screen.frame, display: true)
                }
                bringToFront(entry)
                entries[did] = entry
                agentLog("overlay adopted from display \(oldID) to \(did) (\(reason))")
            } else {
                entries[did] = makeOverlay(for: screen, backdropRect: backdropRect)
                agentLog("overlay up for display \(did) (\(reason))")
            }
        }
        CATransaction.commit()
        CATransaction.flush()

        // Remove surplus overlays only after every active screen has its full backdrop committed.
        for oldID in reusableIDs {
            if let entry = entries.removeValue(forKey: oldID) {
                entry.badge.orderOut(nil)
                entry.backdrop.orderOut(nil)
                agentLog("overlay removed for display \(oldID) (\(reason))")
            }
        }

        let now = displayIDs
        if diffDisplays(old: knownDisplays, new: now).isEmpty == false {
            knownDisplays = now
            onDisplaysChanged?(now)
        }
    }

    /// Keeps overlays at the very front as a display reconfiguration begins; the oversized backdrops
    /// already cover the expanded area in advance, so no resize race is needed here.
    func prepareReconfiguration() {
        for entry in entries.values { bringToFront(entry) }
    }

    func start() {
        rebuild(reason: "start")
        // A window that appears later at the same level (an input method's candidate bar or a
        // fullscreen space transition) would otherwise be drawn over the cover: keep putting the
        // cover back in front at 20 Hz and immediately on every Space change.
        frontTimer?.invalidate()
        frontTimer = Timer.scheduledTimer(withTimeInterval: 0.05, repeats: true) { [weak self] _ in
            self?.bringAllToFront()
        }
        if spaceObserver == nil {
            spaceObserver = NSWorkspace.shared.notificationCenter.addObserver(
                forName: NSWorkspace.activeSpaceDidChangeNotification,
                object: nil,
                queue: .main
            ) { [weak self] _ in
                guard let self = self else { return }
                self.bringAllToFront()
                self.onSpaceChanged?()
                for delay in [0.05, 0.15, 0.35] {
                    DispatchQueue.main.asyncAfter(deadline: .now() + delay) { [weak self] in
                        self?.bringAllToFront()
                    }
                }
            }
        }
        guard callbackContext == nil else { return }
        let ctx = Unmanaged.passUnretained(self).toOpaque()
        callbackContext = ctx
        // The CoreGraphics callback arrives before the AppKit notification, so use both.
        CGDisplayRegisterReconfigurationCallback(overlayReconfigCallback, ctx)
        screenObserver = NotificationCenter.default.addObserver(forName: NSApplication.didChangeScreenParametersNotification, object: nil, queue: .main) { [weak self] _ in
            self?.rebuild(reason: "screen parameters")
        }
    }

    func stop() {
        frontTimer?.invalidate()
        frontTimer = nil
        if let obs = spaceObserver {
            NSWorkspace.shared.notificationCenter.removeObserver(obs)
            spaceObserver = nil
        }
        if let ctx = callbackContext {
            CGDisplayRemoveReconfigurationCallback(overlayReconfigCallback, ctx)
            callbackContext = nil
        }
        if let obs = screenObserver {
            NotificationCenter.default.removeObserver(obs)
            screenObserver = nil
        }
        for entry in entries.values {
            entry.badge.orderOut(nil)
            entry.backdrop.orderOut(nil)
        }
        entries.removeAll()
        knownDisplays = []
    }

    /// True when every overlay is on screen. Checked shortly after arming.
    var allVisible: Bool {
        !entries.isEmpty && entries.values.allSatisfy {
            $0.backdrop.isVisible && $0.backdrop.isOnActiveSpace
                && (badgesHidden || ($0.badge.isVisible && $0.badge.isOnActiveSpace))
        }
    }
}
