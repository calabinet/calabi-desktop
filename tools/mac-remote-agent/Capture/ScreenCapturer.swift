import AppKit
import ScreenCaptureKit

/// One capture attempt. Stream startup and video callbacks may overlap, so
/// milestones use the same monotonic origin and are not summed together.
final class CaptureStartup {
    private let lock = NSLock()
    private let began = monotonicNow()
    private var fields: [String: Int]
    private var reportsLeft = 0
    // Accessed only on encodeQueue. No lock or clock read per ordinary frame.
    private var sawPixels = false

    init(epoch: UInt64, stopMS: Int, display: UInt32) {
        fields = ["epoch": Int(epoch), "stop": stopMS, "display": Int(display)]
    }

    func record(_ name: String, _ value: Int? = nil) {
        lock.lock()
        defer { lock.unlock() }
        guard fields[name] == nil else { return }
        fields[name] = value ?? Int((monotonicNow() - began) * 1000)
        // Stats can be dropped under load. The page deduplicates these snapshots.
        reportsLeft = 3
    }

    func pixelsReady() {
        guard !sawPixels else { return }
        sawPixels = true
        record("pixels")
    }

    func snapshot() -> [String: Int]? {
        lock.lock()
        defer { lock.unlock() }
        guard reportsLeft > 0 else { return nil }
        reportsLeft -= 1
        return fields
    }
}

/// ScreenCaptureKit capture of one display, leaving out every window owned by the guard process.
final class ScreenCapturer: NSObject, SCStreamOutput, SCStreamDelegate {
    private var stream: SCStream?
    private let queue = DispatchQueue(label: "net.calabi.capture")
    var onFrame: ((CVPixelBuffer, CMTime) -> Void)?
    var onStopped: ((Error) -> Void)?
    private(set) var displayID: CGDirectDisplayID = 0
    private(set) var width = 0, height = 0

    /// Pixel size the display is captured at before the long-edge limit.
    static func nativePixelSize(of id: CGDirectDisplayID) -> (Int, Int) {
        if let m = CGDisplayCopyDisplayMode(id) { return (m.pixelWidth, m.pixelHeight) }
        return (CGDisplayPixelsWide(id), CGDisplayPixelsHigh(id))
    }

    private func filter(for id: CGDirectDisplayID, excludePid: pid_t?, timing: CaptureStartup? = nil) async throws -> (SCContentFilter, SCDisplay) {
        var content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
        timing?.record("content")
        guard let display = content.displays.first(where: { $0.displayID == id }) ?? content.displays.first else {
            throw NSError(domain: "capture", code: 1, userInfo: [NSLocalizedDescriptionKey: "no such display"])
        }
        var excluded: [SCWindow] = []
        if let pid = excludePid {
            // The guard's overlays may still be appearing (hot plug); look for up to two seconds.
            for _ in 0..<20 {
                excluded = content.windows.filter { $0.owningApplication?.processID == pid }
                if !excluded.isEmpty { break }
                try await Task.sleep(nanoseconds: 100_000_000)
                content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
            }
            if excluded.isEmpty { agentLog("WARNING: no guard window found to exclude from the capture") }
        }
        return (SCContentFilter(display: display, excludingWindows: excluded), display)
    }

    private func configuration(for id: CGDirectDisplayID, config: CaptureConfig) -> SCStreamConfiguration {
        let native = Self.nativePixelSize(of: id)
        // On the virtual display the picture is exactly the size the controller asked for.
        var size = fitSize(width: native.0, height: native.1, maxEdge: config.maxEdge)
        if id == VirtualScreen.id, let exact = VirtualScreen.exactPixels { size = (exact.0, exact.1) }
        width = size.width; height = size.height
        let cfg = SCStreamConfiguration()
        cfg.width = size.width; cfg.height = size.height
        cfg.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        // Give ScreenCaptureKit ~10% VSync jitter headroom (e.g. 1/66s for 60 fps) so minor
        // compositor scheduling jitter does not drop every few VSyncs and cap 60 Hz video at ~52 fps.
        cfg.minimumFrameInterval = CMTime(value: 1000, timescale: CMTimeScale(max(1, config.fps) * 1100))
        // The controller draws the pointer itself, in the shape CursorShape reports.
        cfg.showsCursor = false
        cfg.queueDepth = 4
        return cfg
    }

    func start(display id: CGDirectDisplayID, excludePid: pid_t?, config: CaptureConfig, timing: CaptureStartup) async throws {
        await stop()
        timing.record("stream_setup")
        let (flt, display) = try await filter(for: id, excludePid: excludePid, timing: timing)
        timing.record("filter")
        displayID = display.displayID
        let s = SCStream(filter: flt, configuration: configuration(for: displayID, config: config), delegate: self)
        try s.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
        timing.record("stream_request")
        try await s.startCapture()
        timing.record("stream_ready")
        stream = s
    }

    /// Re-evaluates which windows to leave out, for example after a display was plugged in.
    func refreshFilter(excludePid: pid_t?, config: CaptureConfig) async {
        guard let s = stream else { return }
        do {
            let (flt, _) = try await filter(for: displayID, excludePid: excludePid)
            try await s.updateContentFilter(flt)
            try await s.updateConfiguration(configuration(for: displayID, config: config))
        } catch { agentLog("capture refresh failed: \(errorName(error))") }
    }

    func stop() async {
        if let s = stream { try? await s.stopCapture() }
        stream = nil
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, CMSampleBufferIsValid(sampleBuffer) else { return }
        // Only complete frames carry new pixels; idle and blank notifications are skipped.
        guard let infos = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]],
              let raw = infos.first?[.status] as? Int, SCFrameStatus(rawValue: raw) == .complete,
              let pixels = CMSampleBufferGetImageBuffer(sampleBuffer) else { return }
        onFrame?(pixels, CMSampleBufferGetPresentationTimeStamp(sampleBuffer))
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) { onStopped?(error) }
}
