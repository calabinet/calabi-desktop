import AppKit
import CoreGraphics
import IOKit

/// Per-request durations on the main actor. No shared timing state across resizes.
@MainActor final class VirtualTiming {
    private let began: TimeInterval
    private var last: TimeInterval
    private(set) var ms: [String: Int] = [:]

    init() {
        let now = monotonicNow()
        began = now
        last = now
    }

    func mark(_ stage: String) {
        let now = monotonicNow()
        ms[stage] = Int((now - last) * 1000)
        last = now
    }

    func report(success: Bool) -> [String: Int] {
        ms["total"] = Int((monotonicNow() - began) * 1000)
        ms["ok"] = success ? 1 : 0
        return ms
    }
}

/// A display the capture process makes up. The Mac's real screens
/// mirror it, so the desktop has the size and shape the controller asked for, whatever the real screens are.
/// It belongs to this process: when the process ends, or `stop` runs, the system removes it and the real
/// screens go back to how they were. The classes are not public API; if they are missing or refuse, `failed`
/// is set and the controller is told, so it can fall back to changing the real display's mode.
enum VirtualScreen {
    private static var display: NSObject?
    private static var stopping = false
    private(set) static var id: CGDirectDisplayID = 0
    private(set) static var failed = false
    /// The pixel size the picture is captured at while the virtual display is in use.
    private(set) static var exactPixels: (Int, Int)?
    /// Called right after each display change `stop` makes: the real screens' gamma is reset by it,
    /// and the end of a session puts the black back at once instead of waiting for a timer.
    static var afterChange: (() -> Void)?

    static var available: Bool {
        !failed && NSClassFromString("CGVirtualDisplay") != nil && NSClassFromString("CGVirtualDisplayDescriptor") != nil
            && NSClassFromString("CGVirtualDisplayMode") != nil && NSClassFromString("CGVirtualDisplaySettings") != nil
    }
    static var active: Bool { display != nil }

    private static func alloc(_ name: String) -> NSObject? {
        guard let cls = NSClassFromString(name) as? NSObject.Type else { return nil }
        return cls.perform(NSSelectorFromString("alloc"))?.takeUnretainedValue() as? NSObject
    }

    private static func mode(_ w: Int, _ h: Int, refreshRate: Double = 60) -> NSObject? {
        guard let object = alloc("CGVirtualDisplayMode") else { return nil }
        let sel = NSSelectorFromString("initWithWidth:height:refreshRate:")
        guard let imp = class_getMethodImplementation(type(of: object), sel) else { return nil }
        typealias Init = @convention(c) (AnyObject, Selector, UInt32, UInt32, Double) -> Unmanaged<AnyObject>?
        return unsafeBitCast(imp, to: Init.self)(object, sel, UInt32(w), UInt32(h), refreshRate)?.takeRetainedValue() as? NSObject
    }

    private static func settings(_ w: Int, _ h: Int, hiDPI: Bool, refreshRate: Double = 60) -> NSObject? {
        guard let s = (NSClassFromString("CGVirtualDisplaySettings") as? NSObject.Type)?.init(), let m = mode(w, h, refreshRate: refreshRate) else { return nil }
        s.setValue([m], forKey: "modes")
        s.setValue(NSNumber(value: hiDPI ? 1 : 0), forKey: "hiDPI")
        return s
    }

    private static func apply(_ display: NSObject, _ s: NSObject) -> Bool {
        let sel = NSSelectorFromString("applySettings:")
        guard let imp = class_getMethodImplementation(type(of: display), sel) else { return false }
        typealias Apply = @convention(c) (AnyObject, Selector, AnyObject) -> Bool
        return unsafeBitCast(imp, to: Apply.self)(display, sel, s)
    }

    private static func create() -> NSObject? {
        guard let desc = (NSClassFromString("CGVirtualDisplayDescriptor") as? NSObject.Type)?.init(), let object = alloc("CGVirtualDisplay") else { return nil }
        desc.setValue(DispatchQueue.main, forKey: "queue")
        desc.setValue("Calabi Remote", forKey: "name")
        desc.setValue(NSNumber(value: 8192), forKey: "maxPixelsWide")
        desc.setValue(NSNumber(value: 8192), forKey: "maxPixelsHigh")
        desc.setValue(NSValue(size: NSSize(width: 600, height: 340)), forKey: "sizeInMillimeters")
        for key in ["productID", "vendorID"] { desc.setValue(NSNumber(value: 0xCA1A), forKey: key) }
        desc.setValue(NSNumber(value: 1), forKey: "serialNum")
        let sel = NSSelectorFromString("initWithDescriptor:")
        return object.perform(sel, with: desc)?.takeRetainedValue() as? NSObject
    }

