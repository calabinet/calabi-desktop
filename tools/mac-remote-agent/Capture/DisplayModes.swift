import CoreGraphics
import Foundation

/// The display's "looks like" sizes, the same choice as System Settings > Displays > Scaled: text and
/// icons get larger or smaller while the whole screen stays in view.
/// A change is made for the login session only and undone when the capture process ends. The first
/// mode of every changed display is also written to a file, so a capture process that was killed
/// cannot leave the screen at a size the owner did not choose: the next one puts it back first.
enum DisplayModes {
    private static var saved: [UInt32: Int32] = [:]   // display -> the original mode's number

    private static var file: URL? {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first?
            .appendingPathComponent("Calabi/remote-display-restore.json")
    }

    private static func all(_ id: CGDirectDisplayID) -> [CGDisplayMode] {
        let options = [kCGDisplayShowDuplicateLowResolutionModes as String: true] as CFDictionary
        return (CGDisplayCopyAllDisplayModes(id, options) as? [CGDisplayMode]) ?? []
    }

    private static func isHiDPI(_ m: CGDisplayMode) -> Bool { m.pixelWidth > m.width }

    /// One usable mode per "looks like" size, sharpest first; the same refresh rate as now when there is one.
    private static func candidates(_ id: CGDirectDisplayID) -> [CGDisplayMode] {
        let usable = all(id).filter { $0.isUsableForDesktopGUI() && $0.width >= 800 && $0.height >= 500 }
        var pool = usable.contains(where: isHiDPI) ? usable.filter(isHiDPI) : usable
        // The size the screen has now, and its largest plain (not HiDPI) size, are always offered.
        if let cur = CGDisplayCopyDisplayMode(id) { pool.append(cur) }
        if let plain = usable.filter({ !isHiDPI($0) }).max(by: { $0.width < $1.width }) { pool.append(plain) }
        let hz = CGDisplayCopyDisplayMode(id)?.refreshRate ?? 0
        var best: [String: CGDisplayMode] = [:]
        for m in pool {
            let key = "\(m.width)x\(m.height)"
            if let old = best[key] {
                let better = abs(m.refreshRate - hz) < abs(old.refreshRate - hz)
                    || (abs(m.refreshRate - hz) == abs(old.refreshRate - hz) && m.pixelWidth > old.pixelWidth)
                if better { best[key] = m }
            } else { best[key] = m }
        }
        return best.values.sorted { ($0.width, $0.height) > ($1.width, $1.height) }
    }

    /// The choices and the current size of a display, for the controller.
    static func describe(_ id: CGDirectDisplayID) -> [String: Any] {
        var out: [String: Any] = ["modes": candidates(id).prefix(12).map { ["w": $0.width, "h": $0.height] }]
        if let cur = CGDisplayCopyDisplayMode(id) { out["mode"] = ["w": cur.width, "h": cur.height] }
        // The panel's own pixels (its largest mode): 100 % scale is one pixel per point at this size.
        if let big = all(id).filter({ $0.isUsableForDesktopGUI() }).max(by: { $0.pixelWidth < $1.pixelWidth }) {
            out["panel"] = ["w": big.pixelWidth, "h": big.pixelHeight]
        }
        return out
    }

    private static func apply(_ id: CGDirectDisplayID, _ mode: CGDisplayMode) -> Bool {
        var config: CGDisplayConfigRef?
        guard CGBeginDisplayConfiguration(&config) == .success, let cfg = config else { return false }
        guard CGConfigureDisplayWithDisplayMode(cfg, id, mode, nil) == .success else { CGCancelDisplayConfiguration(cfg); return false }
        return CGCompleteDisplayConfiguration(cfg, .forSession) == .success
    }

    private static func persist() {
        guard let url = file else { return }
        if saved.isEmpty { try? FileManager.default.removeItem(at: url); return }
        try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        let json = Dictionary(uniqueKeysWithValues: saved.map { (String($0.key), Int($0.value)) })
        if let data = try? JSONSerialization.data(withJSONObject: json) { try? data.write(to: url, options: .atomic) }
    }

