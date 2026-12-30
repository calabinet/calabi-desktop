import Foundation

// Pure decisions of the capture process: input parsing, coordinate mapping, held-input
// tracking, rate limiting, keyframe scheduling, sizing. No system frameworks.

/// Seconds until a capture that did not start is tried again. Right after a login macOS has refused
/// one although the permission was there, and allowed the next (-3801, real Mac, 2026-12-26).
func captureRetryDelay(failures: Int) -> Double { failures == 0 ? 0.3 : 2 }

/// With the lid shut on battery the built-in screen stays listed but asleep, and nothing wakes it (on power
/// macOS drops it from the list and all works). Then macOS takes a password at the lock screen without checking
/// it, shows nothing, and does not give back a virtual display made then (real Mac, 2026-12-26).
func lidKeepsScreensDark(lidShut: Bool, realScreensAwake: [Bool], virtualInUse: Bool) -> Bool {
    lidShut && !virtualInUse && !realScreensAwake.contains(true)
}

/// An error without the system's text, which is in the language of the Mac: logs are English.
func errorName(_ error: Error) -> String {
    let e = error as NSError
    return "\(e.domain) \(e.code)"
}

struct DisplayInfo: Equatable {
    var id: UInt32
    var x: Double, y: Double          // global origin in points (top-left based)
    var width: Double, height: Double // size in points
    var scale: Double                 // pixels per point
    var isMain: Bool
}

enum InputEvent: Equatable {
    case move(display: UInt32, x: UInt16, y: UInt16)
    case button(display: UInt32, x: UInt16, y: UInt16, button: UInt8, down: Bool, clicks: UInt8)
    case scroll(dx: Int32, dy: Int32, pixels: Bool)
    case key(code: UInt16, down: Bool, flags: UInt64)
    case text(String)
}

private func be32(_ b: [UInt8], _ i: Int) -> UInt32 {
    (UInt32(b[i]) << 24) | (UInt32(b[i + 1]) << 16) | (UInt32(b[i + 2]) << 8) | UInt32(b[i + 3])
}
private func be16(_ b: [UInt8], _ i: Int) -> UInt16 { (UInt16(b[i]) << 8) | UInt16(b[i + 1]) }
private func be64(_ b: [UInt8], _ i: Int) -> UInt64 { (UInt64(be32(b, i)) << 32) | UInt64(be32(b, i + 4)) }

/// Input payloads (all big endian); coordinates are normalised to 0...65535 across the display:
///   1 move    : u32 display, u16 x, u16 y
///   2 button  : u32 display, u16 x, u16 y, u8 button (0 left, 1 right, 2 other), u8 down, u8 clicks
///   3 scroll  : i32 dx, i32 dy, u8 unit (0 lines, 1 pixels)
///   4 key     : u16 key code, u8 down, u64 modifier flags
///   5 text    : UTF-8
/// Anything malformed returns nil and is dropped.
func parseInput(_ p: [UInt8]) -> InputEvent? {
    guard let kind = p.first else { return nil }
    switch kind {
    case 1:
        guard p.count == 9 else { return nil }
        return .move(display: be32(p, 1), x: be16(p, 5), y: be16(p, 7))
    case 2:
        guard p.count == 12, p[9] <= 2, p[10] <= 1, p[11] >= 1, p[11] <= 3 else { return nil }
        return .button(display: be32(p, 1), x: be16(p, 5), y: be16(p, 7), button: p[9], down: p[10] == 1, clicks: p[11])
    case 3:
        guard p.count == 10, p[9] <= 1 else { return nil }
        return .scroll(dx: Int32(bitPattern: be32(p, 1)), dy: Int32(bitPattern: be32(p, 5)), pixels: p[9] == 1)
    case 4:
        guard p.count == 12, p[3] <= 1 else { return nil }
        return .key(code: be16(p, 1), down: p[3] == 1, flags: be64(p, 4))
    case 5:
        guard p.count > 1, p.count <= 4097, let s = String(bytes: p[1...], encoding: .utf8) else { return nil }
        return .text(s)
    default:
        return nil
    }
}

struct CoordinateMapper {
    var displays: [DisplayInfo] = []

    /// Global point for a normalised position on a display, nil if the display is unknown.
    func point(display: UInt32, x: UInt16, y: UInt16) -> (x: Double, y: Double)? {
        guard let d = displays.first(where: { $0.id == display }) else { return nil }
        // The last pixel row and column are inside the display.
        let px = d.x + (Double(x) / 65535.0) * max(d.width - 1, 0)
        let py = d.y + (Double(y) / 65535.0) * max(d.height - 1, 0)
        return (px, py)
    }
}