    /// Makes the desktop `pixels` big at `scale` percent (its size in points is pixels / scale) and returns the
    /// virtual display's id; nil when the system refuses. A second call changes the size or refresh rate of the same display.
    @MainActor static func show(pixels: (Int, Int), scale: Int, refreshRate: Double = 60, timing: VirtualTiming) async -> CGDirectDisplayID? {
        guard available, !Task.isCancelled, !stopping else { return nil }
        // The system takes sizes down to 640x360 points, and HiDPI ones only down to 960x540: anything smaller
        // in HiDPI is silently doubled (text would come out at 100 % again), so those are made plain instead.
        var points = (pixels.0 * 100 / scale, pixels.1 * 100 / scale)
        let grow = max(1.0, max(640.0 / Double(max(points.0, 1)), 360.0 / Double(max(points.1, 1))))
        if grow > 1 { points = (Int(Double(points.0) * grow), Int(Double(points.1) * grow)) }
        // A HiDPI size is real 2x pixels (measured), so it stays sharp: when the asked scale would take it under
        // the limit, the scale is lowered instead (the text is a little smaller, not blurry).
        var hiDPI = scale != 100
        if hiDPI && (points.0 < 960 || points.1 < 540) {
            if pixels.0 >= 960 && pixels.1 >= 540 {
                let up = max(960.0 / Double(points.0), 540.0 / Double(points.1))
                points = (Int(Double(points.0) * up + 0.5), Int(Double(points.1) * up + 0.5))
            } else { hiDPI = false; points = (pixels.0, pixels.1) } // too small a window for HiDPI: plain, one point per pixel
        }
        var targetRate = refreshRate > 60 ? 120.0 : 60.0
        guard let s = settings(points.0, points.1, hiDPI: hiDPI, refreshRate: targetRate) else { failed = true; return nil }
        // Made while a real screen sleeps, the display cannot be put in use, and the system may never give
        // its place back (real Mac with its lid shut, 2026-12-26: every later one was refused). So first wait.
        if display == nil {
            guard await realScreensAwake() else {
                agentLog("virtual display: not made, a real screen is still asleep after 5 s (lid shut \(lidShut))")
                return nil
            }
            timing.mark("screens_awake")
        }
        guard let raw = install(s, points: points, hiDPI: hiDPI, refreshRate: &targetRate) else { return nil }
        exactPixels = (pixels.0 / 2 * 2, pixels.1 / 2 * 2)
        timing.mark("install")
        guard await ensureMirroredAndMain(timing: timing) else { return nil }
        timing.mark("mirror")
        await use(points, hiDPI: hiDPI, refreshRate: targetRate)
        timing.mark("mode")
        guard await ensureMirroredAndMain() else { return nil }
        timing.mark("confirm")
        return raw
    }

    // Keep strong references local to the synchronous apply. A task suspended
    // waiting for wake must not keep a cancelled display alive through stop().
    private static func install(_ s: NSObject, points: (Int, Int), hiDPI: Bool,
                                refreshRate targetRate: inout Double) -> CGDirectDisplayID? {
        let previous = display
        guard let target = previous ?? create(),
              let raw = (target.value(forKey: "displayID") as? NSNumber)?.uint32Value, raw != 0 else {
            failed = true
            agentLog("virtual display: not created")
            return nil
        }
        var applied = apply(target, s)
        if !applied && targetRate > 60, let fallback = settings(points.0, points.1, hiDPI: hiDPI, refreshRate: 60) {
            targetRate = 60
            applied = apply(target, fallback)
        }
        guard applied else {
            if previous == nil { failed = true }
            agentLog("virtual display: settings refused")
            return nil
        }
        display = target
        id = raw
        return raw
    }

    /// All paths (create, resize and system reconfiguration) use the same gate.
    /// Never enter a synchronous WindowServer mirror transaction on a sleeping screen.
    @MainActor static func ensureMirroredAndMain(timing: VirtualTiming? = nil) async -> Bool {
        let raw = id
        for attempt in 0..<50 {
            guard !Task.isCancelled, !stopping, raw != 0, id == raw else { return false }
            let ids = onlineIDs()
            if ids.contains(raw), CGDisplayBounds(raw).width > 0 {
                if ids.contains(where: { $0 != raw && CGDisplayIsAsleep($0) != 0 }) {
                    if attempt % 10 == 0 { Unlocker.wakeDisplay() }
                } else {
                    timing?.mark("online_awake")
                    if !needsRepair(ids) { return true }
                    guard mirrorOthers(ids) else { return false }
                    // WindowServer may report the old topology briefly after commit.
                    for _ in 0..<10 {
                        guard !Task.isCancelled, !stopping, id == raw else { return false }
                        let current = onlineIDs()
                        if current.contains(raw), !needsRepair(current) { return true }
                        try? await Task.sleep(nanoseconds: 100_000_000)
                    }
                    agentLog("virtual display: mirror or main display not confirmed")
                    return false
                }
            }
            try? await Task.sleep(nanoseconds: 100_000_000)
        }
        agentLog("virtual display: display topology not ready after 5 s, skipped mirror")
        return false
    }