    /// Sets a display to the "looks like" size w x h; false when it is not one of the choices.
    static func set(_ id: CGDirectDisplayID, width: Int, height: Int) -> Bool {
        guard let target = candidates(id).first(where: { $0.width == width && $0.height == height }) else { return false }
        if let cur = CGDisplayCopyDisplayMode(id), cur.ioDisplayModeID == target.ioDisplayModeID { return true }
        if saved[id] == nil, let cur = CGDisplayCopyDisplayMode(id) { saved[id] = cur.ioDisplayModeID; persist() }
        return apply(id, target)
    }

    /// Notes a display's current mode so `restoreAll` can put it back (used before another feature may change it).
    static func remember(_ id: CGDirectDisplayID) {
        if saved[id] == nil, let cur = CGDisplayCopyDisplayMode(id) { saved[id] = cur.ioDisplayModeID; persist() }
    }

    static var hasSaved: Bool { !saved.isEmpty }

    private static func pumpRunLoop(_ seconds: TimeInterval) {
        let end = Date().addingTimeInterval(seconds)
        if Thread.isMainThread {
            while Date() < end {
                RunLoop.main.run(mode: .default, before: min(end, Date().addingTimeInterval(0.05)))
            }
        } else {
            Thread.sleep(forTimeInterval: seconds)
        }
    }

    /// Asked of the online list: CGDisplayIsOnline has answered yes for numbers no display has
    /// any more, which kept their entries in the file for good.
    private static func isOnline(_ id: CGDirectDisplayID) -> Bool {
        var ids = [CGDirectDisplayID](repeating: 0, count: 16); var n: UInt32 = 0
        guard CGGetOnlineDisplayList(16, &ids, &n) == .success else { return true }
        return ids.prefix(Int(n)).contains(id)
    }

    /// Puts every changed display back to the mode it had and confirms via readback after pumping
    /// the main run loop so CoreGraphics's in-process display cache is refreshed.
    /// True when every remembered display is confirmed back (or was never moved).
    @discardableResult
    static func restoreAll(dropOffline: Bool = false) -> Bool {
        for (id, modeID) in Array(saved) {
            if !isOnline(id) {
                if dropOffline { saved[id] = nil }
                else { agentLog("display \(id): offline while restoring mode \(modeID); will retry") }
                continue
            }
            if CGDisplayMirrorsDisplay(id) != kCGNullDirectDisplay {
                agentLog("display \(id): still mirroring while restoring mode \(modeID); will retry")
                continue
            }
            // Do not delete saved[id] when modeID is missing: while un-mirroring is still settling,
            // CGDisplayCopyAllDisplayModes may not list native non-mirrored modes yet.
            guard let mode = all(id).first(where: { $0.ioDisplayModeID == modeID }) else {
                agentLog("display \(id): mode \(modeID) not listed yet; will retry")
                continue
            }
            let ok = apply(id, mode)
            if ok { pumpRunLoop(0.15) }
            let after = CGDisplayCopyDisplayMode(id)?.ioDisplayModeID
            agentLog("display \(id): putting mode \(modeID) back: apply=\(ok) after=\(after.map(String.init) ?? "nil")")
            if ok && after == modeID { saved[id] = nil }
        }
        persist()
        return saved.isEmpty
    }

    /// A capture process that died without restoring leaves its file behind: undo it before anything else.
    static func restoreLeftovers() {
        guard let url = file, let data = try? Data(contentsOf: url),
              let json = (try? JSONSerialization.jsonObject(with: data)) as? [String: Int] else { return }
        for (key, modeID) in json { if let id = UInt32(key) { saved[id] = Int32(modeID) } }
        // A screen already at its mode needs no change, and a change right after a login has
        // blocked for more than ten seconds. Only here: this process has just started, so what
        // it reads is current, unlike right after the virtual display goes away.
        for (id, modeID) in Array(saved) where isOnline(id) && CGDisplayMirrorsDisplay(id) == kCGNullDirectDisplay {
            if CGDisplayCopyDisplayMode(id)?.ioDisplayModeID == modeID {
                agentLog("display \(id): already in mode \(modeID)")
                saved[id] = nil
            }
        }
        persist()
        if saved.isEmpty { return }
        for _ in 1...3 {
            if restoreAll(dropOffline: true) { break }
            pumpRunLoop(0.2)
        }
    }
}
