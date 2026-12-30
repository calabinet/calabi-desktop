import Foundation

// Unit tests of the guard's pure decisions. Build and run through build.sh (or see its swiftc line).
var failures = 0
func check(_ ok: Bool, _ what: String) {
    if !ok { failures += 1; print("FAIL: \(what)") }
}

// Hardware events are dropped; other processes' events and the agent's own tagged events pass.
check(verdict(sourcePid: 0, userData: 0, ownTag: ownEventTag) == .drop, "hardware event dropped")
check(verdict(sourcePid: 412, userData: 0, ownTag: ownEventTag) == .pass, "event from another process passes")
check(verdict(sourcePid: 0, userData: ownEventTag, ownTag: ownEventTag) == .pass, "own tagged event passes even without pid")
check(verdict(sourcePid: 0, userData: 7, ownTag: ownEventTag) == .drop, "foreign tag does not unlock hardware events")

// Commands.
check(GuardCommand.parse("arm") == .arm, "parse arm")
check(GuardCommand.parse(" disarm ") == .disarm, "parse disarm with spaces")
check(GuardCommand.parse("ping") == .ping, "parse ping")
check(GuardCommand.parse("ending") == .ending, "parse ending")
check(GuardCommand.parse("quit") == nil, "unknown command rejected")
check(GuardCommand.parse("") == nil, "empty command rejected")

// Exit gesture: modifiers plus three Esc presses within three seconds.
let all = ExitChordDetector.required
var chord = ExitChordDetector()
check(!chord.feedKeyDown(keyCode: 53, flags: all, isRepeat: false, now: 0), "first press")
check(!chord.feedKeyDown(keyCode: 53, flags: all, isRepeat: false, now: 1), "second press")
check(chord.feedKeyDown(keyCode: 53, flags: all, isRepeat: false, now: 2), "third press triggers")
check(!chord.feedKeyDown(keyCode: 53, flags: all, isRepeat: false, now: 2.1), "counter reset after trigger")
chord = ExitChordDetector()
_ = chord.feedKeyDown(keyCode: 53, flags: all, isRepeat: false, now: 0)
_ = chord.feedKeyDown(keyCode: 53, flags: all, isRepeat: false, now: 2)
check(!chord.feedKeyDown(keyCode: 53, flags: all, isRepeat: false, now: 4), "presses older than three seconds do not count")
chord = ExitChordDetector()
for t in [0.0, 0.5, 1.0] { check(!chord.feedKeyDown(keyCode: 53, flags: 0x100000, isRepeat: false, now: t), "Esc with only Command does nothing") }
for t in [0.0, 0.5, 1.0] { check(!chord.feedKeyDown(keyCode: 53, flags: all, isRepeat: true, now: t), "auto-repeat does not count") }
for t in [0.0, 0.5, 1.0] { check(!chord.feedKeyDown(keyCode: 49, flags: all, isRepeat: false, now: t), "other key does nothing") }

// Display set changes.
check(diffDisplays(old: [1, 2], new: [1, 2]).isEmpty, "same displays")
check(diffDisplays(old: [1], new: [1, 2]) == DisplaySetChange(added: [2], removed: []), "display added")
check(diffDisplays(old: [1, 2], new: [1]) == DisplaySetChange(added: [], removed: [2]), "display removed")
check(diffDisplays(old: [], new: [3, 1]) == DisplaySetChange(added: [1, 3], removed: []), "added are sorted")

// Blackout: on at once while locked, off only after the screen has stayed unlocked for 0.5 s.
var bp = BlackoutPolicy()
check(bp.update(covered: false, now: 0) == nil, "nothing to do while unlocked")
check(bp.update(covered: true, now: 1) == .engage, "lock engages at once")
check(bp.update(covered: true, now: 1.05) == nil, "no repeat while still locked")
check(bp.update(covered: false, now: 2) == nil, "unlock does not release at once")
check(bp.update(covered: false, now: 2.3) == nil, "not yet settled")
check(bp.update(covered: true, now: 2.4) == nil, "relocked before settling: stays on, no new engage")
check(bp.update(covered: false, now: 2.5) == nil, "settle timer starts over")
check(bp.update(covered: false, now: 2.9) == nil, "0.4 s is not enough")
check(bp.update(covered: false, now: 3.0) == .release, "released after 0.5 s unlocked")
check(!bp.on && bp.update(covered: false, now: 4) == nil, "stays off")

// Heartbeat.
var hb = HeartbeatMonitor(timeout: 6, last: 100)
check(!hb.expired(now: 105.9), "heartbeat inside the timeout")
check(hb.expired(now: 106.1), "heartbeat expired")
hb.beat(now: 106)
check(!hb.expired(now: 111), "heartbeat renewed")

// Overlay backdrop geometry: covers high -> low scale expansion in CoreGraphics (+Y down) and
// stays invariant across scale changes without encroaching on neighboring screens.
func cocoaToCG(_ rect: OverlayRect, primaryHeight: Double) -> OverlayRect {
    OverlayRect(x: rect.x, y: primaryHeight - rect.maxY, width: rect.width, height: rect.height)
}
let s150 = OverlayRect(x: 0, y: 0, width: 1280, height: 720)
let s100 = OverlayRect(x: 0, y: 0, width: 1920, height: 1080)
let s4k  = OverlayRect(x: 0, y: 0, width: 3840, height: 2160)
let sMax = OverlayRect(x: 0, y: 0, width: 4096, height: 4096)
let sPortrait = OverlayRect(x: 0, y: 0, width: 1080, height: 1920)
let b150 = overlayBackdropRect(for: s150, among: [s150])
let b100 = overlayBackdropRect(for: s100, among: [s100])
let b150CG = cocoaToCG(b150, primaryHeight: s150.height)
let b100CG = cocoaToCG(b100, primaryHeight: s100.height)
check(b150CG.contains(s150), "150% backdrop covers 150% screen in CG")
check(b150CG.contains(s100), "150% backdrop already covers 100% screen before rebuild (high -> low)")
check(b150CG.contains(s4k), "150% backdrop already covers 4K screen before rebuild")
check(b150CG.contains(sMax), "150% backdrop already covers max 4096x4096 virtual display")
check(b150CG.contains(sPortrait), "150% backdrop already covers portrait screen")
check(b150CG == b100CG, "single-screen backdrop CG frame is invariant across 150% <-> 100%")
check(b150.contains(s100) && b150.contains(s4k), "150% backdrop also covers 100%/4K if Cocoa minY stays fixed")
check(b150.width <= 10000 && b150.height <= 10000 && b150.width * 2 <= 16384 && b150.height * 2 <= 16384, "backdrop stays within AppKit and 2x Metal limits")

