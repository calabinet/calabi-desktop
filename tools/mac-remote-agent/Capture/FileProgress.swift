import AppKit

// The Calabi progress window for files received from the controller:
// the same look, words and buttons as the mesh copy window on the Mac (rdp-p0/macos_mesh_progress.h),
// redrawn here because the capture process is Swift. The words come from rdp-p0/rdp_strings.inc
// through rdp_locale.h (the bridging header). It is drawn on the Mac's screen, so the controller
// sees it in the picture and clicks it like any window. Main queue only.
final class FileProgressWindow {
    /// The window's Cancel while files are still coming.
    var onCancel: (() -> Void)?

    private var panel: NSPanel?
    private let view = FileProgressView(frame: NSRect(x: 0, y: 0, width: 420, height: FileProgressView.compact * FileProgressView.scale))

    init() {
        view.autoresizingMask = [.width, .height]
        view.onHide = { [weak self] in self?.hide() }
        view.onCancel = { [weak self] in self?.onCancel?() }
    }

    /// A new batch: the window comes back, folded, on the screen being controlled.
    func show(_ progress: ReceiveProgress, display: CGDirectDisplayID) {
        view.progress = progress
        view.locale = FileProgressWindow.locale()
        view.expanded = false
        view.page = 0
        let panel = self.panel ?? makePanel()
        self.panel = panel
        panel.title = "Calabi · " + view.text(Rdp_ReceiveTitle)
        panel.setContentSize(NSSize(width: 420, height: FileProgressView.compact * FileProgressView.scale))
        place(panel, display: display)
        view.needsDisplay = true
        panel.orderFrontRegardless()
    }

    /// New numbers for the batch shown. A hidden window stays hidden.
    func update(_ progress: ReceiveProgress) {
        view.progress = progress
        view.needsDisplay = true
    }

    func hide() { panel?.orderOut(nil) }

    private func makePanel() -> NSPanel {
        // Borderless and non-activating: clicking it does not take the keys from Finder, so the ⌘V
        // that follows still pastes where the user was.
        let p = NSPanel(contentRect: view.frame, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
        p.isReleasedWhenClosed = false
        p.level = .floating
        p.hidesOnDeactivate = false
        p.hasShadow = true
        p.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        p.contentView = view
        return p
    }

    /// Bottom right of the screen being controlled, like the mesh copy window.
    private func place(_ panel: NSPanel, display: CGDirectDisplayID) {
        let key = NSDeviceDescriptionKey("NSScreenNumber")
        let screen = NSScreen.screens.first { ($0.deviceDescription[key] as? NSNumber)?.uint32Value == display }
            ?? NSScreen.main ?? NSScreen.screens.first
        guard let area = screen?.visibleFrame else { return }
        let size = panel.frame.size
        panel.setFrameOrigin(NSPoint(x: max(area.minX, area.maxX - size.width - 80),
                                     y: max(area.minY, min(area.minY + 24, area.maxY - size.height))))
    }

    /// The Calabi desktop app's language code when it saved one, else the Mac's.
    static func localeCode() -> String {
        let saved = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            .map { $0.appendingPathComponent("com.calabi.desktop/native-ui-language") }
            .flatMap { try? String(contentsOf: $0, encoding: .utf8) }
        return progressLocaleCode(saved: saved, preferred: Locale.preferredLanguages)
    }

    static func locale() -> RdpLocale {
        let parsed = rdp_locale_parse(localeCode())
        return parsed == RdpLocaleInvalid ? RdpLocaleEnglish : parsed
    }
}

/// Coordinates and palette are those of macos_mesh_progress.h (and shell-paste-progress.h on
/// Windows), drawn at 0.875.
final class FileProgressView: NSView {
    static let scale: CGFloat = 0.875
    static let compact: CGFloat = 310

    var progress: ReceiveProgress?
    var locale = RdpLocaleEnglish
    var expanded = false
    var page = 0
    var onHide: (() -> Void)?
    var onCancel: (() -> Void)?

    override var isFlipped: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }

    func text(_ m: RdpMessage) -> String { String(cString: rdp_text_in(locale, m)) }

    private func color(_ r: Int, _ g: Int, _ b: Int) -> NSColor {
        NSColor(srgbRed: CGFloat(r) / 255, green: CGFloat(g) / 255, blue: CGFloat(b) / 255, alpha: 1)
    }