/// Keys and mouse buttons the remote side is holding, so a lost connection can release them all.
struct HeldInputs {
    private(set) var keys: Set<UInt16> = []
    private(set) var buttons: Set<UInt8> = []
    private(set) var lastPoint: (display: UInt32, x: UInt16, y: UInt16)?

    mutating func apply(_ e: InputEvent) {
        switch e {
        case let .key(code, down, _): if down { keys.insert(code) } else { keys.remove(code) }
        case let .button(display, x, y, button, down, _):
            lastPoint = (display, x, y)
            if down { buttons.insert(button) } else { buttons.remove(button) }
        case let .move(display, x, y): lastPoint = (display, x, y)
        default: break
        }
    }

    /// Events that undo everything still held.
    func releaseAll() -> [InputEvent] {
        var out: [InputEvent] = keys.sorted().map { .key(code: $0, down: false, flags: 0) }
        if let p = lastPoint {
            out += buttons.sorted().map { .button(display: p.display, x: p.x, y: p.y, button: $0, down: false, clicks: 1) }
        }
        return out
    }
}

/// Token bucket: `perSecond` events on average, bursts up to `burst`.
struct RateLimiter {
    let perSecond: Double, burst: Double
    private var tokens: Double
    private var last: TimeInterval?
    init(perSecond: Double, burst: Double) { self.perSecond = perSecond; self.burst = burst; tokens = burst }

    mutating func allow(now: TimeInterval) -> Bool {
        if let l = last { tokens = min(burst, tokens + (now - l) * perSecond) }
        last = now
        guard tokens >= 1 else { return false }
        tokens -= 1
        return true
    }
}

struct KeyframeScheduler {
    var interval: TimeInterval
    private var lastKey: TimeInterval?
    private var requested = false
    init(interval: TimeInterval) { self.interval = interval }

    mutating func request() { requested = true }
    /// True when the next encoded frame must be a key frame; records it as sent.
    mutating func shouldForce(now: TimeInterval) -> Bool {
        if let l = lastKey, !requested, now - l < interval { return false }
        requested = false
        lastKey = now
        return true
    }
}

/// When a picture is worth encoding. A screen that hardly changes (a blinking cursor) goes down to
/// one picture a second, judged by the size of what the encoder puts out; one that does not change
/// sends nothing. Only a new starting point (key frame, new encoder, higher bitrate) is encoded
/// again for a moment, because one picture alone does not hold all the detail.
struct PicturePacer {
    static let smallBytes = 3000, smallRun = 12
    static let inputHold = 1.0, quietInterval = 1.0
    static let sharpenFor = 1.0, sharpenInterval = 1.0 / 30

    private var smallFrames = 0
    private var lastInput = -Double.infinity
    private var lastEncode = -Double.infinity
    private var sharpenUntil = -Double.infinity
    /// The screen changed and that picture was held back.
    private var pending = false

    mutating func input(now: TimeInterval) { lastInput = now; smallFrames = 0 }

    mutating func output(bytes: Int, isKey: Bool) {
        if isKey { return }
        smallFrames = bytes < Self.smallBytes ? min(100, smallFrames + 1) : 0
    }

    func quiet(now: TimeInterval) -> Bool { smallFrames >= Self.smallRun && now - lastInput > Self.inputHold }

    /// A changed picture: true when it goes out now. One held back is sent by `repeatDue` later.
    mutating func changed(now: TimeInterval) -> Bool {
        pending = quiet(now: now) && now - lastEncode < Self.quietInterval
        return !pending
    }

    mutating func encoded(now: TimeInterval) { lastEncode = now; pending = false }

    /// Small frames from before must not hold the new starting point back.
    mutating func sharpen(now: TimeInterval) { smallFrames = 0; sharpenUntil = now + Self.sharpenFor }

    /// Stops early once nothing is left to add.
    func sharpening(now: TimeInterval) -> Bool { now < sharpenUntil && smallFrames < Self.smallRun }

    /// With no new picture from the screen: whether the last one is to be encoded (again).
    func repeatDue(now: TimeInterval) -> Bool {
        if pending { return !quiet(now: now) || now - lastEncode >= Self.quietInterval }
        // Half a step of slack, so that a timer a little early does not skip a turn.
        return sharpening(now: now) && now - lastEncode >= Self.sharpenInterval / 2
    }
}

