import Foundation
import VideoToolbox
import CoreImage
import ImageIO
import UniformTypeIdentifiers

// Stand-in for the daemon while testing calabi-capture (and optionally the guard).
//   capture-driver --capture-socket PATH [--guard-socket PATH] [--seconds N] [--out DIR]
//                  [--input-test] [--unlock]        (--unlock reads the password from CALABI_UNLOCK_PW)
// Prints one line per second and a summary; exit code 1 when a check failed.

func stamp() -> String { let f = DateFormatter(); f.dateFormat = "HH:mm:ss.SSS"; return f.string(from: Date()) }
func say(_ s: String) { print("[\(stamp())] \(s)"); fflush(stdout) }

var capturePath = "", guardPath = "", outDir = "/tmp", seconds = 10.0, inputTest = false, unlockTest = false, expectDeath = false
var argv = Array(CommandLine.arguments.dropFirst())
while !argv.isEmpty {
    switch argv.removeFirst() {
    case "--capture-socket": capturePath = argv.removeFirst()
    case "--guard-socket": guardPath = argv.removeFirst()
    case "--seconds": seconds = Double(argv.removeFirst()) ?? 10
    case "--out": outDir = argv.removeFirst()
    case "--input-test": inputTest = true
    case "--unlock": unlockTest = true
    case "--expect-capture-death": expectDeath = true
    default: print("bad argument"); exit(64)
    }
}
guard !capturePath.isEmpty else { print("--capture-socket required"); exit(64) }

func listenUnix(_ path: String) -> Int32 {
    unlink(path)
    let ls = socket(AF_UNIX, SOCK_STREAM, 0)
    var addr = sockaddr_un(); addr.sun_family = sa_family_t(AF_UNIX)
    let cap = MemoryLayout.size(ofValue: addr.sun_path)
    withUnsafeMutablePointer(to: &addr.sun_path) { p in p.withMemoryRebound(to: CChar.self, capacity: cap) { _ = strncpy($0, path, cap - 1) } }
    _ = withUnsafePointer(to: &addr) { p in p.withMemoryRebound(to: sockaddr.self, capacity: 1) { bind(ls, $0, socklen_t(MemoryLayout<sockaddr_un>.size)) } }
    chmod(path, 0o666); listen(ls, 1)
    return ls
}
func writeAll(_ fd: Int32, _ bytes: [UInt8]) {
    bytes.withUnsafeBytes { raw in
        var o = 0
        while o < raw.count { let n = write(fd, raw.baseAddress! + o, raw.count - o); if n <= 0 { return }; o += n }
    }
}

// Watchdog: never hang the test run.
Thread.detachNewThread { Thread.sleep(forTimeInterval: seconds + 45); say("WATCHDOG: test run took too long"); exit(3) }

var failures = 0
func check(_ ok: Bool, _ what: String) { if ok { say("PASS \(what)") } else { say("FAIL \(what)"); failures += 1 } }

// ---- guard side (optional): arm it, keep it alive, remember its pid ----
let stateLock = NSLock()
var guardPid: Int = 0
var guardFd: Int32 = -1
var guardArmed = false
var guardClosed = false
var guardFailed = false
if !guardPath.isEmpty {
    let gl = listenUnix(guardPath)
    say("waiting for the guard on \(guardPath)")
    Thread.detachNewThread {
        let fd = accept(gl, nil, nil); guardFd = fd
        var pending = Data(); var buf = [UInt8](repeating: 0, count: 4096)
        Thread.detachNewThread { while true { Thread.sleep(forTimeInterval: 1); if guardArmed { writeAll(fd, Array("ping\n".utf8)) } } }
        while true {
            let n = read(fd, &buf, buf.count)
            if n <= 0 { guardClosed = true; say("guard connection closed"); return }
            pending.append(buf, count: n)
            while let nl = pending.firstIndex(of: 0x0A) {
                let l = String(data: pending[pending.startIndex..<nl], encoding: .utf8) ?? ""
                pending.removeSubrange(pending.startIndex...nl)
                if l != "pong" { say("guard: \(l)") }
                if l.hasPrefix("fail") || l.hasPrefix("local-exit") { guardFailed = true }
                if l.hasPrefix("hello pid="), let p = Int(l.dropFirst("hello pid=".count)) {
                    stateLock.lock(); guardPid = p; stateLock.unlock()
                    writeAll(fd, Array("arm\n".utf8))
                }
                if l.hasPrefix("armed") { guardArmed = true }
            }
        }
    }
}