    /// Settings only offer the mode: while the real screens mirror this display the system keeps the one in use
    /// (every scale looked the same on a real Mac, 2026-12-16), so the asked one is put in use here. The
    /// system lists it a moment after the settings change, hence the retries.
    @MainActor private static func use(_ points: (Int, Int), hiDPI: Bool, refreshRate: Double) async {
        let raw = id
        let pixelWidth = hiDPI ? points.0 * 2 : points.0
        for attempt in 1...20 {
            guard !Task.isCancelled, !stopping, id == raw else { return }
            let done: Bool = {
                if let cur = CGDisplayCopyDisplayMode(raw), cur.width == points.0, cur.height == points.1, cur.pixelWidth == pixelWidth,
                   (cur.refreshRate == 0 || abs(cur.refreshRate - refreshRate) < 1.0) { return true }
                let options = [kCGDisplayShowDuplicateLowResolutionModes as String: true] as CFDictionary
                let modes = (CGDisplayCopyAllDisplayModes(raw, options) as? [CGDisplayMode]) ?? []
                let matching = modes.filter { $0.width == points.0 && $0.height == points.1 && $0.pixelWidth == pixelWidth }
                guard let m = matching.first(where: { abs($0.refreshRate - refreshRate) < 1.0 }) ?? matching.first else { return false }
                var config: CGDisplayConfigRef?
                guard CGBeginDisplayConfiguration(&config) == .success, let cfg = config else { return false }
                guard CGConfigureDisplayWithDisplayMode(cfg, raw, m, nil) == .success else { CGCancelDisplayConfiguration(cfg); return false }
                return CGCompleteDisplayConfiguration(cfg, .forSession) == .success
            }()
            if done { agentLog("virtual display: \(points.0)x\(points.1) pt @ \(Int(refreshRate)) Hz in use (attempt \(attempt))"); return }
            try? await Task.sleep(nanoseconds: 100_000_000)
        }
        agentLog("virtual display: could not put \(points.0)x\(points.1) pt, hidpi \(hiDPI), \(Int(refreshRate)) Hz in use")
    }

    private static var origins: [CGDirectDisplayID: CGPoint] = [:]

    static var needsMirrorRepair: Bool {
        !stopping && active && needsRepair(onlineIDs())
    }

    private static func needsRepair(_ ids: [CGDirectDisplayID]) -> Bool {
        !ids.contains(id) || CGDisplayIsMain(id) == 0 || ids.contains { $0 != id && CGDisplayMirrorsDisplay($0) != id }
    }

    private static func mirrorOthers(_ ids: [CGDirectDisplayID]) -> Bool {
        // Mirroring can leave a real screen at the made-up display's size afterwards, so its mode and
        // place are kept (the mode also in the file, in case this process is killed) and put back.
        for other in ids where other != id && CGDisplayMirrorsDisplay(other) != id {
            DisplayModes.remember(other)
            if origins[other] == nil { origins[other] = CGDisplayBounds(other).origin }
        }
        if ids.contains(where: { $0 != id && CGDisplayIsAsleep($0) != 0 }) { return false }
        var config: CGDisplayConfigRef?
        guard CGBeginDisplayConfiguration(&config) == .success, let cfg = config else { return false }
        for other in ids where other != id && CGDisplayMirrorsDisplay(other) != id {
            guard CGConfigureDisplayMirrorOfDisplay(cfg, other, id) == .success else {
                CGCancelDisplayConfiguration(cfg)
                return false
            }
        }
        guard CGConfigureDisplayOrigin(cfg, id, 0, 0) == .success else {
            CGCancelDisplayConfiguration(cfg)
            return false
        }
        let began = monotonicNow()
        let result = CGCompleteDisplayConfiguration(cfg, .forSession)
        if result != .success {
            agentLog("virtual display: could not mirror the real screens: error \(result.rawValue) after \(Int((monotonicNow() - began) * 1000)) ms")
            logDisplays()
        }
        return result == .success
    }