/// Largest size with the same aspect ratio whose long edge is at most `maxEdge`; both sides even.
func fitSize(width: Int, height: Int, maxEdge: Int) -> (width: Int, height: Int) {
    guard width > 0, height > 0 else { return (2, 2) }
    var w = Double(width), h = Double(height)
    let long = max(w, h)
    if long > Double(maxEdge) { let f = Double(maxEdge) / long; w *= f; h *= f }
    func even(_ v: Double) -> Int { max(2, (Int(v) / 2) * 2) }
    return (even(w), even(h))
}

struct CaptureConfig: Equatable {
    var fps = 60
    var bitrate = 6_000_000
    var maxEdge = 2560
    var keyframeSeconds = 10.0

    /// Out-of-range values fall back to the defaults, so a bad config cannot stall the stream.
    static func parse(_ json: [String: Any]) -> CaptureConfig {
        var c = CaptureConfig()
        if let v = json["fps"] as? Int, (1...120).contains(v) { c.fps = v }
        if let v = json["bitrate"] as? Int, (200_000...50_000_000).contains(v) { c.bitrate = v }
        if let v = json["max_edge"] as? Int, (320...7680).contains(v) { c.maxEdge = v }
        if let v = json["keyframe_seconds"] as? Double, (0.5...300).contains(v) { c.keyframeSeconds = v }
        return c
    }
}

/// Which clipboard changes cross the session. The capture process looks at
/// the pasteboard's change count twice a second; only the Mac's own new text goes to the controller,
/// never what the controller just put there, and nothing while the screen is locked.
struct ClipboardSync {
    static let limit = 1 << 20         // bytes of UTF-8, the same as the daemon's ClipboardLimit
    static let imageLimit = 8 << 20    // bytes of PNG, the same as the daemon's ClipboardImageLimit
    private var seen: Int?             // the change count last looked at; nil before the first look
    private var lastText: [UInt8]?     // the text last sent or received, so the same text does not bounce back
    private var lastImageHash: UInt64? // FNV-1a hash of the PNG last sent or received

    static func isValidPNG(_ bytes: [UInt8]) -> Bool {
        bytes.count >= 24 &&
        bytes[0] == 0x89 && bytes[1] == 0x50 && bytes[2] == 0x4E && bytes[3] == 0x47 &&
        bytes[4] == 0x0D && bytes[5] == 0x0A && bytes[6] == 0x1A && bytes[7] == 0x0A
    }

    static func fnv1a64(_ bytes: [UInt8]) -> UInt64 {
        var h: UInt64 = 14695981039346656037
        for b in bytes {
            h ^= UInt64(b)
            h &*= 1099511628211
        }
        return h
    }

    /// True when the pasteboard changed since the last look and the change is not the controller's
    /// own text. Only copies made during the session go: the first look (the first one unlocked) just
    /// notes where the pasteboard is, because at the start the controller's clipboard goes to the Mac.
    mutating func changed(count: Int, locked: Bool) -> Bool {
        guard !locked, count != seen else { return false }
        defer { seen = count }
        return seen != nil
    }

    /// The text to send, or nil when it is too large or is what the other side already has.
    mutating func outgoing(_ text: [UInt8]) -> [UInt8]? {
        guard !text.isEmpty, text.count <= ClipboardSync.limit, text != lastText else { return nil }
        lastText = text
        lastImageHash = nil
        return text
    }

    /// Whether the controller's text should be put on the pasteboard (not while locked, not twice).
    mutating func incoming(_ text: [UInt8], locked: Bool) -> Bool {
        guard !locked, !text.isEmpty, text.count <= ClipboardSync.limit, text != lastText else { return false }
        lastText = text
        lastImageHash = nil
        return true
    }

    /// The PNG image to send, or nil when invalid, too large, or identical to what the other side already has.
    mutating func outgoingImage(_ png: [UInt8]) -> [UInt8]? {
        guard png.count <= ClipboardSync.imageLimit, Self.isValidPNG(png) else { return nil }
        let h = Self.fnv1a64(png)
        guard h != lastImageHash else { return nil }
        lastImageHash = h
        lastText = nil
        return png
    }

    /// Whether the controller's PNG image should be put on the pasteboard.
    mutating func incomingImage(_ png: [UInt8], locked: Bool) -> Bool {
        guard !locked, png.count <= ClipboardSync.imageLimit, Self.isValidPNG(png) else { return false }
        let h = Self.fnv1a64(png)
        guard h != lastImageHash else { return false }
        lastImageHash = h
        lastText = nil
        return true
    }