// ---- decoding ----
var formatDesc: CMVideoFormatDescription?
var decoder: VTDecompressionSession?
let ciContext = CIContext()
var decoded = 0, nonBlackSum = 0.0, nonBlackMin = 1.0, savedKey = false
var latencies: [Double] = []
let decodeLock = NSLock()

func nalUnits(_ d: [UInt8]) -> [[UInt8]] {
    var starts: [Int] = []
    var i = 0
    while i + 4 <= d.count { if d[i] == 0, d[i + 1] == 0, d[i + 2] == 0, d[i + 3] == 1 { starts.append(i); i += 4 } else { i += 1 } }
    return starts.enumerated().map { idx, s in Array(d[(s + 4)..<(idx + 1 < starts.count ? starts[idx + 1] : d.count)]) }
}

func nonBlackRatio(_ pb: CVPixelBuffer) -> Double {
    CVPixelBufferLockBaseAddress(pb, .readOnly); defer { CVPixelBufferUnlockBaseAddress(pb, .readOnly) }
    guard let base = CVPixelBufferGetBaseAddressOfPlane(pb, 0) else { return 0 }
    let w = CVPixelBufferGetWidthOfPlane(pb, 0), h = CVPixelBufferGetHeightOfPlane(pb, 0), stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0)
    var lit = 0, total = 0
    for y in Swift.stride(from: 0, to: h, by: 8) {
        for x in Swift.stride(from: 0, to: w, by: 8) {
            total += 1
            if base.load(fromByteOffset: y * stride + x, as: UInt8.self) > 28 { lit += 1 }  // video-range black is 16
        }
    }
    return total == 0 ? 0 : Double(lit) / Double(total)
}

func savePNG(_ pb: CVPixelBuffer, name: String) {
    let img = CIImage(cvPixelBuffer: pb)
    guard let cg = ciContext.createCGImage(img, from: img.extent),
          let dest = CGImageDestinationCreateWithURL(URL(fileURLWithPath: "\(outDir)/\(name)") as CFURL, UTType.png.identifier as CFString, 1, nil) else { return }
    CGImageDestinationAddImage(dest, cg, nil); CGImageDestinationFinalize(dest)
}