// Multi-display non-mirrored: each screen's backdrop covers itself and extends downward without
// overlapping neighbors (preventing macOS Space jumping).
let dispA = OverlayRect(x: 0, y: 0, width: 1440, height: 900)
let dispB = OverlayRect(x: 1440, y: 0, width: 1920, height: 1080)
let backA = overlayBackdropRect(for: dispA, among: [dispA, dispB])
let backB = overlayBackdropRect(for: dispB, among: [dispA, dispB])
check(backA.contains(dispA) && !backA.overlaps(dispB), "side-by-side left backdrop covers A and avoids B")
check(backB.contains(dispB) && !backB.overlaps(dispA), "side-by-side right backdrop covers B and avoids A")
check(cocoaToCG(backA, primaryHeight: dispA.height).maxY >= 4096, "side-by-side left extends downward in CG")
check(backA.maxX == backB.minX, "side-by-side backdrops meet seamlessly with no gap")

let stackedLow = OverlayRect(x: 0, y: 0, width: 1440, height: 900)
let stackedHigh = OverlayRect(x: 0, y: 900, width: 1920, height: 1080)
let backLow = overlayBackdropRect(for: stackedLow, among: [stackedLow, stackedHigh])
let backHigh = overlayBackdropRect(for: stackedHigh, among: [stackedLow, stackedHigh])
check(backLow.contains(stackedLow) && !backLow.overlaps(stackedHigh), "stacked lower backdrop avoids upper screen")
check(backHigh.contains(stackedHigh) && !backHigh.overlaps(stackedLow), "stacked upper backdrop avoids lower screen")

let big5k = OverlayRect(x: 0, y: 0, width: 5120, height: 2880)
let back5k = overlayBackdropRect(for: big5k, among: [big5k])
check(back5k.contains(big5k), "5K screen is fully contained")


// ---- capture process ----
// Frames.
let framed = encodeFrame(5, [1, 2, 3]) + encodeFrame(7)
var dec = FrameDecoder()
dec.append(Array(framed[0..<4]))
check(dec.next() == nil, "partial header yields nothing")
dec.append(Array(framed[4..<7]))
check(dec.next() == nil, "partial payload yields nothing")
dec.append(Array(framed[7...]))
let f1 = dec.next(), f2 = dec.next()
check(f1?.type == 5 && f1?.payload == [1, 2, 3], "first frame decoded")
check(f2?.type == 7 && f2?.payload == [], "empty frame decoded")
check(dec.next() == nil, "no frame left")
var bad = FrameDecoder()
bad.append([1, 0xFF, 0xFF, 0xFF, 0xFF])
check(bad.next() == nil && bad.broken, "oversized frame breaks the stream")

// Input parsing.
func be(_ v: UInt64, _ n: Int) -> [UInt8] { (0..<n).map { UInt8((v >> UInt64(8 * (n - 1 - $0))) & 0xFF) } }
check(parseInput([1] + be(7, 4) + be(100, 2) + be(200, 2)) == .move(display: 7, x: 100, y: 200), "parse move")
check(parseInput([2] + be(7, 4) + be(1, 2) + be(2, 2) + [1, 1, 2]) == .button(display: 7, x: 1, y: 2, button: 1, down: true, clicks: 2), "parse button")
check(parseInput([2] + be(7, 4) + be(1, 2) + be(2, 2) + [3, 1, 1]) == nil, "bad button rejected")
check(parseInput([2] + be(7, 4) + be(1, 2) + be(2, 2) + [0, 1, 0]) == nil, "zero click count rejected")
check(parseInput([3] + be(UInt64(UInt32(bitPattern: -5)), 4) + be(10, 4) + [1]) == .scroll(dx: -5, dy: 10, pixels: true), "parse scroll with negative delta")
check(parseInput([4] + be(36, 2) + [1] + be(0x100000, 8)) == .key(code: 36, down: true, flags: 0x100000), "parse key")
check(parseInput([5] + Array("你好".utf8)) == .text("你好"), "parse text")
check(parseInput([5, 0xFF, 0xFE]) == nil, "invalid UTF-8 rejected")
check(parseInput([5]) == nil, "empty text rejected")
check(parseInput([5] + [UInt8](repeating: 97, count: 4200)) == nil, "oversized text rejected")
check(parseInput([]) == nil && parseInput([9, 1, 2]) == nil, "unknown or empty input rejected")
check(parseInput([1, 0, 0]) == nil, "truncated move rejected")

// Coordinates across displays, including one to the left of and above the main display.
let mapper = CoordinateMapper(displays: [
    DisplayInfo(id: 1, x: 0, y: 0, width: 1440, height: 900, scale: 2, isMain: true),
    DisplayInfo(id: 2, x: 1440, y: -180, width: 1920, height: 1080, scale: 1, isMain: false),
    DisplayInfo(id: 3, x: -1280, y: 0, width: 1280, height: 800, scale: 1, isMain: false),
])
check(mapper.point(display: 1, x: 0, y: 0)! == (0, 0), "main display top-left")
check(mapper.point(display: 1, x: 65535, y: 65535)! == (1439, 899), "main display bottom-right stays inside")
check(mapper.point(display: 2, x: 0, y: 0)! == (1440, -180), "external display above the main one")
check(mapper.point(display: 3, x: 65535, y: 0)! == (-1, 0), "display left of the main one has negative coordinates")
check(mapper.point(display: 9, x: 0, y: 0) == nil, "unknown display")