    /// Notes the change count right after writing the controller's text/image, so that change is not sent back.
    mutating func wrote(count: Int) { seen = count }

    /// Files went instead of text/image: the same content copied again afterwards must go again.
    mutating func forgetText() { lastText = nil; lastImageHash = nil }
}

/// Clipboard content that password managers and similar apps mark as not to be shared
/// (nspasteboard.org) stays on the Mac.
func clipboardKeptLocal(types: [String]) -> Bool {
    let marks: Set<String> = ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType", "org.nspasteboard.AutoGeneratedType"]
    return types.contains(where: marks.contains)
}

// MARK: - Files copied on the controller, pasted on the Mac

enum FileLimits {
    static let files = 32
    static let total: Int64 = 100 << 20          // per offer, the same as remote Windows
    static let chunk = 64 << 10                  // the most one TypeFileData carries
    static let window = 8                        // reads in flight at once
    static let keepBytes: Int64 = 256 << 20      // received batches kept on the Mac in all
    static let keepBatches = 64
}

/// A name the Mac can create in its own folder: no path separators, no control characters, not
/// "." or "..", at most 255 bytes of UTF-8. Nil when nothing usable is left.
func safeFileName(_ raw: String) -> String? {
    var name = String(String.UnicodeScalarView(raw.unicodeScalars.map { s -> Unicode.Scalar in
        s == "/" || s == ":" || s == "\\" ? "_" : s
    }.filter { !CharacterSet.controlCharacters.contains($0) }))
    name = name.trimmingCharacters(in: .whitespaces)
    if name == "." || name == ".." || name.isEmpty { return nil }
    while name.utf8.count > 255 { name.removeLast() }
    return name
}

/// The names with later duplicates renamed "a 2.txt", "a 3.txt" (case-insensitively, like the
/// usual Mac volume).
func uniqueFileNames(_ names: [String]) -> [String] {
    var taken = Set<String>()
    return names.map { name in
        let ext = (name as NSString).pathExtension
        let stem = ext.isEmpty ? name : String(name.dropLast(ext.count + 1))
        var candidate = name
        var n = 2
        while taken.contains(candidate.lowercased()) {
            candidate = ext.isEmpty ? "\(stem) \(n)" : "\(stem) \(n).\(ext)"
            n += 1
        }
        taken.insert(candidate.lowercased())
        return candidate
    }
}

struct FileOffer: Equatable {
    enum Mode: String, Equatable {
        case clipboard
        case download
        case pasteImage = "paste_image"
    }
    struct Entry: Equatable { var name: String; var size: Int64 }
    var id: String
    var files: [Entry]
    var mode: Mode = .clipboard
    var total: Int64 { files.reduce(0) { $0 + $1.size } }

    /// The controller's offer, or nil when it breaks a rule: 1–32 files, each name usable, 100 MiB in all.
    static func parse(_ json: [String: Any]) -> FileOffer? {
        guard let id = json["offer"] as? String, (1...64).contains(id.count),
              id.unicodeScalars.allSatisfy({ CharacterSet.alphanumerics.contains($0) && $0.isASCII }),
              let list = json["files"] as? [[String: Any]], (1...FileLimits.files).contains(list.count) else { return nil }
        var names: [String] = []
        var sizes: [Int64] = []
        for item in list {
            guard let raw = item["name"] as? String, let name = safeFileName(raw),
                  let size = (item["size"] as? NSNumber)?.int64Value, size >= 0, size <= FileLimits.total else { return nil }
            names.append(name)
            sizes.append(size)
        }
        let mode = (json["mode"] as? String).flatMap(Mode.init(rawValue:)) ?? .clipboard
        let offer = FileOffer(id: id, files: zip(uniqueFileNames(names), sizes).map { Entry(name: $0, size: $1) }, mode: mode)
        return offer.total <= FileLimits.total ? offer : nil
    }
}

/// Which parts of an offer to ask for next, a window of reads at a time, and what has arrived.
struct FileReadPlan {
    struct Read: Equatable { var seq: UInt32; var index: Int; var offset: Int64; var count: Int }
    let sizes: [Int64]
    private(set) var file = 0
    private(set) var offset: Int64 = 0
    private(set) var pending: [UInt32: Read] = [:]
    private(set) var received: Int64 = 0
    private var nextSeq: UInt32 = 1
    var total: Int64 { sizes.reduce(0, +) }
    var complete: Bool { received == total && pending.isEmpty && file >= sizes.count }