func handleVideo(_ p: [UInt8]) {
    guard p.count > 17 else { return }
    var pts: UInt64 = 0; for i in 8..<16 { pts = (pts << 8) | UInt64(p[i]) }
    let isKey = p[16] == 1
    let nals = nalUnits(Array(p[17...]))
    var sps: [UInt8]?, pps: [UInt8]?
    var avcc: [UInt8] = []
    for n in nals {
        switch n[0] & 0x1F {
        case 7: sps = n
        case 8: pps = n
        default:
            let l = UInt32(n.count); avcc += [UInt8(l >> 24), UInt8((l >> 16) & 255), UInt8((l >> 8) & 255), UInt8(l & 255)]; avcc += n
        }
    }
    if let s = sps, let pp = pps {
        decodeLock.lock(); defer { decodeLock.unlock() }
        var fd: CMVideoFormatDescription?
        s.withUnsafeBufferPointer { sb in
            pp.withUnsafeBufferPointer { pb in
                var ptrs = [sb.baseAddress!, pb.baseAddress!]; var sizes = [s.count, pp.count]
                CMVideoFormatDescriptionCreateFromH264ParameterSets(allocator: nil, parameterSetCount: 2, parameterSetPointers: &ptrs, parameterSetSizes: &sizes, nalUnitHeaderLength: 4, formatDescriptionOut: &fd)
            }
        }
        if let fd = fd, formatDesc == nil || !CMFormatDescriptionEqual(fd, otherFormatDescription: formatDesc!) {
            formatDesc = fd
            if let d = decoder { VTDecompressionSessionInvalidate(d) }
            var session: VTDecompressionSession?
            VTDecompressionSessionCreate(allocator: nil, formatDescription: fd, decoderSpecification: nil, imageBufferAttributes: nil, outputCallback: nil, decompressionSessionOut: &session)
            decoder = session
        }
    }
    decodeLock.lock(); let fdOpt = formatDesc, sessionOpt = decoder; decodeLock.unlock()
    guard let fd = fdOpt, let session = sessionOpt, !avcc.isEmpty else { return }
    var block: CMBlockBuffer?
    CMBlockBufferCreateWithMemoryBlock(allocator: nil, memoryBlock: nil, blockLength: avcc.count, blockAllocator: nil, customBlockSource: nil, offsetToData: 0, dataLength: avcc.count, flags: 0, blockBufferOut: &block)
    guard let bb = block else { return }
    CMBlockBufferAssureBlockMemory(bb)
    avcc.withUnsafeBytes { _ = CMBlockBufferReplaceDataBytes(with: $0.baseAddress!, blockBuffer: bb, offsetIntoDestination: 0, dataLength: avcc.count) }
    var sample: CMSampleBuffer?
    var timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: CMTime(value: Int64(pts), timescale: 1_000_000), decodeTimeStamp: .invalid)
    var size = avcc.count
    CMSampleBufferCreateReady(allocator: nil, dataBuffer: bb, formatDescription: fd, sampleCount: 1, sampleTimingEntryCount: 1, sampleTimingArray: &timing, sampleSizeEntryCount: 1, sampleSizeArray: &size, sampleBufferOut: &sample)
    guard let sb = sample else { return }
    VTDecompressionSessionDecodeFrame(session, sampleBuffer: sb, flags: [], infoFlagsOut: nil) { status, _, image, _, _ in
        guard status == noErr, let image = image else { return }
        let now = CMTimeGetSeconds(CMClockGetTime(CMClockGetHostTimeClock()))
        let lat = (now * 1_000_000 - Double(pts)) / 1000
        let nb = nonBlackRatio(image)
        decodeLock.lock()
        decoded += 1; nonBlackSum += nb; nonBlackMin = min(nonBlackMin, nb); latencies.append(lat)
        let first = !savedKey && isKey; if first { savedKey = true }
        decodeLock.unlock()
        if first {
            savePNG(image, name: "first-keyframe.png")
            say("decoded first key frame \(CVPixelBufferGetWidth(image))x\(CVPixelBufferGetHeight(image)) non-black \(Int(nb * 100))% -> \(outDir)/first-keyframe.png")
        }
    }
}

// ---- capture side ----
let cl = listenUnix(capturePath)
say("waiting for the capture process on \(capturePath)")
let cfd = accept(cl, nil, nil)
say("capture process connected")
var framesIn = 0, bytesIn = 0
var lastStats: [String: Any] = [:]
var displays: [[String: Any]] = []
var unlockResult: [String: Any]?
var lastError = ""
let started = Date()

func sendJSON(_ type: UInt8, _ o: [String: Any]) { writeAll(cfd, encodeJSONFrame(type, o)) }
func be(_ v: UInt64, _ n: Int) -> [UInt8] { (0..<n).map { UInt8((v >> UInt64(8 * (n - 1 - $0))) & 0xFF) } }