// Held inputs are released on disconnect.
var held = HeldInputs()
held.apply(.key(code: 55, down: true, flags: 0))
held.apply(.key(code: 0, down: true, flags: 0))
held.apply(.key(code: 0, down: false, flags: 0))
held.apply(.button(display: 1, x: 5, y: 6, button: 0, down: true, clicks: 1))
let releases = held.releaseAll()
check(releases == [.key(code: 55, down: false, flags: 0), .button(display: 1, x: 5, y: 6, button: 0, down: false, clicks: 1)], "release modifiers and buttons")
held.apply(.button(display: 1, x: 5, y: 6, button: 0, down: false, clicks: 1))
held.apply(.key(code: 55, down: false, flags: 0))
check(held.releaseAll().isEmpty, "nothing held after releases")

// Rate limiting.
var rl = RateLimiter(perSecond: 100, burst: 10)
var allowed = 0
for _ in 0..<50 { if rl.allow(now: 1.0) { allowed += 1 } }
check(allowed == 10, "burst limited to 10 (got \(allowed))")
check(rl.allow(now: 1.05), "tokens refill with time")
var steady = 0
for i in 0..<300 { if rl.allow(now: 2.0 + Double(i) * 0.001) { steady += 1 } }
check(steady <= 10 + 30 + 1, "sustained rate bounded (got \(steady))")

// Key frames.
var kf = KeyframeScheduler(interval: 2)
check(kf.shouldForce(now: 0), "first frame is a key frame")
check(!kf.shouldForce(now: 1), "no key frame inside the interval")
kf.request()
check(kf.shouldForce(now: 1.1), "requested key frame")
check(!kf.shouldForce(now: 2.0), "interval restarts after a requested key frame")
check(kf.shouldForce(now: 3.2), "periodic key frame")

// Pacing: `run` plays a still or blinking screen in 10 ms steps and counts the pictures sent.
func run(_ p: inout PicturePacer, from: Double, seconds: Double, bytes: Int, changeEvery: Int = 0) -> Int {
    var sent = 0
    for i in 0..<Int(seconds * 100) {
        let now = from + Double(i) / 100
        let changed = changeEvery > 0 && i % changeEvery == 0
        if changed ? p.changed(now: now) : p.repeatDue(now: now) {
            p.encoded(now: now); p.output(bytes: bytes, isKey: false); sent += 1
        }
    }
    return sent
}
var pacer = PicturePacer()
check(run(&pacer, from: 0, seconds: 5, bytes: 400) == 0, "a still screen sends nothing")
check(run(&pacer, from: 10, seconds: 10, bytes: 400, changeEvery: 50) <= 20, "a blinking cursor sends what changed")
var blinks = run(&pacer, from: 20, seconds: 10, bytes: 400, changeEvery: 50)
check(blinks >= 9 && blinks <= 11, "a blinking cursor settles at one picture a second (got \(blinks))")
pacer.sharpen(now: 40)  // back from the background, where every picture was small
pacer.encoded(now: 40); pacer.output(bytes: 90_000, isKey: true)
var again = run(&pacer, from: 40, seconds: 1, bytes: 20_000)
check(again >= 20 && again <= 60, "a new starting point is sharpened for a second (got \(again))")
check(run(&pacer, from: 41, seconds: 5, bytes: 20_000) == 0, "then a still screen sends nothing again")
pacer.sharpen(now: 50)
again = run(&pacer, from: 50, seconds: 1, bytes: 400)
check(again == PicturePacer.smallRun, "sharpening stops once nothing is left to add (got \(again))")
blinks = run(&pacer, from: 51, seconds: 10, bytes: 400, changeEvery: 50)
check(blinks >= 9 && blinks <= 11, "a blinking cursor does not start the sharpening again (got \(blinks))")
pacer.encoded(now: 70)
check(!pacer.changed(now: 70.2), "a change right after the last picture is held back")
check(!pacer.repeatDue(now: 70.9) && pacer.repeatDue(now: 71), "the change held back goes out within the second")
pacer.encoded(now: 71)
check(!pacer.repeatDue(now: 75), "and only once")
check(!pacer.changed(now: 71.5), "held back again")
pacer.input(now: 71.6)
check(pacer.repeatDue(now: 71.6) && pacer.changed(now: 71.7), "input lets pictures through at once")

// Sizing and config.
check(fitSize(width: 2880, height: 1800, maxEdge: 2560) == (2560, 1600), "scale down keeping aspect")
check(fitSize(width: 1920, height: 1080, maxEdge: 2560) == (1920, 1080), "no upscaling")
check(fitSize(width: 1001, height: 501, maxEdge: 4000) == (1000, 500), "sizes are made even")
check(fitSize(width: 0, height: 0, maxEdge: 100) == (2, 2), "degenerate size")
check(CaptureConfig.parse([:]) == CaptureConfig(), "default config")
check(CaptureConfig.parse(["fps": 15, "bitrate": 3_000_000]).fps == 15, "config fps")
check(CaptureConfig.parse(["fps": 0, "bitrate": 5]) == CaptureConfig(), "out-of-range config falls back to defaults")