    init(sizes: [Int64]) { self.sizes = sizes; skipEmpty() }

    private mutating func skipEmpty() {
        while file < sizes.count && offset >= sizes[file] { file += 1; offset = 0 }
    }

    /// The reads to send now, keeping at most `FileLimits.window` in flight.
    mutating func next() -> [Read] {
        var out: [Read] = []
        while pending.count < FileLimits.window && file < sizes.count {
            let count = Int(min(Int64(FileLimits.chunk), sizes[file] - offset))
            let r = Read(seq: nextSeq, index: file, offset: offset, count: count)
            nextSeq &+= 1
            pending[r.seq] = r
            out.append(r)
            offset += Int64(count)
            skipEmpty()
        }
        return out
    }

    /// The read an answer belongs to, when it is one still waited for and carries exactly what was asked.
    mutating func take(seq: UInt32, count: Int) -> Read? {
        guard let r = pending[seq], r.count == count else { return nil }
        pending[seq] = nil
        received += Int64(count)
        return r
    }
}

/// ⌘V as the controller sends it: the V key (ANSI keycode 9) with Command and without Control or Option.
func isPasteKey(_ e: InputEvent) -> (down: Bool, paste: Bool)? {
    guard case let .key(code, down, flags) = e, code == 9 else { return nil }
    let command: UInt64 = 0x100000, control: UInt64 = 0x40000, option: UInt64 = 0x80000
    return (down, flags & command != 0 && flags & (control | option) == 0)
}

/// What to do with a key from the controller while files may be waiting to be pasted.
enum PasteDecision: Equatable { case pass, hold, swallow }
struct PasteGate {
    private var swallowUp = false
    /// `waiting`: an offer has not been received yet; `busy`: it is being received now.
    mutating func decide(_ e: InputEvent, waiting: Bool, busy: Bool, locked: Bool) -> PasteDecision {
        guard let key = isPasteKey(e) else { return .pass }
        if !key.down {
            if swallowUp { swallowUp = false; return .swallow }
            return .pass
        }
        guard key.paste, !locked, waiting || busy else { return .pass }
        swallowUp = true
        return busy ? .swallow : .hold
    }
}

/// Which received batches to delete so that keeping one more of `adding` bytes stays within the
/// limits: oldest first. Nil when even with all of them gone it does not fit.
func batchesToDrop(kept: [Int64], adding: Int64) -> Int? {
    guard adding <= FileLimits.keepBytes else { return nil }
    var bytes = kept.reduce(0, +) + adding
    var count = kept.count + 1
    var drop = 0
    while bytes > FileLimits.keepBytes || count > FileLimits.keepBatches {
        bytes -= kept[drop]; count -= 1; drop += 1
    }
    return drop
}

/// How a received batch ended, as the progress window shows it.
enum ReceiveOutcome: Equatable { case receiving, done, cancelled, failed(String) }
/// What the progress window says about one file; the same states as the mesh copy window
/// (rdp-p0/macos_mesh_progress.h).
enum ReceiveItemState: Equatable { case waiting, transferring, received, completed, cancelled, failed, incomplete, notTransferred }

/// Per-file progress of the batch being received, for the progress window.
struct ReceiveProgress {
    let names: [String]
    let sizes: [Int64]
    private(set) var done: [Int64]
    private(set) var touched: Set<Int> = []
    private(set) var outcome: ReceiveOutcome = .receiving

    init(names: [String], sizes: [Int64]) {
        self.names = names; self.sizes = sizes; done = Array(repeating: 0, count: sizes.count)
    }

    mutating func add(index: Int, bytes: Int64) {
        guard outcome == .receiving, sizes.indices.contains(index) else { return }
        touched.insert(index)
        done[index] = min(sizes[index], done[index] + bytes)
    }

    /// The first ending sticks: a cancel after the files are in does not undo that.
    mutating func end(_ o: ReceiveOutcome) {
        guard outcome == .receiving, o != .receiving else { return }
        outcome = o
        if o == .done { for i in sizes.indices { touched.insert(i); done[i] = sizes[i] } }
    }

