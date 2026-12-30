import AppKit
var signalSources: [DispatchSourceSignal] = []
import ScreenCaptureKit

// calabi-capture: captures one display, encodes H.264, injects remote input, unlocks the
// session. It never touches the network; the daemon owns the single local socket.
// Protocol: Common/Frame.swift.

var socketPath = ""
var verifyAccount: String?
var checkOnly = false, requestPermissions = false, checkSocket = ""
var blackoutLimit: TimeInterval?
var layoutOnly = false
var args = Array(CommandLine.arguments.dropFirst())
while !args.isEmpty {
    let a = args.removeFirst()
    if a == "--socket" { socketPath = args.isEmpty ? "" : args.removeFirst() }
    else if a == "--verify" { verifyAccount = args.isEmpty ? "" : args.removeFirst() }
    else if a == "--check" { checkOnly = true }
    else if a == "--check-socket" { checkSocket = args.isEmpty ? "" : args.removeFirst() }
    else if a == "--request" { requestPermissions = true }
    else if a == "--layout" { layoutOnly = true }
    else if a == "--blackout" { blackoutLimit = min(max(TimeInterval(args.isEmpty ? "" : args.removeFirst()) ?? 0, 1), 3600) }
    else { FileHandle.standardError.write("unknown argument \(a)\n".data(using: .utf8)!); exit(64) }
}
if layoutOnly { runLayout() }
if let limit = blackoutLimit { runBlackout(limit: limit) }
if let account = verifyAccount { runVerify(account: account) }
if !checkSocket.isEmpty { runPermissionCheckViaSocket(path: checkSocket) }
if checkOnly { runPermissionCheck(request: requestPermissions) }
if socketPath.isEmpty { FileHandle.standardError.write("usage: calabi-capture --socket PATH | --check [--request] | --check-socket PATH | --verify ACCOUNT | --blackout SECONDS | --layout\n".data(using: .utf8)!); exit(64) }

let app = NSApplication.shared
app.setActivationPolicy(.accessory)

let link = FrameSocket()
let capturer = ScreenCapturer()
let injector = Injector()
injector.finderFileKeys = { FinderFocus.fileKeysApply() }
let encodeQueue = DispatchQueue(label: "net.calabi.encode", qos: .userInteractive)
let focusQueue = DispatchQueue(label: "net.calabi.focus", qos: .utility)

// State below is touched on the main queue, except the encoder pieces which live on encodeQueue.
var config = CaptureConfig()
var excludePid: pid_t?
var wantedDisplay: UInt32 = CGMainDisplayID()
var lastDaemonContact = monotonicNow()
var lastTick = monotonicNow()
var lidDark = false  // the lid is shut and no screen is lit: there is nothing to show
var capturing = false
var starting = false
var captureEpoch: UInt64 = 0
var startupTiming: CaptureStartup?
var displayCallbacks = 0
var captureStarts = 0
var encoder: VideoEncoder?
var videoV2Mode = false
var selectedCodec: VideoCodec = .h264
var selectedProfile = "main"
var selectedLowLatency = true
var pendingMinGeneration: UInt32 = 1
var genCounter = GenerationCounter()
var activeGeneration: UInt32 = 0
// Kept on encodeQueue: the last picture, so a key frame can be produced on demand while idle.
var lastPixels: CVPixelBuffer?
var lastPts = CMTime.invalid
var sharpenTimerRunning = false
let paceLock = NSLock()  // guards pacer: main queue, encodeQueue and the encoder's callback use it
var pacer = PicturePacer()
var keyframeWanted = false
var scheduler = KeyframeScheduler(interval: 10)
var sequence: UInt32 = 0
var framesSent = 0, bytesSent = 0, keyFrames = 0, droppedFrames = 0
var lastError = ""
var editingTapSeq: UInt32 = 0
var lastEditingSent = false
let endingBlackout = GammaBlackout(interval: 0.005, blind: true)

func sendStats(editing: Bool, tapSeq: UInt32) {
    lastEditingSent = editing
    let p = injector.pointerLocation()
    var stats: [String: Any] = [
        "frames": framesSent, "bytes": bytesSent, "key_frames": keyFrames, "dropped": droppedFrames,
        "input": injector.injected, "input_dropped": injector.dropped, "malformed": injector.malformed,
        "pointer_x": p.x, "pointer_y": p.y, "capturing": capturing, "locked": Unlocker.isLocked(),
        "clipboard_access": ClipboardBridge.access,
        "editing": editing, "tap_seq": Int(tapSeq),
    ]
    if lidDark { stats["lid_closed"] = true }
    if let done = Unlocker.loginDone() { stats["login_done"] = done }
    if let timing = startupTiming?.snapshot() { stats["capture_ms"] = timing }
    sendJSON(CaptureToDaemon.stats, stats)
}