Thread.detachNewThread {
    var dec = FrameDecoder(); var buf = [UInt8](repeating: 0, count: 256 * 1024)
    while true {
        let n = read(cfd, &buf, buf.count)
        if n <= 0 {
            say("capture connection closed")
            if expectDeath {
                // The capture process died: the guard must stay armed and keep the screen covered.
                Thread.sleep(forTimeInterval: 5)
                check(guardFd >= 0 && guardArmed && !guardClosed && !guardFailed, "guard stays armed 5 s after the capture process was killed")
                if guardFd >= 0 { writeAll(guardFd, Array("disarm\n".utf8)); Thread.sleep(forTimeInterval: 0.7) }
                say(failures == 0 ? "ALL CHECKS PASSED" : "\(failures) CHECK(S) FAILED")
                exit(failures == 0 ? 0 : 1)
            }
            exit(failures == 0 ? 0 : 1)
        }
        dec.append(Array(buf[0..<n]))
        while let f = dec.next() {
            let json = (try? JSONSerialization.jsonObject(with: Data(f.payload))) as? [String: Any] ?? [:]
            switch f.type {
            case CaptureToDaemon.hello:
                say("hello \(json)")
                stateLock.lock(); let gp = guardPid; stateLock.unlock()
                if gp != 0 { sendJSON(DaemonToCapture.excludePid, ["pid": gp]); say("told the capture process to exclude pid \(gp)") }
                sendJSON(DaemonToCapture.config, ["fps": 30, "bitrate": 6_000_000, "max_edge": 2560])
            case CaptureToDaemon.displays: displays = (json["displays"] as? [[String: Any]]) ?? []; say("displays \(displays)")
            case CaptureToDaemon.video: framesIn += 1; bytesIn += f.payload.count; handleVideo(f.payload)
            case CaptureToDaemon.stats: lastStats = json
            case CaptureToDaemon.unlockResult: unlockResult = json; say("unlock result \(json)")
            case CaptureToDaemon.error:
                let c = json["code"] as? String ?? ""
                if c != lastError { say("capture error \(json)"); lastError = c }
            default: break
            }
        }
    }
}

// The real daemon pings every 2 seconds; the capture process leaves after 10 seconds of silence.
Thread.detachNewThread { while true { Thread.sleep(forTimeInterval: 2); writeAll(cfd, encodeFrame(DaemonToCapture.ping)) } }

func waitUntil(_ timeout: Double, _ cond: () -> Bool) -> Bool {
    let end = Date().addingTimeInterval(timeout)
    while Date() < end { if cond() { return true }; Thread.sleep(forTimeInterval: 0.05) }
    return cond()
}
func num(_ k: String) -> Double { (lastStats[k] as? Double) ?? Double((lastStats[k] as? Int) ?? 0) }

_ = waitUntil(15) { framesIn > 0 }
check(framesIn > 0, "video frames arrive")

// Input checks run while video flows.
if inputTest {
    Thread.sleep(forTimeInterval: 1.5)
    if let d = displays.first(where: { ($0["main"] as? Bool) == true }) ?? displays.first, let id = d["id"] as? Int {
        let x0 = d["x"] as? Double ?? 0, y0 = d["y"] as? Double ?? 0, w = d["w"] as? Double ?? 0, h = d["h"] as? Double ?? 0
        func move(_ nx: UInt16, _ ny: UInt16) { writeAll(cfd, encodeFrame(DaemonToCapture.input, [1] + be(UInt64(id), 4) + be(UInt64(nx), 2) + be(UInt64(ny), 2))) }
        for (nx, ny) in [(UInt16(32768), UInt16(32768)), (16384, 16384), (49152, 8192)] {
            move(nx, ny)
            let ex = x0 + Double(nx) / 65535 * (w - 1), ey = y0 + Double(ny) / 65535 * (h - 1)
            _ = waitUntil(2.5) { abs(num("pointer_x") - ex) < 2 && abs(num("pointer_y") - ey) < 2 }
            check(abs(num("pointer_x") - ex) < 2 && abs(num("pointer_y") - ey) < 2, "pointer reaches (\(Int(ex)),\(Int(ey))), reported (\(Int(num("pointer_x"))),\(Int(num("pointer_y"))))")
        }
        let before = num("input")
        writeAll(cfd, encodeFrame(DaemonToCapture.input, [3] + be(0, 4) + be(UInt64(UInt32(bitPattern: -1)), 4) + [0]))  // scroll one line
        writeAll(cfd, encodeFrame(DaemonToCapture.input, [4] + be(56, 2) + [1] + be(0x20000, 8)))  // shift down
        writeAll(cfd, encodeFrame(DaemonToCapture.input, [4] + be(56, 2) + [0] + be(0, 8)))        // shift up
        _ = waitUntil(2.5) { num("input") >= before + 3 }
        check(num("input") >= before + 3, "scroll and key events counted (\(Int(num("input") - before)) of 3)")
        let mal = num("malformed")
        writeAll(cfd, encodeFrame(DaemonToCapture.input, [9, 1, 2, 3])); writeAll(cfd, encodeFrame(DaemonToCapture.input, [1, 0]))
        _ = waitUntil(2.5) { num("malformed") >= mal + 2 }
        check(num("malformed") >= mal + 2, "malformed input counted and ignored")
        let dropBefore = num("input_dropped")
        for i in 0..<3000 { move(UInt16(20000 + i % 100), 30000) }
        _ = waitUntil(3) { num("input_dropped") > dropBefore }
        check(num("input_dropped") > dropBefore, "a burst of 3000 moves is rate limited (dropped \(Int(num("input_dropped") - dropBefore)))")
    } else { check(false, "display list received") }
}