// Clipboard.
var clip = ClipboardSync()
check(!clip.changed(count: 5, locked: true), "nothing is looked at while locked")
check(!clip.changed(count: 5, locked: false), "what was copied before the session stays on the Mac")
check(!clip.changed(count: 5, locked: false), "an unchanged pasteboard is not looked at again")
check(clip.changed(count: 6, locked: false), "a copy during the session is a change")
check(clip.outgoing(Array("first".utf8)) == Array("first".utf8), "a copy during the session goes out")
check(!clip.changed(count: 9, locked: true), "copies while locked are not looked at")
check(clip.outgoing(Array("hello".utf8)) == Array("hello".utf8), "new text goes out")
check(clip.changed(count: 10, locked: false), "a new copy is a change")
check(clip.outgoing(Array("hello".utf8)) == nil, "the same text is not sent twice")
check(clip.incoming(Array("from Windows".utf8), locked: false), "the controller's text is put on the pasteboard")
clip.wrote(count: 11)
check(!clip.changed(count: 11, locked: false), "the controller's own text does not go back")
check(!clip.incoming(Array("from Windows".utf8), locked: false), "the same text from the controller is not written twice")
check(!clip.incoming(Array("x".utf8), locked: true), "nothing is written while locked")
check(clip.changed(count: 12, locked: false), "the Mac copies again")
check(clip.outgoing(Array("from Windows".utf8)) == nil, "text the controller already has is not sent back")
check(clip.outgoing([UInt8](repeating: 0x61, count: ClipboardSync.limit + 1)) == nil, "over the limit stays local")
check(clip.outgoing([UInt8](repeating: 0x61, count: ClipboardSync.limit)) != nil, "at the limit goes out")
check(clip.outgoing([]) == nil, "empty text is not sent")
check(clipboardKeptLocal(types: ["public.utf8-plain-text", "org.nspasteboard.ConcealedType"]), "a password manager's copy stays local")
check(!clipboardKeptLocal(types: ["public.utf8-plain-text", "public.html"]), "ordinary text is shared")

// The Mac's own sound.
let speakers = SavedAudioState(uid: "BuiltInSpeakerDevice", mute: 1, volume: 0.52, at: 1000)
var book = AudioRestoreBook.note([], speakers)
book = AudioRestoreBook.note(book, SavedAudioState(uid: "BuiltInSpeakerDevice", mute: 1, volume: 0, at: 1010))
check(book == [speakers], "a device keeps the state it had before the session, not what the session set")
let phones = SavedAudioState(uid: "Headphones", mute: 0, volume: 0.3, at: 1020)
book = AudioRestoreBook.note(book, phones)
check(book.count == 2, "a second device is noted too")
check(AudioRestoreBook.afterRestore(book, present: ["BuiltInSpeakerDevice", "Headphones"], now: 2000).isEmpty, "everything restored leaves nothing")
check(AudioRestoreBook.afterRestore(book, present: ["BuiltInSpeakerDevice"], now: 2000) == [phones], "a device that is not there is kept for later")
check(AudioRestoreBook.afterRestore(book, present: [], now: 1000 + AudioRestoreBook.keepMissing) == [phones], "only the old missing entry is given up")
check(silenceMethod(canMute: true, canSetVolume: true) == .mute, "mute when the device can")
check(silenceMethod(canMute: false, canSetVolume: true) == .volume, "volume 0 when it has no mute")
check(silenceMethod(canMute: false, canSetVolume: false) == .none, "some devices cannot be silenced")
let codedBook = try! JSONDecoder().decode([SavedAudioState].self, from: JSONEncoder().encode(book))
check(codedBook == book, "the restore file reads back what was written")