    var finished: Bool { outcome != .receiving }
    var total: Int64 { sizes.reduce(0, +) }
    var sum: Int64 { min(done.reduce(0, +), total) }
    var percent: Int { total > 0 ? Int(100 * sum / total) : (outcome == .done ? 100 : 0) }
    /// The file being received, or where it stopped.
    var current: Int { sizes.indices.first { !(touched.contains($0) && done[$0] == sizes[$0]) } ?? max(0, sizes.count - 1) }
    var completed: Int { sizes.indices.filter { isComplete($0) && !(stoppedHere($0)) }.count }

    private func isComplete(_ i: Int) -> Bool { touched.contains(i) && done[i] == sizes[i] }
    private func stoppedHere(_ i: Int) -> Bool {
        switch outcome { case .cancelled, .failed: return i == current && !isComplete(i); default: return false }
    }

    func state(_ i: Int) -> ReceiveItemState {
        if stoppedHere(i) { return outcome == .cancelled ? .cancelled : .failed }
        if isComplete(i) { return outcome == .done ? .completed : .received }
        switch outcome {
        case .cancelled: return .cancelled
        case .failed: return touched.contains(i) ? .incomplete : .notTransferred
        default: return touched.contains(i) ? .transferring : .waiting
        }
    }

    /// "x / y · n%" for one file, without the units (the window formats bytes).
    func percent(of i: Int) -> Int {
        sizes[i] > 0 ? Int(100 * done[i] / sizes[i]) : (isComplete(i) ? 100 : 0)
    }
}

/// The language of the progress window: the Calabi desktop app's own setting when it saved one,
/// else the Mac's preferred languages, else English. One of the codes of rdp-p0/rdp_locale.h.
let progressLocales = ["en", "zh-CN", "zh-TW", "ja", "ko", "de", "fr", "es", "it", "pt"]
func progressLocaleCode(saved: String?, preferred: [String]) -> String {
    if let s = saved?.trimmingCharacters(in: .whitespacesAndNewlines), progressLocales.contains(s) { return s }
    for p in preferred {
        let l = p.lowercased()
        if l.hasPrefix("zh") {
            return l.contains("hant") || l.hasSuffix("-tw") || l.hasSuffix("-hk") || l.hasSuffix("-mo") ? "zh-TW" : "zh-CN"
        }
        let base = String(l.prefix { $0 != "-" && $0 != "_" })
        if progressLocales.contains(base) { return base }
    }
    return "en"
}

// MARK: - Files copied on the Mac, pasted on the controller

/// A file Finder put on the pasteboard, as looked up on disk (a symbolic link is followed).
struct LocalFileInfo: Equatable { var name: String; var size: Int64; var isFile: Bool }

/// Why files copied on the Mac cannot go to the controller.
enum MacOfferRefusal: String { case folder, tooMany = "too_many", tooLarge = "too_large", unreadable }

/// Nil when the copied items can be offered: 1–32 ordinary files, 100 MiB in all. A folder anywhere
/// refuses the whole copy (remote Windows does the same), as does an item that cannot be looked up.
func checkMacOffer(_ files: [LocalFileInfo?]) -> MacOfferRefusal? {
    if files.contains(where: { $0 != nil && !$0!.isFile }) { return .folder }
    if files.count > FileLimits.files { return .tooMany }
    if files.isEmpty || files.contains(where: { $0 == nil }) { return .unreadable }
    return files.reduce(Int64(0)) { $0 + $1!.size } > FileLimits.total ? .tooLarge : nil
}

/// The controller's read of a file offered from the Mac.
struct MacFileRead: Equatable {
    var offer: String, seq: UInt32, index: Int, offset: Int64, count: Int
    static func parse(_ json: [String: Any]) -> MacFileRead? {
        guard let offer = json["offer"] as? String, let seq = (json["seq"] as? NSNumber)?.uint32Value,
              let index = (json["index"] as? NSNumber)?.intValue, let offset = (json["offset"] as? NSNumber)?.int64Value,
              let count = (json["count"] as? NSNumber)?.intValue else { return nil }
        return MacFileRead(offer: offer, seq: seq, index: index, offset: offset, count: count)
    }
    /// Inside the file and at most one chunk.
    func fits(_ sizes: [Int64]) -> Bool {
        sizes.indices.contains(index) && offset >= 0 && (1...FileLimits.chunk).contains(count) && offset + Int64(count) <= sizes[index]
    }
}