if unlockTest {
    guard let pw = ProcessInfo.processInfo.environment["CALABI_UNLOCK_PW"], !pw.isEmpty else { check(false, "CALABI_UNLOCK_PW set"); exit(1) }
    _ = waitUntil(30) { num("locked") == 1 }
    check(num("locked") == 1, "session is locked before the unlock request")
    Thread.sleep(forTimeInterval: 1)
    say("sending unlock")
    writeAll(cfd, encodeFrame(DaemonToCapture.unlock, Array(pw.utf8)))
    _ = waitUntil(15) { unlockResult != nil }
    check((unlockResult?["ok"] as? Bool) == true, "unlock result \(unlockResult ?? [:])")
    _ = waitUntil(3) { num("locked") == 0 }
    check(num("locked") == 0, "session is unlocked afterwards")
}

// A key frame requested while the picture is still must still be answered.
do {
    Thread.sleep(forTimeInterval: 3)  // let the screen go idle
    let before = framesIn
    sendJSON(DaemonToCapture.keyframe, [:])
    let got = waitUntil(3) { framesIn > before }
    check(got, "a key frame is delivered on request while the screen is idle")
}

// Steady state measurement.
let measureStart = Date(); let f0 = framesIn, b0 = bytesIn
while Date().timeIntervalSince(started) < seconds {
    Thread.sleep(forTimeInterval: 1)
    decodeLock.lock(); let l = latencies.suffix(30); decodeLock.unlock()
    say("frames \(framesIn) decoded \(decoded) bytes \(bytesIn) lat \(l.isEmpty ? 0 : Int(l.reduce(0, +) / Double(l.count))) ms capturing \(lastStats["capturing"] ?? "?")")
}
let dt = max(Date().timeIntervalSince(measureStart), 0.001)
decodeLock.lock()
let sorted = latencies.sorted()
let avgNB = decoded > 0 ? nonBlackSum / Double(decoded) : 0
let p95 = sorted.isEmpty ? 0 : sorted[min(sorted.count - 1, Int(Double(sorted.count) * 0.95))]
decodeLock.unlock()
say(String(format: "SUMMARY %.0f fps, %.1f Mbps, decoded %d of %d, latency avg %.0f ms p95 %.0f ms max %.0f ms, non-black avg %.1f%% min %.1f%%, key frames %d, encoder drops %d",
           Double(framesIn - f0) / dt, Double(bytesIn - b0) * 8 / dt / 1e6, decoded, framesIn,
           sorted.isEmpty ? 0 : sorted.reduce(0, +) / Double(sorted.count), p95, sorted.last ?? 0, avgNB * 100, nonBlackMin * 100, Int(num("key_frames")), Int(num("dropped"))))
check(decoded > 0 && decoded >= framesIn - 3, "every frame decodes")
check(avgNB > 0.3, "decoded picture is not black (\(Int(avgNB * 100))%)")
if guardFd >= 0 { writeAll(guardFd, Array("disarm\n".utf8)); Thread.sleep(forTimeInterval: 0.5) }
sendJSON(DaemonToCapture.bye, [:])
Thread.sleep(forTimeInterval: 0.5)
say(failures == 0 ? "ALL CHECKS PASSED" : "\(failures) CHECK(S) FAILED")
exit(failures == 0 ? 0 : 1)