// Files copied on the controller, pasted on the Mac.
check(safeFileName("report.pdf") == "report.pdf", "an ordinary name stays")
check(safeFileName("../../etc/passwd") == ".._.._etc_passwd", "path separators cannot climb out of the folder")
check(safeFileName("a\u{0}b\nc.txt") == "abc.txt", "control characters go")
check(safeFileName("..") == nil && safeFileName(" ") == nil && safeFileName("\u{1}") == nil, "nothing usable is refused")
check(safeFileName("文件 1.txt") == "文件 1.txt", "Chinese names stay")
check(safeFileName(String(repeating: "长", count: 200))!.utf8.count <= 255, "long names are cut to 255 bytes")
check(uniqueFileNames(["a.txt", "A.TXT", "a.txt", "b"]) == ["a.txt", "A 2.TXT", "a 3.txt", "b"], "duplicates are renamed, not overwritten")
func offerJSON(_ files: [[String: Any]], id: String = "a1b2") -> [String: Any] { ["offer": id, "files": files] }
check(FileOffer.parse(offerJSON([["name": "a.txt", "size": 3]])) == FileOffer(id: "a1b2", files: [.init(name: "a.txt", size: 3)]), "an offer is read")
check(FileOffer.parse(offerJSON([])) == nil, "an empty offer is refused")
check(FileOffer.parse(offerJSON(Array(repeating: ["name": "a", "size": 1], count: 33))) == nil, "more than 32 files are refused")
check(FileOffer.parse(offerJSON(Array(repeating: ["name": "a", "size": 1], count: 32)))?.files.count == 32, "32 files are fine")
check(FileOffer.parse(offerJSON([["name": "a", "size": 60 << 20], ["name": "b", "size": 41 << 20]])) == nil, "more than 100 MiB in all is refused")
check(FileOffer.parse(offerJSON([["name": "a", "size": 100 << 20]])) != nil, "exactly 100 MiB is fine")
check(FileOffer.parse(offerJSON([["name": "a", "size": -1]])) == nil, "a negative size is refused")
check(FileOffer.parse(offerJSON([["name": "..", "size": 1]])) == nil, "an unusable name is refused")
check(FileOffer.parse(offerJSON([["name": "a", "size": 1]], id: "../x")) == nil, "the offer id is plain")
var plan = FileReadPlan(sizes: [0, 200_000, 5, 0])
let firstReads = plan.next()
check(firstReads.count == 5 && firstReads.map(\.index) == [1, 1, 1, 1, 2], "reads skip empty files and cover each file in chunks")
check(firstReads.map(\.count) == [65536, 65536, 65536, 3392, 5], "the last chunk of a file is what is left")
check(plan.next().isEmpty, "nothing more to ask for")
check(plan.take(seq: firstReads[0].seq, count: 100) == nil, "an answer of the wrong size is refused")
check(plan.take(seq: 999, count: 5) == nil, "an answer nobody asked for is refused")
for r in firstReads { _ = plan.take(seq: r.seq, count: r.count) }
check(plan.take(seq: firstReads[0].seq, count: firstReads[0].count) == nil, "an answer is taken once")
check(plan.complete && plan.received == 200_005, "everything arrived")
var big = FileReadPlan(sizes: [Int64(FileLimits.chunk) * 20])
let window = big.next()
check(window.count == FileLimits.window, "at most a window of reads in flight")
_ = big.take(seq: window[0].seq, count: window[0].count)
check(big.next().count == 1, "one answer lets one more read go")
var empties = FileReadPlan(sizes: [0, 0])
check(empties.next().isEmpty && empties.complete, "empty files need no reads")
let cmd: UInt64 = 0x100000
var gate = PasteGate()
check(gate.decide(.key(code: 9, down: true, flags: cmd), waiting: false, busy: false, locked: false) == .pass, "⌘V passes when no files wait")
check(gate.decide(.key(code: 9, down: true, flags: cmd), waiting: true, busy: false, locked: true) == .pass, "⌘V passes on the lock screen")
check(gate.decide(.key(code: 9, down: true, flags: 0), waiting: true, busy: false, locked: false) == .pass, "a plain V is typed")
check(gate.decide(.key(code: 9, down: true, flags: cmd | 0x40000), waiting: true, busy: false, locked: false) == .pass, "⌃⌘V is not paste")
check(gate.decide(.key(code: 8, down: true, flags: cmd), waiting: true, busy: false, locked: false) == .pass, "⌘C passes")
check(gate.decide(.key(code: 9, down: true, flags: cmd), waiting: true, busy: false, locked: false) == .hold, "⌘V with files waiting is held")
check(gate.decide(.key(code: 9, down: false, flags: cmd), waiting: false, busy: true, locked: false) == .swallow, "its key-up is swallowed")
check(gate.decide(.key(code: 9, down: true, flags: cmd), waiting: false, busy: true, locked: false) == .swallow, "⌘V while receiving is swallowed")
check(gate.decide(.key(code: 9, down: false, flags: cmd), waiting: false, busy: true, locked: false) == .swallow, "and its key-up too")
check(gate.decide(.key(code: 9, down: false, flags: 0), waiting: false, busy: false, locked: false) == .pass, "other key-ups pass")
check(batchesToDrop(kept: [], adding: 100 << 20) == 0, "room to keep a batch")
check(batchesToDrop(kept: [100 << 20, 100 << 20], adding: 100 << 20) == 1, "the oldest batch goes to stay within 256 MiB")
check(batchesToDrop(kept: Array(repeating: 1, count: 64), adding: 1) == 1, "at most 64 batches")
check(batchesToDrop(kept: [], adding: (256 << 20) + 1) == nil, "too large even alone")

var prog = ReceiveProgress(names: ["a", "b", "c"], sizes: [100, 0, 50])
check(prog.state(0) == .waiting && prog.current == 0 && prog.percent == 0, "nothing received yet")
prog.add(index: 0, bytes: 60)
check(prog.state(0) == .transferring && prog.sum == 60 && prog.percent == 40, "part of the first file")
prog.add(index: 0, bytes: 60)
check(prog.done[0] == 100 && prog.state(0) == .received && prog.completed == 1, "a file is not counted past its size")
check(prog.current == 1 && prog.state(1) == .waiting, "an empty file waits until the batch is in")
prog.add(index: 2, bytes: 10)
prog.end(.cancelled)
check(prog.state(0) == .received && prog.state(1) == .cancelled && prog.state(2) == .cancelled, "cancel marks the rest cancelled")
prog.end(.done)
check(prog.outcome == .cancelled, "the first ending sticks")
prog.add(index: 2, bytes: 40)
check(prog.done[2] == 10, "nothing is added after the end")
var whole = ReceiveProgress(names: ["a", "b"], sizes: [10, 0])
whole.add(index: 0, bytes: 10); whole.end(.done)
check(whole.state(0) == .completed && whole.state(1) == .completed && whole.completed == 2 && whole.percent == 100, "done marks every file completed")
var broke = ReceiveProgress(names: ["a", "b", "c"], sizes: [10, 10, 10])
broke.add(index: 0, bytes: 10); broke.add(index: 1, bytes: 4); broke.end(.failed("timeout"))
check(broke.state(0) == .received && broke.state(1) == .failed && broke.state(2) == .notTransferred && broke.completed == 1, "a failure shows where it stopped")
var empty = ReceiveProgress(names: ["e"], sizes: [0])
check(empty.percent == 0, "an empty batch is at 0% while receiving")
empty.end(.done)
check(empty.percent == 100, "and 100% once in")
check(progressLocaleCode(saved: "zh-CN\n", preferred: ["en-US"]) == "zh-CN", "the desktop app's own language first")
check(progressLocaleCode(saved: "xx", preferred: ["zh-Hans-US"]) == "zh-CN", "else the Mac's: simplified Chinese")
check(progressLocaleCode(saved: nil, preferred: ["zh-Hant-TW"]) == "zh-TW", "traditional Chinese")
check(progressLocaleCode(saved: nil, preferred: ["zh-HK"]) == "zh-TW", "Hong Kong Chinese")
check(progressLocaleCode(saved: nil, preferred: ["nl-NL", "de-DE"]) == "de", "the first language there is a translation for")
check(progressLocaleCode(saved: nil, preferred: ["pt-BR"]) == "pt", "Portuguese")
check(progressLocaleCode(saved: nil, preferred: ["nl-NL"]) == "en", "English when none fits")