    /// Whether the MacBook's lid is shut; false on a Mac without one.
    static var lidShut: Bool {
        let root = IOServiceGetMatchingService(kIOMainPortDefault, IOServiceMatching("IOPMrootDomain"))
        guard root != 0 else { return false }
        defer { IOObjectRelease(root) }
        let state = IORegistryEntryCreateCFProperty(root, "AppleClamshellState" as CFString, kCFAllocatorDefault, 0)
        return (state?.takeRetainedValue() as? NSNumber)?.boolValue ?? false
    }

    static var lidKeepsDark: Bool {
        let awake = onlineIDs().filter { CGDisplayVendorNumber($0) != calabiVirtualDisplayVendor }.map { CGDisplayIsAsleep($0) == 0 }
        return lidKeepsScreensDark(lidShut: lidShut, realScreensAwake: awake, virtualInUse: active)
    }

    @MainActor private static func realScreensAwake() async -> Bool {
        for attempt in 0..<50 {
            guard !Task.isCancelled, !stopping else { return false }
            if !onlineIDs().contains(where: { CGDisplayVendorNumber($0) != calabiVirtualDisplayVendor && CGDisplayIsAsleep($0) != 0 }) { return true }
            if attempt % 10 == 0 { Unlocker.wakeDisplay() }
            try? await Task.sleep(nanoseconds: 100_000_000)
        }
        return false
    }

    /// Every display the system has online, to tell which one stood in the way. Ours has vendor ca1a.
    static func logDisplays() {
        for d in onlineIDs() {
            agentLog("display \(d): vendor \(String(CGDisplayVendorNumber(d), radix: 16)) model \(String(CGDisplayModelNumber(d), radix: 16))"
                + " builtin \(CGDisplayIsBuiltin(d) != 0) main \(CGDisplayIsMain(d) != 0) mirrors \(CGDisplayMirrorsDisplay(d))"
                + " asleep \(CGDisplayIsAsleep(d) != 0) active \(CGDisplayIsActive(d) != 0)"
                + " \(CGDisplayPixelsWide(d))x\(CGDisplayPixelsHigh(d))")
        }
    }

    private static func pumpMainRunLoop(_ seconds: TimeInterval) {
        let end = Date().addingTimeInterval(seconds)
        if Thread.isMainThread {
            while Date() < end {
                RunLoop.main.run(mode: .default, before: min(end, Date().addingTimeInterval(0.05)))
            }
        } else {
            Thread.sleep(forTimeInterval: seconds)
        }
    }

    private static func onlineIDs() -> [CGDirectDisplayID] {
        var ids = [CGDirectDisplayID](repeating: 0, count: 16); var n: UInt32 = 0
        CGGetOnlineDisplayList(16, &ids, &n)
        return Array(ids.prefix(Int(n)))
    }

    /// Removes the virtual display and lets the real screens go back to how they were.
    static func stop() {
        guard display != nil else { return }
        stopping = true
        defer { stopping = false }
        let oldID = id
        var config: CGDisplayConfigRef?
        if CGBeginDisplayConfiguration(&config) == .success, let cfg = config {
            for other in onlineIDs() where CGDisplayMirrorsDisplay(other) == oldID {
                CGConfigureDisplayMirrorOfDisplay(cfg, other, kCGNullDirectDisplay)
            }
            _ = CGCompleteDisplayConfiguration(cfg, .forSession)
            afterChange?()
        }
        display = nil; id = 0; exactPixels = nil
        // Pump the main run loop instead of blocking with usleep: CoreGraphics delivers display
        // teardown and mirror-release notifications on the main run loop, and in-process display
        // queries stay stale until those events are processed.
        let waitEnd = Date().addingTimeInterval(2.0)
        while Date() < waitEnd {
            pumpMainRunLoop(0.05)
            afterChange?()
            let cur = onlineIDs()
            let stillMirrored = cur.contains { CGDisplayMirrorsDisplay($0) == oldID }
            if !cur.contains(oldID) && !stillMirrored { break }
        }
        // Once the mirror is gone, put every real screen's mode and place back as they were.
        for attempt in 1...8 {
            let restored = DisplayModes.restoreAll()
            afterChange?()
            if restored { agentLog("virtual display: real screens restored (attempt \(attempt))"); break }
            if attempt == 8 { agentLog("virtual display: real screens NOT restored") }
            else { pumpMainRunLoop(0.25) }
        }
        var config2: CGDisplayConfigRef?
        if !origins.isEmpty, CGBeginDisplayConfiguration(&config2) == .success, let cfg = config2 {
            for (other, p) in origins where CGDisplayIsOnline(other) != 0 { CGConfigureDisplayOrigin(cfg, other, Int32(p.x), Int32(p.y)) }
            _ = CGCompleteDisplayConfiguration(cfg, .forSession)
            afterChange?()
            pumpMainRunLoop(0.1)
        }
        origins.removeAll()
    }
}