/// The answer to a read: u32 request number (big endian), u8 status (0 ok, 1 the file changed or
/// cannot be read, 2 the offer is gone), then the bytes.
func macFileDataPayload(seq: UInt32, status: UInt8, _ bytes: [UInt8] = []) -> [UInt8] {
    [UInt8(seq >> 24), UInt8((seq >> 16) & 0xFF), UInt8((seq >> 8) & 0xFF), UInt8(seq & 0xFF), status] + bytes
}

// MARK: - Keys as a real keyboard sends them, and Windows file-manager keys in Finder

/// The page's mark on a Windows file-manager key (Delete, Shift+Delete, Enter, Alt+Enter, F2). Not
/// a CGEventFlag: it never reaches an event.
let fileKeyMark: UInt64 = 1 << 40

/// The flags a Mac keyboard adds by itself: the arrows are keypad and fn keys, the other
/// navigation keys and F1–F12 fn keys. Some apps do not take these keys without them.
func keyboardFlags(code: UInt16) -> UInt64 {
    switch code {
    case 123, 124, 125, 126: return 0x200000 | 0x800000
    case 115, 116, 117, 119, 121, 114,
         122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111: return 0x800000
    default: return 0
    }
}

/// What Finder does for a marked key, when Finder is in front and nothing is being typed: Delete
/// moves to the Bin (⌘⌫), Shift+Delete deletes at once (⌥⌘⌫), Enter opens (⌘↓), Alt+Enter shows the
/// info (⌘I), F2 renames (Return). Nil: the key goes as it is.
func finderKey(code: UInt16, flags: UInt64, finder: Bool, typing: Bool) -> (code: UInt16, flags: UInt64)? {
    guard flags & fileKeyMark != 0, finder, !typing else { return nil }
    let shift: UInt64 = 0x20000, option: UInt64 = 0x80000, command: UInt64 = 0x100000
    switch code {
    case 117: return flags & shift != 0 ? (51, command | option) : (51, command)
    case 36: return flags & option != 0 ? (34, command) : (125, command)
    case 120: return (36, 0)
    default: return nil
    }
}

/// Keys pressed as something else go up as that, so nothing stays held on the Mac.
struct KeySwaps {
    private var held: [UInt16: (code: UInt16, flags: UInt64)] = [:]
    /// The key to post for the controller's key event.
    mutating func map(code: UInt16, down: Bool, flags: UInt64, decide: () -> (code: UInt16, flags: UInt64)?) -> (code: UInt16, flags: UInt64) {
        let plain = flags & ~fileKeyMark
        if !down, let swapped = held.removeValue(forKey: code) { return (swapped.code, 0) }
        guard down, flags & fileKeyMark != 0, let swapped = decide() else { return (code, plain) }
        held[code] = swapped
        return swapped
    }
}

/// The flag of a modifier key (Caps Lock, which toggles, has none here).
func modifierBit(_ code: UInt16) -> UInt64 {
    switch code {
    case 54, 55: return 0x100000      // ⌘
    case 56, 60: return 0x20000       // ⇧
    case 58, 61: return 0x80000       // ⌥
    case 59, 62: return 0x40000       // ⌃
    default: return 0
    }
}

/// The flags to post for a key event, and the modifiers held after it (for the clicks that follow,
/// ⌘-click). A modifier key going up is no longer held whatever its flags say, so a stale flag from
/// the controller cannot leave it held on the Mac.
func modifierState(code: UInt16, down: Bool, flags: UInt64, held: UInt64) -> (post: UInt64, held: UInt64) {
    let bit = modifierBit(code)
    guard bit != 0 else { return (flags, held) }
    let mods = flags & 0x1F0000
    let now = down ? mods | bit : mods & ~bit
    return ((flags & ~0x1F0000) | now, now)
}

/// The focus is in something typed into (a name being changed, a search field): keys are text there.
func isTypingRole(role: String?, subrole: String?) -> Bool {
    let typing: Set<String> = ["AXTextField", "AXTextArea", "AXComboBox", "AXSearchField"]
    return typing.contains(role ?? "") || typing.contains(subrole ?? "")
}

/// `name` for n = 0, then "name (n).ext": what a pasted file is called when the name is taken.
func numberedName(_ name: String, _ n: Int) -> String {
    guard n > 0 else { return name }
    if let dot = name.lastIndex(of: "."), dot != name.startIndex {
        return "\(name[..<dot]) (\(n))\(name[dot...])"
    }
    return "\(name) (\(n))"
}

/// A folder Finder's menu may paste into: an absolute path of a sane length.
func validPasteDestination(_ path: String) -> Bool {
    path.hasPrefix("/") && path.utf8.count <= 8192 && !path.contains("\0")
}