// Files copied on the Mac, pasted on the controller.
let mf1 = LocalFileInfo(name: "a.txt", size: 10, isFile: true)
check(checkMacOffer([mf1, mf1]) == nil, "ordinary files can be offered")
check(checkMacOffer([mf1, LocalFileInfo(name: "d", size: 0, isFile: false)]) == .folder, "a folder refuses the copy")
check(checkMacOffer([LocalFileInfo(name: "d", size: 0, isFile: false), nil] as [LocalFileInfo?]) == .folder, "a folder is said before an unreadable item")
check(checkMacOffer(Array(repeating: mf1, count: 33)) == .tooMany, "33 files are too many")
check(checkMacOffer(Array(repeating: mf1, count: 32)) == nil, "32 files are fine")
check(checkMacOffer([mf1, nil] as [LocalFileInfo?]) == .unreadable, "an item that cannot be looked up refuses the copy")
check(checkMacOffer([]) == .unreadable, "nothing to offer")
check(checkMacOffer([LocalFileInfo(name: "b", size: 100 << 20, isFile: true)]) == nil, "100 MiB is fine")
check(checkMacOffer([LocalFileInfo(name: "b", size: Int64(100 << 20), isFile: true), mf1] as [LocalFileInfo?]) == .tooLarge, "over 100 MiB is too large")
let mr = MacFileRead.parse(["offer": "ab", "seq": 7, "index": 1, "offset": 65536, "count": 34464])
check(mr == MacFileRead(offer: "ab", seq: 7, index: 1, offset: 65536, count: 34464), "a read parses")
check(MacFileRead.parse(["offer": "ab", "seq": 7, "index": 1, "offset": 0]) == nil, "a read without a count is dropped")
check(mr!.fits([10, 100000]), "a read inside the file fits")
check(!mr!.fits([10, 99999]), "a read past the end does not")
check(!mr!.fits([10]), "nor one of a file not offered")
check(!MacFileRead(offer: "ab", seq: 1, index: 0, offset: -1, count: 1).fits([10]), "nor one before the start")
check(!MacFileRead(offer: "ab", seq: 1, index: 0, offset: 0, count: 0).fits([10]), "nor an empty one")
check(!MacFileRead(offer: "ab", seq: 1, index: 0, offset: 0, count: (64 << 10) + 1).fits([1 << 20]), "nor one over 64 KiB")
check(MacFileRead(offer: "ab", seq: 1, index: 0, offset: 0, count: 64 << 10).fits([1 << 20]), "64 KiB is one read")
check(macFileDataPayload(seq: 0x01020304, status: 2) == [1, 2, 3, 4, 2], "an answer without bytes")
check(macFileDataPayload(seq: 5, status: 0, [9, 8]) == [0, 0, 0, 5, 0, 9, 8], "an answer with bytes")

// Keys as a real keyboard sends them; Windows file-manager keys in Finder.
check(keyboardFlags(code: 123) == 0xA00000 && keyboardFlags(code: 126) == 0xA00000, "arrows are keypad fn keys")
check(keyboardFlags(code: 117) == 0x800000 && keyboardFlags(code: 115) == 0x800000 && keyboardFlags(code: 122) == 0x800000, "forward delete, Home and F1 are fn keys")
check(keyboardFlags(code: 51) == 0 && keyboardFlags(code: 0) == 0, "Backspace and letters are not")
let kShift: UInt64 = 0x20000, kOpt: UInt64 = 0x80000, kCmd: UInt64 = 0x100000
check(finderKey(code: 117, flags: fileKeyMark, finder: true, typing: false)! == (51, kCmd), "Delete moves to the Bin")
check(finderKey(code: 117, flags: fileKeyMark | kShift, finder: true, typing: false)! == (51, kCmd | kOpt), "Shift+Delete deletes at once")
check(finderKey(code: 36, flags: fileKeyMark, finder: true, typing: false)! == (125, kCmd), "Enter opens")
check(finderKey(code: 36, flags: fileKeyMark | kOpt, finder: true, typing: false)! == (34, kCmd), "Alt+Enter shows the info")
check(finderKey(code: 120, flags: fileKeyMark, finder: true, typing: false)! == (36, 0), "F2 renames")
check(finderKey(code: 117, flags: 0, finder: true, typing: false) == nil, "an unmarked key (a Mac controller) is left alone")
check(finderKey(code: 117, flags: fileKeyMark, finder: false, typing: false) == nil, "outside Finder the key is left alone")
check(finderKey(code: 117, flags: fileKeyMark, finder: true, typing: true) == nil, "while typing a name the key is left alone")
var swaps = KeySwaps()
var down = swaps.map(code: 117, down: true, flags: fileKeyMark) { (51, kCmd) }
check(down == (51, kCmd), "a swapped key goes down as Finder's")
var up = swaps.map(code: 117, down: false, flags: 0) { (99, 0) }
check(up == (51, 0), "and up as Finder's, whatever is decided then")
up = swaps.map(code: 117, down: false, flags: 0) { (51, kCmd) }
check(up == (117, 0), "only once")
down = swaps.map(code: 117, down: true, flags: fileKeyMark | kShift) { nil }
check(down == (117, kShift), "a key left alone loses the mark")
check(modifierState(code: 55, down: true, flags: kCmd, held: 0) == (kCmd, kCmd), "⌘ held")
check(modifierState(code: 0, down: true, flags: kCmd, held: kOpt) == (kCmd, kOpt), "a letter does not change what is held")
check(modifierState(code: 55, down: false, flags: 0, held: kCmd) == (0, 0), "⌘ let go")
check(modifierState(code: 55, down: false, flags: kCmd, held: kCmd) == (0, 0), "⌘ let go even when the controller still says ⌘")
check(modifierState(code: 56, down: false, flags: kShift | kCmd, held: kShift | kCmd) == (kCmd, kCmd), "⇧ let go, ⌘ still held")
check(modifierState(code: 56, down: true, flags: 0, held: 0) == (kShift, kShift), "⇧ down is held even without its flag")
check(modifierState(code: 55, down: true, flags: kCmd | 0x800000, held: 0).held == kCmd, "only modifier flags are held")
check(isTypingRole(role: "AXTextField", subrole: nil) && isTypingRole(role: "AXGroup", subrole: "AXSearchField"), "names and search are typing")
check(!isTypingRole(role: "AXOutline", subrole: nil) && !isTypingRole(role: nil, subrole: nil), "a list of files is not")