    private var footerY: CGFloat { 254 + CGFloat(min(5, progress?.names.count ?? 0)) * 50 + 6 }
    private var buttonsY: CGFloat { bounds.height / FileProgressView.scale - 54 }

    private func draw(_ s: String, _ r: NSRect, _ c: NSColor, size: CGFloat = 15, bold: Bool = false, align: NSTextAlignment = .left) {
        let style = NSMutableParagraphStyle()
        style.lineBreakMode = .byTruncatingTail
        style.alignment = align
        let attrs: [NSAttributedString.Key: Any] = [.font: NSFont.systemFont(ofSize: size, weight: bold ? .semibold : .regular),
                                                    .foregroundColor: c, .paragraphStyle: style]
        var rect = r
        rect.origin.y += max(0, (r.height - (s as NSString).size(withAttributes: attrs).height) / 2)
        (s as NSString).draw(in: rect, withAttributes: attrs)
    }

    private func fill(_ c: NSColor, _ r: NSRect) { c.setFill(); r.fill() }

    static func bytes(_ n: Int64) -> String {
        let v = Double(n)
        if n < 1024 { return "\(n) B" }
        if n < 1 << 20 { return String(format: "%.1f KiB", v / 1024) }
        if n < 1 << 30 { return String(format: "%.1f MiB", v / 1048576) }
        return String(format: "%.1f GiB", v / 1073741824)
    }

    private func message(_ s: ReceiveItemState) -> RdpMessage {
        switch s {
        case .waiting: return Rdp_Waiting
        case .transferring: return Rdp_Transferring
        case .received: return Rdp_Received
        case .completed: return Rdp_Completed
        case .cancelled: return Rdp_Cancelled
        case .failed: return Rdp_Failed
        case .incomplete: return Rdp_Incomplete
        case .notTransferred: return Rdp_NotTransferred
        }
    }

    /// The line under a failed batch; nil when the heading says enough (a lock ends the session view).
    static func detail(_ reason: String) -> RdpMessage? {
        switch reason {
        case "timeout": return Rdp_NetworkTimeout
        case "source": return Rdp_SourceChanged
        case "replaced": return Rdp_OfferExpired
        case "disk": return Rdp_TemporaryWriteFailed
        case "full": return Rdp_DiskFull
        case "pasteboard": return Rdp_TargetUnavailable
        default: return nil
        }
    }

    private func fileBytes(_ p: ReceiveProgress, _ i: Int) -> String {
        "\(FileProgressView.bytes(p.done[i])) / \(FileProgressView.bytes(p.sizes[i]))  ·  \(p.percent(of: i))%"
    }

    override func draw(_ dirty: NSRect) {
        NSGraphicsContext.saveGraphicsState()
        let t = NSAffineTransform()
        t.scale(by: FileProgressView.scale)
        t.concat()
        fill(color(31, 36, 44), NSRect(x: 0, y: 0, width: bounds.width / FileProgressView.scale, height: bounds.height / FileProgressView.scale))
        if let p = progress { drawBatch(p) }
        NSGraphicsContext.restoreGraphicsState()
        color(100, 110, 125).setStroke()
        NSBezierPath(rect: bounds.insetBy(dx: 0.5, dy: 0.5)).stroke()
    }