/// Compares the host's token with the session's without stopping at the first difference.
func sameToken(_ given: String, _ token: String) -> Bool {
    let a = Array(given.utf8), b = Array(token.utf8)
    guard a.count == b.count, !b.isEmpty else { return false }
    return zip(a, b).reduce(UInt8(0)) { $0 | ($1.0 ^ $1.1) } == 0
}

/// Moves one received file into `folder` under its name, or the first free " (n)" name. Across
/// volumes it is copied. Nil when it is there, else why not ("full", "disk").
func moveIntoFolder(_ source: URL, name: String, folder: Int32) -> String? {
    moveIntoFolderNamed(source, name: name, folder: folder).error
}

/// Same as `moveIntoFolder`, also returning the final unique file name created in `folder`.
func moveIntoFolderNamed(_ source: URL, name: String, folder: Int32) -> (saved: String?, error: String?) {
    _ = chmod(source.path, 0o644)
    for n in 0..<1000 {
        let candidate = numberedName(name, n)
        if renameatx_np(AT_FDCWD, source.path, folder, candidate, UInt32(RENAME_EXCL)) == 0 { return (candidate, nil) }
        if errno == EEXIST { continue }
        guard errno == EXDEV else { return (nil, errno == ENOSPC ? "full" : "disk") }
        let src = open(source.path, O_RDONLY | O_CLOEXEC)
        guard src >= 0 else { return (nil, "disk") }
        defer { close(src) }
        let dst = openat(folder, candidate, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW, 0o644)
        if dst < 0 && errno == EEXIST { continue }
        guard dst >= 0 else { return (nil, errno == ENOSPC ? "full" : "disk") }
        let copied = fcopyfile(src, dst, nil, copyfile_flags_t(COPYFILE_DATA))
        let reason = copied == 0 ? nil : (errno == ENOSPC ? "full" : "disk")
        close(dst)
        if let reason {
            unlinkat(folder, candidate, 0)
            return (nil, reason)
        }
        return (candidate, nil)
    }
    return (nil, "disk")
}

/// Parsed TypeVideoSelect (24) frame sent by daemon -> capture to start or switch V2 encoding.
struct VideoSelectConfig: Equatable {
    var codec: VideoCodec
    var profile: String
    var minGeneration: UInt32
    var fps: Int
    var bitrate: Int
    var maxEdge: Int
    var keyframeSeconds: Double
    var lowLatency: Bool

    static func parse(_ json: [String: Any]) -> VideoSelectConfig? {
        guard let codecName = json["codec"] as? String,
              let codec = VideoCodec(name: codecName),
              codec == .h264 || codec == .hevc else { return nil }
        let profile = (json["profile"] as? String) ?? "main"
        if codec == .hevc && profile != "main" { return nil }
        if codec == .h264 && profile != "main" && profile != "high" { return nil }

        let minGenInt = (json["min_generation"] as? Int) ?? (json["min_generation"] as? NSNumber)?.intValue ?? 1
        let minGen = UInt32(max(1, minGenInt))
        let fps = min(max((json["fps"] as? Int) ?? 60, 1), 240)
        let bitrate = min(max((json["bitrate"] as? Int) ?? 6_000_000, 200_000), 50_000_000)
        let rawMaxEdge = (json["max_edge"] as? Int) ?? 2560
        let maxEdge = rawMaxEdge == 0 ? 2560 : min(max(rawMaxEdge, 320), 7680)
        let kfRaw = (json["keyframe_seconds"] as? Double) ?? (json["keyframe_seconds"] as? NSNumber)?.doubleValue ?? 10.0
        let kf = min(max(kfRaw, 0.5), 300.0)
        let lowLatency = (json["low_latency"] as? Bool) ?? true

        return VideoSelectConfig(
            codec: codec, profile: profile, minGeneration: minGen,
            fps: fps, bitrate: bitrate, maxEdge: maxEdge,
            keyframeSeconds: kf, lowLatency: lowLatency
        )
    }
}

/// Strictly monotonic generation counter owned solely by the capture process.
struct GenerationCounter {
    private(set) var current: UInt32 = 0

    mutating func next(minGeneration: UInt32 = 1) -> UInt32 {
        let floor = max(UInt32(1), minGeneration)
        let incremented = current == UInt32.max ? UInt32.max : (current + 1)
        current = max(incremented, floor)
        return current
    }
}