// Finder's "Paste Remote Files".
check(numberedName("a.txt", 0) == "a.txt" && numberedName("a.txt", 1) == "a (1).txt", "a taken name gets a number before the extension")
check(numberedName("archive.tar.gz", 2) == "archive.tar (2).gz", "the last extension only")
check(numberedName(".profile", 1) == ".profile (1)" && numberedName("README", 3) == "README (3)", "no extension")
check(validPasteDestination("/Users/me/Desktop") && validPasteDestination("/Volumes/盘/文件夹"), "folders by absolute path")
check(!validPasteDestination("Desktop") && !validPasteDestination("/a\0b") && !validPasteDestination("/" + String(repeating: "a", count: 8192)), "nothing relative, with NUL or too long")
let tok = String(repeating: "A", count: 72)
check(sameToken(tok, tok), "the session's token")
check(!sameToken(String(repeating: "A", count: 71) + "B", tok) && !sameToken(String(tok.dropLast()), tok) && !sameToken("", ""), "any other is refused")

// Moving the received files into the folder, and the host's requests.
let moveRoot = FileManager.default.temporaryDirectory.appendingPathComponent("calabi-move-\(getpid())")
let moveFrom = moveRoot.appendingPathComponent("from"), moveTo = moveRoot.appendingPathComponent("to")
try? FileManager.default.createDirectory(at: moveFrom, withIntermediateDirectories: true)
try? FileManager.default.createDirectory(at: moveTo, withIntermediateDirectories: true)
FileManager.default.createFile(atPath: moveTo.appendingPathComponent("a.txt").path, contents: Data("old".utf8))
FileManager.default.createFile(atPath: moveTo.appendingPathComponent("a (1).txt").path, contents: Data("older".utf8))
FileManager.default.createFile(atPath: moveFrom.appendingPathComponent("a.txt").path, contents: Data("new".utf8), attributes: [.posixPermissions: 0o600])
let toFD = open(moveTo.path, O_RDONLY | O_DIRECTORY)
check(moveIntoFolder(moveFrom.appendingPathComponent("a.txt"), name: "a.txt", folder: toFD) == nil, "a file moves into the folder")
check((try? String(contentsOf: moveTo.appendingPathComponent("a (2).txt"), encoding: .utf8)) == "new", "under the first free name")
check((try? String(contentsOf: moveTo.appendingPathComponent("a.txt"), encoding: .utf8)) == "old", "nothing there is overwritten")
let movedMode = (try? FileManager.default.attributesOfItem(atPath: moveTo.appendingPathComponent("a (2).txt").path)[.posixPermissions] as? Int) ?? 0
check(movedMode == 0o644, "readable like a file Finder pastes")
check(moveIntoFolder(moveFrom.appendingPathComponent("gone.txt"), name: "gone.txt", folder: toFD) == "disk", "a missing file is a failure")
close(toFD)
try? FileManager.default.removeItem(at: moveRoot)

func hostRequest(_ line: String, token: String = String(repeating: "T", count: 72)) -> [String: Any]? {
    var pair: [Int32] = [0, 0]
    socketpair(AF_UNIX, SOCK_STREAM, 0, &pair)
    _ = line.utf8CString.withUnsafeBufferPointer { write(pair[1], $0.baseAddress, $0.count - 1) }
    var seen: [String] = []
    FinderMenu.serve(pair[0], token: token) { op, _ in seen.append(op); return ["ok": true, "op": op] }
    var buf = [UInt8](repeating: 0, count: 4096)
    let n = read(pair[1], &buf, buf.count)
    close(pair[1])
    return n > 0 ? (try? JSONSerialization.jsonObject(with: Data(buf[0..<n]))) as? [String: Any] : nil
}
let good = String(repeating: "T", count: 72)
check(hostRequest("{\"op\":\"catalog\",\"token\":\"\(good)\"}\n")?["op"] as? String == "catalog", "the host's request with the token is answered")
check(hostRequest("{\"op\":\"catalog\",\"token\":\"wrong\"}\n")?["ok"] as? Bool == false, "a wrong token is refused")
check(hostRequest("{\"op\":\"catalog\"}\n")?["ok"] as? Bool == false, "no token is refused")
check(hostRequest("{\"op\":\"catalog\",\"token\":\"\(good)\"}")?["ok"] as? Bool == false, "an unfinished line is refused")

// Direct download and paste_image offer modes for mobile controllers.
check(FileOffer.parse(["offer": "abc1", "files": [["name": "a.txt", "size": 5]]])?.mode == .clipboard, "missing mode defaults to clipboard")
check(FileOffer.parse(["offer": "abc2", "mode": "download", "files": [["name": "a.txt", "size": 5]]])?.mode == .download, "download mode parses")
check(FileOffer.parse(["offer": "abc3", "mode": "paste_image", "files": [["name": "img.png", "size": 5]]])?.mode == .pasteImage, "paste_image mode parses")
check(FileOffer.parse(["offer": "abc4", "mode": "unknown", "files": [["name": "a.txt", "size": 5]]])?.mode == .clipboard, "unknown mode falls back to clipboard")