func scheduleTapFocusProbe() {
    editingTapSeq &+= 1
    let seq = editingTapSeq
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.07) {
        guard editingTapSeq == seq else { return }
        if Unlocker.isLocked() {
            sendStats(editing: false, tapSeq: seq)
            return
        }
        focusQueue.async {
            let editing = FinderFocus.isEditableFocused()
            DispatchQueue.main.async {
                guard editingTapSeq == seq else { return }
                sendStats(editing: editing, tapSeq: seq)
                if !editing {
                    // Electron/Web apps sometimes update AX focus slightly later after a click.
                    DispatchQueue.main.asyncAfter(deadline: .now() + 0.14) {
                        guard editingTapSeq == seq, !Unlocker.isLocked() else { return }
                        focusQueue.async {
                            let lateEditing = FinderFocus.isEditableFocused()
                            if lateEditing {
                                DispatchQueue.main.async {
                                    guard editingTapSeq == seq else { return }
                                    sendStats(editing: true, tapSeq: seq)
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

func sendJSON(_ type: UInt8, _ object: [String: Any]) { if !link.send(encodeJSONFrame(type, object)) { shutdown("connection lost") } }

func shutdown(_ reason: String) {
    agentLog("shutting down: \(reason)")
    DispatchQueue.main.async {
        Unlocker.cancel()
        endingDisplays = true
        cancelVirtualChange()
        injector.releaseAll()
        VirtualScreen.stop()
        DisplayModes.restoreAll()
        LocalAudio.restoreAll()
        FileReceiver.removeAll()
        sender.drop()
        finderMenu.stop()
        encodeQueue.sync { encoder?.invalidate(); encoder = nil }
        if endingBlackout.engaged {
            endingBlackout.waitUntilDisplaysSleep(timeout: 2.5)
        }
        exit(0)
    }
}

func onlineDisplays() -> [DisplayInfo] {
    var ids = [CGDirectDisplayID](repeating: 0, count: 16)
    var n: UInt32 = 0
    CGGetOnlineDisplayList(16, &ids, &n)
    return ids.prefix(Int(n)).compactMap { id in
        if CGDisplayIsInMirrorSet(id) != 0 && CGDisplayMirrorsDisplay(id) != kCGNullDirectDisplay { return nil }  // a mirror is the same picture
        let b = CGDisplayBounds(id)
        let native = ScreenCapturer.nativePixelSize(of: id)
        return DisplayInfo(id: id, x: b.origin.x, y: b.origin.y, width: b.width, height: b.height,
                           scale: b.width > 0 ? Double(native.0) / b.width : 1, isMain: CGDisplayIsMain(id) != 0)
    }
}

func publishDisplays(restored: Bool = false, timing: [String: Int]? = nil) {
    let listStart = monotonicNow()
    let list = onlineDisplays()
    injector.mapper = CoordinateMapper(displays: list)
    let json = list.map { d -> [String: Any] in
        var item: [String: Any] = ["id": d.id, "x": d.x, "y": d.y, "w": d.width, "h": d.height, "scale": d.scale, "main": d.isMain]
        item.merge(DisplayModes.describe(d.id)) { _, new in new }
        return item
    }
    var msg: [String: Any] = ["displays": json, "virtual": VirtualScreen.available, "virtual_active": VirtualScreen.active]
    if var report = timing {
        report["list"] = Int((monotonicNow() - listStart) * 1000)
        msg["virtual_ms"] = report
    }
    msg["display_callbacks"] = displayCallbacks
    msg["capture_epoch"] = captureEpoch
    if restored { msg["restored"] = true }
    sendJSON(CaptureToDaemon.displays, msg)
    if !list.contains(where: { $0.id == wantedDisplay }) { wantedDisplay = list.first(where: { $0.isMain })?.id ?? list.first?.id ?? wantedDisplay }
}

func reportError(_ code: String, _ detail: String = "") {
    if lastError != code { agentLog("error: \(code) \(detail)") }
    lastError = code
    sendJSON(CaptureToDaemon.error, ["code": code, "detail": detail])
}

func makeEncoder(width: Int, height: Int, timing: CaptureStartup?) {
    timing?.record("encoder_start")
    encoder?.invalidate()
    encoder = nil

    let v2 = videoV2Mode
    let codec: VideoCodec = v2 ? selectedCodec : .h264
    let profile = v2 ? selectedProfile : "main"
    let lowLatency = v2 ? selectedLowLatency : true
    let dispSnapshot = wantedDisplay
    let genSnapshot: UInt32
    if v2 {
        genSnapshot = genCounter.next(minGeneration: pendingMinGeneration)
        pendingMinGeneration = 1
        activeGeneration = genSnapshot
    } else {
        genSnapshot = 0
        activeGeneration = 0
    }

    guard let e = VideoToolboxEncoder(
        codec: codec, profile: profile, width: width, height: height,
        fps: config.fps, bitrate: config.bitrate, keyframeSeconds: config.keyframeSeconds,
        generation: genSnapshot, displayID: dispSnapshot
    ) else {
        reportError("encoder-init-failed", "could not create \(codec.rawValue) encoder \(width)x\(height)")
        return
    }

    timing?.record("encoder_ready")
    timing?.record("generation", Int(genSnapshot))
    if v2 {
        // Send TypeVideoConfig(gen) BEFORE any TypeVideoV2 frame of this generation.
        sendJSON(CaptureToDaemon.videoConfig, [
            "generation": Int(genSnapshot),
            "codec": codec.rawValue,
            "codec_id": Int(codec.codecID),
            "profile": profile,
            "width": width,
            "height": height,
            "fps": config.fps,
            "bitrate": config.bitrate,
            "bit_depth": 8,
            "chroma": "420",
            "low_latency": lowLatency,
        ])
    }

    e.onDropped = { dropGen in
        if v2 && dropGen != activeGeneration { return }
        droppedFrames += 1
        scheduler.request()
    }
    e.onFrame = { data, isKey, pts, frameGen, frameCodecID, frameDisplayID in
        if v2 && frameGen != activeGeneration { return }
        if isKey { timing?.record("encoded") }
        let seq = sequence
        sequence &+= 1
        let frameType: UInt8
        let payload: [UInt8]
        if v2 {
            frameType = CaptureToDaemon.videoV2
            payload = encodeVideoV2Payload(
                display: frameDisplayID, sequence: seq, ptsUs: pts,
                isKey: isKey, codecID: frameCodecID, generation: frameGen, data: data)
        } else {
            frameType = CaptureToDaemon.video
            payload = encodeVideoV1Payload(
                display: frameDisplayID, sequence: seq, ptsUs: pts,
                isKey: isKey, data: data)
        }
        if link.send(encodeFrame(frameType, payload)) {
            framesSent += 1; bytesSent += data.count; if isKey { keyFrames += 1 }
            paced { $0.output(bytes: data.count, isKey: isKey) }
        } else { shutdown("connection lost while sending video") }
    }
    encoder = e
    scheduler = KeyframeScheduler(interval: config.keyframeSeconds)
    _ = scheduler.shouldForce(now: monotonicNow() - 1000)  // arm: the first frame goes out as a key frame
    scheduler.request()
}

func paced<T>(_ body: (inout PicturePacer) -> T) -> T {
    paceLock.lock()
    defer { paceLock.unlock() }
    return body(&pacer)
}

/// Runs on encodeQueue. PicturePacer slows an almost-static desktop down to 1 fps from the size of
/// the encoder's own output, without ever locking GPU IOSurfaces onto the CPU or dropping frames
/// during typing/video playback.
func encodePicture(_ pixels: CVPixelBuffer, pts: CMTime, forceImmediate: Bool = false, timing: CaptureStartup? = nil) {
    let w = CVPixelBufferGetWidth(pixels), h = CVPixelBufferGetHeight(pixels)
    let resized = (encoder == nil || encoder!.width != w || encoder!.height != h)
    if resized { makeEncoder(width: w, height: h, timing: timing) }
    let now = monotonicNow()
    var idleQuiet = false
    if !forceImmediate && !keyframeWanted && !resized {
        idleQuiet = paced { $0.quiet(now: now) }
        if !paced({ $0.changed(now: now) }) { return }
    }
    // Skip periodic keyframes while the desktop is idle/quiet (TCP is lossless and explicit
    // keyframe requests still force one immediately), eliminating periodic 3–5 Mbps idle spikes.
    let force = (idleQuiet && !keyframeWanted && !forceImmediate && !resized) ? false : scheduler.shouldForce(now: now)
    if resized && encoder != nil { timing?.record("submit") }
    // A repeated picture carries the time it was repeated, which can be later than the time stamped
    // on the next one from the screen. The encoder needs them in order.
    var pts = pts
    if lastPts.isValid && pts <= lastPts { pts = lastPts + CMTime(value: 1, timescale: 1000) }
    lastPts = pts
    encoder?.encode(pixels, pts: pts, forceKey: force)
    paced { $0.encoded(now: now) }
    let restarted = forceImmediate || keyframeWanted || resized
    keyframeWanted = false
    if restarted && encoder != nil { sharpen() }
}

/// Runs on encodeQueue: encodes the last picture again for a moment, unless the screen moves on.
func sharpen() {
    paced { $0.sharpen(now: monotonicNow()) }
    guard !sharpenTimerRunning else { return }
    sharpenTimerRunning = true
    sharpenStep()
}

func sharpenStep() {
    encodeQueue.asyncAfter(deadline: .now() + PicturePacer.sharpenInterval) {
        guard encoder != nil, lastPixels != nil, paced({ $0.sharpening(now: monotonicNow()) }) else {
            sharpenTimerRunning = false
            return
        }
        repeatPicture()
        sharpenStep()
    }
}

func repeatPicture() {
    guard let pixels = lastPixels, paced({ $0.repeatDue(now: monotonicNow()) }) else { return }
    encodePicture(pixels, pts: CMClockGetTime(CMClockGetHostTimeClock()))
}

/// ScreenCaptureKit sends nothing while the screen does not change. `lastPixels` is only encoded again
/// when a controller requests a key frame (and briefly after, see `sharpen`) or when pacing held the
/// last change back, so a truly static desktop sends zero video traffic.
func startIdleRefresh() {
    let t = DispatchSource.makeTimerSource(queue: encodeQueue)
    t.schedule(deadline: .now() + 0.1, repeating: 0.1)
    t.setEventHandler {
        guard keyframeWanted, let pixels = lastPixels else { repeatPicture(); return }
        scheduler.request()
        let now = CMClockGetTime(CMClockGetHostTimeClock())
        encodePicture(pixels, pts: now, forceImmediate: true)
    }
    t.resume()
    idleTimer = t
}
var idleTimer: DispatchSourceTimer?

/// Failed starts in a row.
var captureFailures = 0

func startCapture(stopMS: Int = 0) {
    guard !starting else { return }
    guard CGPreflightScreenCaptureAccess() else {
        reportError("screen-recording-denied", "grant Screen Recording to Calabi Remote Agent")
        DispatchQueue.main.asyncAfter(deadline: .now() + 2) { startCapture() }
        return
    }
    starting = true
    captureEpoch &+= 1
    let epoch = captureEpoch
    let targetDisplay = wantedDisplay
    captureStarts &+= 1
    let timing = CaptureStartup(epoch: epoch, stopMS: stopMS, display: targetDisplay)
    timing.record("starts", captureStarts)
    startupTiming = timing
    let targetExclude = excludePid
    let targetConfig = config
    Task {
        do {
            capturer.onFrame = { pixels, pts in
                encodeQueue.async {
                    lastPixels = pixels
                    timing.pixelsReady()
                    encodePicture(pixels, pts: pts, timing: timing)
                }
            }
            capturer.onStopped = { error in
                agentLog("capture stopped: \(errorName(error))")
                DispatchQueue.main.async {
                    guard epoch == captureEpoch else { return }
                    capturing = false; starting = false; reportError("capture-stopped", errorName(error)); DispatchQueue.main.asyncAfter(deadline: .now() + 1) { startCapture() }
                }
            }
            try await capturer.start(display: targetDisplay, excludePid: targetExclude, config: targetConfig, timing: timing)
            DispatchQueue.main.async {
                guard epoch == captureEpoch else {
                    Task { await capturer.stop() }
                    return
                }
                capturing = true; starting = false; lastError = ""; captureFailures = 0
                injector.currentDisplay = targetDisplay
                agentLog("capturing display \(targetDisplay) at \(capturer.width)x\(capturer.height)")
            }
        } catch {
            DispatchQueue.main.async {
                guard epoch == captureEpoch else { return }
                starting = false
                reportError("capture-failed", errorName(error))
                let delay = captureRetryDelay(failures: captureFailures)
                captureFailures += 1
                DispatchQueue.main.asyncAfter(deadline: .now() + delay) {
                    guard epoch == captureEpoch else { return } // started again meanwhile
                    startCapture()
                }
            }
        }
    }
}

func restartCapture() {
    guard capturing || starting else { startCapture(); return }
    captureEpoch &+= 1
    let epoch = captureEpoch
    let stopStart = monotonicNow()
    Task {
        await capturer.stop()
        DispatchQueue.main.async {
            guard epoch == captureEpoch else { return }
            capturing = false; starting = false
            encodeQueue.async { encoder?.invalidate(); encoder = nil; lastPixels = nil }
            startCapture(stopMS: Int((monotonicNow() - stopStart) * 1000))
        }
    }
}

// The Mac's sound for the controller. Asked for by the daemon when the
// controller ticked "play remote sound" for this session; the Mac's own output is silenced meanwhile.
var audioCapture: AnyObject?
var audioWanted = false
var audioRestartAttempts = 0
var audioListening = false

func reportAudio(_ state: String, _ extra: [String: Any] = [:]) {
    sendJSON(CaptureToDaemon.audioState, ["state": state].merging(extra) { a, _ in a })
}

/// Silences the current output device and tells the controller how it went.
func silenceAndReport() {
    let silenced = LocalAudio.silenceDefaultOutput()
    if !silenced { agentLog("the Mac's own output cannot be silenced: its sound also plays here") }
    reportAudio("on", ["codec": "mp4a.40.2", "sample_rate": Int(AudioFormat.sampleRate), "channels": Int(AudioFormat.channels),
                       "config": AudioFormat.audioSpecificConfig, "local_muted": silenced])
}

func startAudio() {
    guard audioCapture == nil else { return }
    guard #available(macOS 13.0, *) else { reportAudio("unsupported"); return }
    let a = AudioCapture()
    audioCapture = a
    let preferredDisplay: CGDirectDisplayID = VirtualScreen.active ? VirtualScreen.id : wantedDisplay
    a.onPacket = { pts, unit in
        if !link.send(encodeFrame(CaptureToDaemon.audio, audioFramePayload(pts: pts, unit))) { shutdown("connection lost") }
    }
    a.onStopped = { reason in
        DispatchQueue.main.async {
            agentLog("sound capture stopped: \(reason)")
            audioCapture = nil
            if audioWanted {
                // Display reconfiguration (e.g. closing MacBook lid) terminates SCStream bound to
                // the built-in panel; automatically re-attach to an active/virtual display.
                DispatchQueue.main.asyncAfter(deadline: .now() + 1.0) {
                    if audioWanted && audioCapture == nil { startAudio() }
                }
            } else {
                reportAudio("failed", ["reason": "stopped"])
            }
        }
    }
    Task {
        do {
            try await a.start(preferredDisplay: preferredDisplay)
            DispatchQueue.main.async {
                audioRestartAttempts = 0
                silenceAndReport()
                if !audioListening {
                    // Headphones plugged in, another output chosen: silence that one too.
                    audioListening = LocalAudio.onDefaultOutputChange(queue: .main) {
                        if audioCapture != nil { silenceAndReport() } else { _ = LocalAudio.silenceDefaultOutput() }
                    }
                }
            }
        } catch {
            DispatchQueue.main.async {
                agentLog("sound capture could not start: \(errorName(error))")
                audioCapture = nil
                if audioWanted && audioRestartAttempts < 5 {
                    audioRestartAttempts += 1
                    DispatchQueue.main.asyncAfter(deadline: .now() + 2.0) {
                        if audioWanted && audioCapture == nil { startAudio() }
                    }
                } else {
                    reportAudio("failed", ["reason": "start"])
                }
            }
        }
    }
}

// Files copied here in Finder, pasted on the controller: only when the daemon says this
// session copies files.
var filesOn = false
let sender = FileSender()
// Finder's "Paste Remote Files" for the controller's files.
let finderMenu = FinderMenu()
sender.send = { type, payload in if !link.send(encodeFrame(type, payload)) { shutdown("connection lost") } }

// Files copied on the controller, pasted here with ⌘V.
let files = FileReceiver()
files.sendRead = { r, offer in
    sendJSON(CaptureToDaemon.fileRead, ["offer": offer, "seq": r.seq, "index": r.index, "offset": r.offset, "count": r.count])
}
files.sendState = { sendJSON(CaptureToDaemon.fileState, $0) }
files.display = { wantedDisplay }
finderMenu.paste = { offer, dir in files.paste(offer: offer, into: dir, locked: Unlocker.isLocked()) }
files.injectPaste = {
    // The held ⌘V, now that the files are on the pasteboard.
    let command: UInt64 = 0x100000
    injector.handle(.key(code: 9, down: true, flags: command), force: true)
    injector.handle(.key(code: 9, down: false, flags: command), force: true)
}

var lastVirtualRequest: (w: Int, h: Int, scale: Int)?
func virtualRefreshRate() -> Double { config.fps > 60 ? 120.0 : 60.0 }

// All display mutations and completions run on the main queue. A new request
// supersedes an older one, including a repair waiting for a panel to wake.
var virtualChange: Task<Void, Never>?
var endingDisplays = false

func cancelVirtualChange() {
    virtualChange?.cancel()
    virtualChange = nil
}

func changeVirtual(_ req: (w: Int, h: Int, scale: Int), hz: Double) {
    guard !endingDisplays else { return }
    cancelVirtualChange()
    let resizing = VirtualScreen.active && wantedDisplay == VirtualScreen.id
    virtualChange = Task { @MainActor in
        let timing = VirtualTiming()
        let id = await VirtualScreen.show(pixels: (req.w, req.h), scale: req.scale, refreshRate: hz, timing: timing)
        guard !Task.isCancelled else { return }
        if let id {
            wantedDisplay = id
        } else if !resizing && VirtualScreen.active && VirtualScreen.needsMirrorRepair {
            agentLog("virtual display: falling back to the physical desktop")
            VirtualScreen.stop()
            guard !Task.isCancelled else { return }
            wantedDisplay = CGMainDisplayID()
        }
        virtualChange = nil
        publishDisplays(timing: timing.report(success: id != nil))
        restartCapture()
    }
}

/// Once a second. When the power is plugged in or the lid is opened, the desktop is set up as it would have been.
func watchLid() {
    let dark = !endingDisplays && VirtualScreen.lidKeepsDark
    guard dark != lidDark else { return }
    lidDark = dark
    agentLog(dark ? "the lid is shut and no screen is lit" : "a screen is lit again")
    guard !dark, !endingDisplays, virtualChange == nil, !VirtualScreen.active else { return }
    if let req = lastVirtualRequest, VirtualScreen.available { changeVirtual(req, hz: virtualRefreshRate()) } else { restartCapture() }
}

func handleFrame(_ type: UInt8, _ payload: [UInt8]) {
    lastDaemonContact = monotonicNow()
    func json() -> [String: Any] { (try? JSONSerialization.jsonObject(with: Data(payload))) as? [String: Any] ?? [:] }
    switch type {
    case DaemonToCapture.videoSelect:
        guard let sel = VideoSelectConfig.parse(json()) else {
            reportError("encoder-init-failed", "invalid video_select payload")
            return
        }
        let oldHz = virtualRefreshRate()
        let nextCfg = CaptureConfig(fps: sel.fps, bitrate: sel.bitrate, maxEdge: sel.maxEdge, keyframeSeconds: sel.keyframeSeconds)
        let captureSettingsChanged = (nextCfg.fps != config.fps || nextCfg.maxEdge != config.maxEdge)
        config = nextCfg
        let newHz = virtualRefreshRate()
        encodeQueue.sync {
            videoV2Mode = true
            selectedCodec = sel.codec
            selectedProfile = sel.profile
            selectedLowLatency = sel.lowLatency
            pendingMinGeneration = sel.minGeneration
            // Force encoder rebuild with the newly selected codec/min_generation.
            encoder?.invalidate()
            encoder = nil
        }
        if oldHz != newHz && VirtualScreen.active, let req = lastVirtualRequest {
            changeVirtual(req, hz: newHz)
        } else if captureSettingsChanged && (capturing || starting) {
            restartCapture()
        } else if capturing {
            // Re-encode the last picture immediately under the new codec & generation so fallback
            // produces a keyframe even on a static desktop without restarting ScreenCaptureKit.
            encodeQueue.async {
                if let pixels = lastPixels {
                    let now = CMClockGetTime(CMClockGetHostTimeClock())
                    encodePicture(pixels, pts: now, forceImmediate: true)
                }
            }
        } else {
            startCapture()
        }
    case DaemonToCapture.config:
        let old = config
        let oldHz = virtualRefreshRate()
        let c = CaptureConfig.parse(json())
        let changed = c != old
        let bitrateOnly = changed && old.fps == c.fps && old.maxEdge == c.maxEdge && old.keyframeSeconds == c.keyframeSeconds
        config = c
        let newHz = virtualRefreshRate()
        if bitrateOnly && capturing {
            // In-place bitrate adjustment does NOT rebuild the encoder or increment generation.
            encodeQueue.async {
                encoder?.setBitrate(c.bitrate)
                if c.bitrate > old.bitrate { sharpen() }  // a still screen was sent with fewer bits
            }
        } else if changed && oldHz != newHz && VirtualScreen.active, let req = lastVirtualRequest {
            changeVirtual(req, hz: newHz)
        } else if changed && (capturing || starting) {
            restartCapture()
        } else {
            startCapture()
        }
    case DaemonToCapture.selectDisplay:
        if let id = json()["id"] as? Int, onlineDisplays().contains(where: { $0.id == UInt32(id) }) {
            wantedDisplay = UInt32(id); restartCapture()
        }
    case DaemonToCapture.virtualDisplay:
        let v = json()
        if v["off"] as? Bool == true {
            cancelVirtualChange()
            lastVirtualRequest = nil
            let ending = (v["ending"] as? Bool) == true
            if ending {
                endingDisplays = true
                Unlocker.cancel()
                // Hold the physical displays black via gamma zero-table (same mechanism as the
                // login-window blackout, every 5 ms + after every display change) and immediately
                // lock the session so WindowServer replaces the desktop framebuffer with the lock
                // screen before virtual-display teardown and mode restoration run.
                endingBlackout.engage(reason: "session ending")
                VirtualScreen.afterChange = { endingBlackout.enforce() }
                if !sessionScreenLocked() && lockScreenImmediately() {
                    let lockDeadline = Date().addingTimeInterval(1.5)
                    while Date() < lockDeadline && !sessionScreenLocked() {
                        endingBlackout.enforce()
                        RunLoop.main.run(mode: .default, before: Date().addingTimeInterval(0.02))
                    }
                    // Wait until the lock-screen shield window is actually on-screen in
                    // WindowServer (bounded at 1.5s), then hold briefly for its fade-in to finish
                    // before VirtualScreen.stop() triggers an Apple Silicon mode-set.
                    let windowDeadline = Date().addingTimeInterval(1.5)
                    var lockWindowUp = false
                    while Date() < windowDeadline {
                        endingBlackout.enforce()
                        if let list = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]],
                           hasOnScreenLockWindow(list) {
                            lockWindowUp = true
                            break
                        }
                        RunLoop.main.run(mode: .default, before: Date().addingTimeInterval(0.02))
                    }
                    let settleDuration: TimeInterval = lockWindowUp ? 0.5 : 0.25
                    let settleEnd = Date().addingTimeInterval(settleDuration)
                    while Date() < settleEnd {
                        endingBlackout.enforce()
                        RunLoop.main.run(mode: .default, before: min(settleEnd, Date().addingTimeInterval(0.02)))
                    }
                }
            }
            if VirtualScreen.active {
                VirtualScreen.stop()   // returns once the real screens have their modes back
            }
            if DisplayModes.hasSaved {
                for _ in 1...4 {
                    if DisplayModes.restoreAll() { break }
                    RunLoop.main.run(mode: .default, before: Date().addingTimeInterval(0.2))
                }
            }
            wantedDisplay = CGMainDisplayID()
            publishDisplays(restored: true) // explicit ack the daemon waits for before locking
            if !ending { restartCapture() }
        } else if let w = v["w"] as? Int, let h = v["h"] as? Int, let s = v["scale"] as? Int,
                  (320...4096).contains(w), (200...4096).contains(h), (100...500).contains(s) {
            lastVirtualRequest = (w, h, s)
            changeVirtual((w, h, s), hz: virtualRefreshRate())
        }
    case DaemonToCapture.displayMode:
        let v = json()
        if let id = v["id"] as? Int, let w = v["w"] as? Int, let h = v["h"] as? Int, onlineDisplays().contains(where: { $0.id == UInt32(id) }) {
            if !DisplayModes.set(CGDirectDisplayID(id), width: w, height: h) { agentLog("display mode \(w)x\(h) is not available on display \(id)") }
        }
    case DaemonToCapture.keyframe:
        encodeQueue.async { scheduler.request(); keyframeWanted = true }
    case DaemonToCapture.excludePid:
        if let pid = json()["pid"] as? Int {
            excludePid = pid_t(pid)
            if capturing { Task { await capturer.refreshFilter(excludePid: excludePid, config: config) } }
        }
    case DaemonToCapture.input:
        if let e = parseInput(payload) {
            paced { $0.input(now: monotonicNow()) }
            if !files.intercepts(e, locked: Unlocker.isLocked()) {
                injector.handle(e)
                if case .button(_, _, _, button: 0, down: false, _) = e {
                    scheduleTapFocusProbe()
                }
            }
        } else { injector.noteMalformed() }
    case DaemonToCapture.unlock:
        var pw = payload
        Unlocker.unlock(password: &pw, injector: injector) { ok, reason, steps in
            sendJSON(CaptureToDaemon.unlockResult, ["ok": ok, "reason": reason, "unlock_steps": steps])
        }
    case DaemonToCapture.audio:
        if json()["on"] as? Bool == true {
            audioWanted = true
            audioRestartAttempts = 0
            startAudio()
        }
    case DaemonToCapture.clipboard:
        files.dropWaiting()
        ClipboardBridge.put(payload, locked: Unlocker.isLocked())
    case DaemonToCapture.clipboardImage:
        files.dropWaiting()
        ClipboardBridge.putImage(payload, locked: Unlocker.isLocked())
    case DaemonToCapture.fileOffer:
        files.take(offer: json(), locked: Unlocker.isLocked())
    case DaemonToCapture.fileData:
        files.data(payload)
    case DaemonToCapture.fileCancel:
        files.cancel(json())
    case DaemonToCapture.filesOn:
        filesOn = json()["on"] as? Bool == true
        if filesOn { finderMenu.start() }
    case DaemonToCapture.macFileRead:
        if filesOn { sender.read(json(), locked: Unlocker.isLocked()) }
    case DaemonToCapture.ping:
        _ = link.send(encodeFrame(CaptureToDaemon.pong))
    case DaemonToCapture.bye:
        shutdown("daemon asked to stop")
    default:
        break
    }
}

link.onFrame = { type, payload in DispatchQueue.main.async { handleFrame(type, payload) } }
link.onClose = { shutdown("daemon closed the connection") }
agentLog("starting")
// The daemon starts this process with the screen already covered. A sleeping display is not
// listed for capture at all ("no such display").
Unlocker.wakeDisplay()
DisplayModes.restoreLeftovers()
agentLog("leftovers checked, connecting")
VirtualScreen.logDisplays()
FileReceiver.removeAll()  // batches a crashed capture process left
LocalAudio.restoreAll()   // a capture process that died left the Mac silenced
guard link.connect(path: socketPath) else { agentLog("cannot connect to \(socketPath)"); exit(2) }
// Always silence the Mac's physical speakers during a remote session (even when remote audio is off);
// shutdown() and the guard restore the owner's previous mute/volume when the session ends.
if !LocalAudio.silenceDefaultOutput() {
    agentLog("the Mac's own output cannot be silenced: its sound may play locally")
}
audioListening = LocalAudio.onDefaultOutputChange(queue: .main) {
    if audioCapture != nil { silenceAndReport() } else { _ = LocalAudio.silenceDefaultOutput() }
}
link.startReading()

let os = ProcessInfo.processInfo.operatingSystemVersion
sendJSON(CaptureToDaemon.hello, [
    "pid": getpid(), "version": 1, "os": "\(os.majorVersion).\(os.minorVersion).\(os.patchVersion)",
    "screen_recording": CGPreflightScreenCaptureAccess(), "post_event": CGPreflightPostEventAccess(),
    "accessibility": AXIsProcessTrusted(),
    "video_protocol": [1, 2],
    "video_encoders": VideoToolboxEncoder.probeHardwareEncoders(),
])
publishDisplays()
injector.currentDisplay = wantedDisplay

CGDisplayRegisterReconfigurationCallback({ _, flags, _ in
    guard !flags.contains(.beginConfigurationFlag) else { return }
    DispatchQueue.main.async {
        displayCallbacks &+= 1
        guard !endingDisplays, virtualChange == nil else { return }
        if VirtualScreen.needsMirrorRepair {
            virtualChange = Task { @MainActor in
                let restored = await VirtualScreen.ensureMirroredAndMain()
                guard !Task.isCancelled else { return }
                virtualChange = nil
                if !restored { agentLog("virtual display: reconfiguration deferred") }
                refreshDisplayList()
            }
            return
        }
        refreshDisplayList()
    }
}, nil)

func refreshDisplayList() {
    let before = wantedDisplay
    publishDisplays()
    if before != wantedDisplay { restartCapture() }
    else if capturing { Task { await capturer.refreshFilter(excludePid: excludePid, config: config) } }
}

// The pointer's shape, for the controller to draw: read ten times a second, sent when it changes.
Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { _ in
    if let shape = CursorShape.changed(), !link.send(encodeFrame(CaptureToDaemon.cursor, shape)) { shutdown("connection lost") }
}

// Text and files copied on the Mac, for the controller: the change count is looked at
// twice a second.
Timer.scheduledTimer(withTimeInterval: 0.5, repeats: true) { _ in
    switch ClipboardBridge.poll(locked: Unlocker.isLocked(), files: filesOn) {
    case .files(let urls)?:
        sender.copied(urls)
    case .image(let png)?:
        sender.cleared()
        if !link.send(encodeFrame(CaptureToDaemon.clipboardImage, png)) { shutdown("connection lost") }
    case .text(let text)?:
        // Something other than files: files copied before can no longer be pasted.
        sender.cleared()
        if let text, !link.send(encodeFrame(CaptureToDaemon.clipboard, text)) { shutdown("connection lost") }
    case nil:
        break
    }
}

Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { _ in
    // A display change can hold the main queue for many seconds. What the daemon sent meanwhile
    // is still waiting to be handled, so that time is not the daemon's silence.
    let now = monotonicNow()
    if now - lastTick > 3 {
        agentLog("main queue was held for \(Int(now - lastTick)) s")
        lastDaemonContact = now
    }
    lastTick = now
    if now - lastDaemonContact > 10 { shutdown("no word from the daemon for 10 seconds"); return }
    watchLid()
    let locked = Unlocker.isLocked()
    files.tick(locked: locked)
    let seq = editingTapSeq
    if locked {
        sendStats(editing: false, tapSeq: seq)
        return
    }
    focusQueue.async {
        let editing = FinderFocus.isEditableFocused()
        DispatchQueue.main.async {
            sendStats(editing: editing, tapSeq: seq)
        }
    }
}
for sig in [SIGTERM, SIGINT, SIGHUP] {
    signal(sig, SIG_IGN)
    let s = DispatchSource.makeSignalSource(signal: sig, queue: .main)
    s.setEventHandler { shutdown("signal \(sig)") }
    s.resume()
    signalSources.append(s)
}
startIdleRefresh()
agentLog("capture started, waiting for config")
app.run()