    private func drawBatch(_ p: ReceiveProgress) {
        let primary = color(240, 244, 252), secondary = color(171, 185, 206), link = color(180, 198, 255)
        let cancelledColor = color(255, 180, 165)
        let cancelled = p.outcome == .cancelled
        var failedReason: String?
        if case let .failed(r) = p.outcome { failedReason = r }
        draw("CALABI  /  " + text(Rdp_CopyTitle), NSRect(x: 24, y: 17, width: 426, height: 22), color(160, 174, 196))
        let heading = cancelled ? Rdp_ReceiveCancelled : failedReason != nil ? Rdp_ReceiveIncomplete
            : p.outcome == .done ? Rdp_ReceiveDone : Rdp_ReceiveActive
        draw(text(heading), NSRect(x: 24, y: 47, width: 428, height: 33), primary, size: 22, bold: true)
        let total = "\(text(Rdp_TotalProgress))  \(FileProgressView.bytes(p.sum)) / \(FileProgressView.bytes(p.total))  ·  \(p.percent)%  ·  \(text(Rdp_Received)) \(p.completed)/\(p.sizes.count)"
        draw(total, NSRect(x: 24, y: 83, width: 428, height: 26), secondary)
        fill(color(61, 70, 85), NSRect(x: 24, y: 117, width: 428, height: 6))
        fill(cancelled ? color(144, 151, 163) : color(145, 172, 255), NSRect(x: 24, y: 117, width: 428 * CGFloat(p.percent) / 100, height: 6))
        if !p.names.isEmpty {
            let i = p.current
            if !p.finished {
                fill(color(46, 58, 78), NSRect(x: 16, y: 130, width: 444, height: 71))
                fill(color(161, 184, 255), NSRect(x: 16, y: 130, width: 3, height: 71))
            }
            draw(p.names[i], NSRect(x: 24, y: 134, width: 428, height: 26), primary)
            let state = p.state(i)
            draw("\(text(message(state)))  ·  \(fileBytes(p, i))", NSRect(x: 24, y: 163, width: 428, height: 26),
                 state == .cancelled ? cancelledColor : secondary)
        }
        if let r = failedReason, let d = FileProgressView.detail(r) {
            let attrs: [NSAttributedString.Key: Any] = [.font: NSFont.systemFont(ofSize: 13), .foregroundColor: secondary]
            (text(d) as NSString).draw(with: NSRect(x: 24, y: 189, width: 428, height: 31),
                                       options: [.usesLineFragmentOrigin, .truncatesLastVisibleLine], attributes: attrs)
        }
        draw(text(expanded ? Rdp_Collapse : Rdp_Expand), NSRect(x: 24, y: 220, width: 220, height: 28), link)
        if expanded {
            let pages = max(1, (p.names.count + 4) / 5)
            page = min(page, pages - 1)
            for i in (page * 5)..<min(p.names.count, (page + 1) * 5) {
                let y = 254 + CGFloat(i - page * 5) * 50
                draw(p.names[i], NSRect(x: 24, y: y, width: 256, height: 23), color(220, 229, 242))
                let state = p.state(i)
                draw(text(message(state)), NSRect(x: 290, y: y, width: 162, height: 23),
                     i == p.current && state == .cancelled ? cancelledColor : secondary, align: .right)
                draw(fileBytes(p, i), NSRect(x: 24, y: y + 23, width: 428, height: 22), color(153, 169, 193))
            }
            draw("\(page + 1) / \(pages)", NSRect(x: 24, y: footerY, width: 196, height: 28), secondary)
            draw(text(Rdp_Previous), NSRect(x: 270, y: footerY, width: 80, height: 28), link)
            draw(text(Rdp_Next), NSRect(x: 360, y: footerY, width: 92, height: 28), link)
        }
        let y = buttonsY
        draw(text(Rdp_Hide), NSRect(x: 24, y: y, width: 88, height: 36), color(205, 215, 231), align: .center)
        fill(color(219, 226, 255), NSRect(x: 320, y: y, width: 136, height: 36))
        draw(text(p.finished ? Rdp_Close : Rdp_Cancel), NSRect(x: 320, y: y, width: 136, height: 36), color(34, 49, 85), align: .center)
    }

    override func mouseDown(with event: NSEvent) {
        var pt = convert(event.locationInWindow, from: nil)
        pt.x /= FileProgressView.scale; pt.y /= FileProgressView.scale
        let y = buttonsY
        let count = progress?.names.count ?? 0
        if NSRect(x: 24, y: 220, width: 220, height: 28).contains(pt) {
            expanded.toggle()
            resize()
        } else if NSRect(x: 24, y: y, width: 88, height: 36).contains(pt) {
            onHide?()
        } else if NSRect(x: 320, y: y, width: 136, height: 36).contains(pt) {
            if progress?.finished ?? true { onHide?() } else { onCancel?() }
        } else if expanded && NSRect(x: 270, y: footerY, width: 80, height: 28).contains(pt) {
            if page > 0 { page -= 1 }
            needsDisplay = true
        } else if expanded && NSRect(x: 360, y: footerY, width: 92, height: 28).contains(pt) {
            if (page + 1) * 5 < count { page += 1 }
            needsDisplay = true
        }
    }

    /// Unfolding grows the window upwards from where it is, kept on its screen.
    private func resize() {
        guard let w = window else { return }
        let height = (expanded ? footerY + 90 : FileProgressView.compact) * FileProgressView.scale
        var frame = w.frame
        let visible = (w.screen ?? NSScreen.main)?.visibleFrame ?? frame
        frame.size = NSSize(width: 420, height: height)
        frame.origin.y = max(visible.minY, min(frame.origin.y, visible.maxY - height))
        w.setFrame(frame, display: true)
        needsDisplay = true
    }
}