// Periodic badge reveal over hardware gamma blackout (10s initial, then 5s every 60s).
var sched = BadgeRevealSchedule(initialShow: 10.0, blackDuration: 60.0, revealDuration: 5.0)
check(!sched.shouldShowBadge(now: 0.0, suppressed: true), "suppressed before unlock stays black")
check(sched.shouldShowBadge(now: 5.0, suppressed: false), "initial 10s reveal starts on unlock")
check(sched.shouldShowBadge(now: 14.9, suppressed: false), "still showing before 10s elapses")
check(!sched.shouldShowBadge(now: 15.0, suppressed: false), "enters 60s gamma blackout at 10s")
check(!sched.shouldShowBadge(now: 74.9, suppressed: false), "stays black before 60s elapses")
check(sched.shouldShowBadge(now: 75.0, suppressed: false), "reveals badge for 5s after 60s black")
check(sched.shouldShowBadge(now: 79.9, suppressed: false), "still showing inside 5s window")
check(!sched.shouldShowBadge(now: 80.0, suppressed: false), "returns to black after 5s")
check(sched.shouldShowBadge(now: 140.0, suppressed: false), "next 5s reveal starts after 60s")
check(!sched.shouldShowBadge(now: 141.0, suppressed: true), "suppression interrupts reveal immediately")
check(!sched.shouldShowBadge(now: 142.0, suppressed: false), "does not pop back up after suppression")

// On-screen lock-screen shield window detection before virtual display teardown.
check(!hasOnScreenLockWindow([
    ["kCGWindowOwnerName": "loginwindow", "kCGWindowLayer": 0, "kCGWindowAlpha": 1.0, "kCGWindowBounds": ["Width": 1920, "Height": 1080]],
    ["kCGWindowOwnerName": "loginwindow", "kCGWindowLayer": 1000, "kCGWindowAlpha": 0.4, "kCGWindowBounds": ["Width": 1920, "Height": 1080]],
    ["kCGWindowOwnerName": "loginwindow", "kCGWindowLayer": 1000, "kCGWindowAlpha": 1.0, "kCGWindowBounds": ["Width": 40, "Height": 24]],
]), "ignores normal-layer, translucent, and tiny loginwindow windows")
check(hasOnScreenLockWindow([
    ["kCGWindowOwnerName": "loginwindow", "kCGWindowLayer": 1000, "kCGWindowAlpha": 1.0, "kCGWindowBounds": ["Width": 1920, "Height": 1080]],
]), "detects opaque full-size loginwindow shield at screen-saver layer")
check(hasOnScreenLockWindow([
    ["kCGWindowOwnerName": "ScreenSaverEngine", "kCGWindowLayer": 2000, "kCGWindowAlpha": 1.0, "kCGWindowBounds": ["Width": 1440, "Height": 900]],
]), "detects ScreenSaverEngine shield window")

// Phase 1 V2 video header layout, VideoSelectConfig parsing, and monotonic GenerationCounter.
let v2Hdr = encodeVideoV2Payload(display: 0x11223344, sequence: 0x55667788, ptsUs: 0x0102030405060708, isKey: true, codecID: VideoCodec.hevc.codecID, generation: 0x10203040, data: [0xde, 0xad])
check(v2Hdr.count == 26, "V2 video payload is 24-byte header + data")
check(Array(v2Hdr[0..<4]) == [0x11, 0x22, 0x33, 0x44], "V2 display_id BE")
check(Array(v2Hdr[4..<8]) == [0x55, 0x66, 0x77, 0x88], "V2 sequence BE")
check(Array(v2Hdr[8..<16]) == [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08], "V2 pts_us BE")
check(v2Hdr[16] == 0x01, "V2 flags only sets bit 0 for keyframe")
check(v2Hdr[17] == 0x02, "V2 codec_id for HEVC is 2")
check(v2Hdr[18] == 0x00 && v2Hdr[19] == 0x00, "V2 reserved is zero")
check(Array(v2Hdr[20..<24]) == [0x10, 0x20, 0x30, 0x40], "V2 generation BE")
check(Array(v2Hdr[24..<26]) == [0xde, 0xad], "V2 payload bytes follow offset 24")

var gc = GenerationCounter()
check(gc.next() == 1, "generation starts at 1")
check(gc.next() == 2, "generation increments monotonically")
check(gc.next(minGeneration: 5) == 5, "generation jumps to minGeneration when higher")
check(gc.next(minGeneration: 2) == 6, "generation never moves backwards")

let selOK = VideoSelectConfig.parse([
    "codec": "hevc", "profile": "main", "min_generation": 3, "fps": 60,
    "bitrate": 5_000_000, "max_edge": 2560, "keyframe_seconds": 10.0, "low_latency": true,
])
check(selOK != nil && selOK?.codec == .hevc && selOK?.minGeneration == 3, "valid HEVC VideoSelectConfig parses")
check(VideoSelectConfig.parse(["codec": "hevc", "profile": "high"]) == nil, "HEVC high profile rejected")
check(VideoSelectConfig.parse(["codec": "av1", "profile": "main"]) == nil, "AV1 not accepted by Phase 1 Mac capture")

check(captureRetryDelay(failures: 0) < 1 && captureRetryDelay(failures: 1) == 2 && captureRetryDelay(failures: 9) == 2, "only the first retry of a capture is quick")
check(lidKeepsScreensDark(lidShut: true, realScreensAwake: [false], virtualInUse: false)
    && lidKeepsScreensDark(lidShut: true, realScreensAwake: [], virtualInUse: false), "a shut lid with no lit screen shows nothing")
check(!lidKeepsScreensDark(lidShut: true, realScreensAwake: [false, true], virtualInUse: false), "a shut lid with a lit external screen is fine")
check(!lidKeepsScreensDark(lidShut: false, realScreensAwake: [false], virtualInUse: false), "a sleeping screen with the lid open can still wake")
check(!lidKeepsScreensDark(lidShut: true, realScreensAwake: [false], virtualInUse: true), "a lid shut during the session keeps the virtual display")
check(errorName(NSError(domain: "com.example.Stream", code: -3801, userInfo: [NSLocalizedDescriptionKey: "用户拒绝"])) == "com.example.Stream -3801", "an error is named without the system's text")

if failures == 0 { print("all guard logic tests passed") } else { print("\(failures) failure(s)"); exit(1) }
