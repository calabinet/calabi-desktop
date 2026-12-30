import AppKit

// Files copied on the controller, pasted on the Mac. The controller sends
// only the list; when its ⌘V arrives the files are fetched into a private folder of this session,
// put on the pasteboard as real files, and then the ⌘V is passed on, so Finder copies them to
// where it is pasting. Finder cannot paste files that do not exist yet. While they come, the
// Calabi progress window shows each file and can cancel. The pasteboard also carries the
// offer's mark, so Finder's context menu offers Calabi's "Paste Remote Files": that fetches them
// the same way and moves them into the folder clicked. Runs on the main queue. File names
// and contents are never logged.
final class FileReceiver {
    /// Where to tell the controller about a read or the state; the Injector to pass the ⌘V on.
    var sendRead: ((FileReadPlan.Read, String) -> Void)?
    var sendState: (([String: Any]) -> Void)?
    var injectPaste: (() -> Void)?
    /// The screen being controlled, where the progress window goes.
    var display: () -> CGDirectDisplayID = { CGMainDisplayID() }

    private let window = FileProgressWindow()
    private var progress: ReceiveProgress?

    private var offer: FileOffer?
    private var gate = PasteGate()
    private var plan: FileReadPlan?
    private var batch: URL?
    private var fds: [Int32] = []
    private var lastData = Date()
    private var lastReport = Date.distantPast
    private var kept: [(dir: URL, bytes: Int64)] = []   // received batches, oldest first
    /// The folder Finder's menu or direct download pastes into, while one is being received for it.
    private var folder: Int32 = -1
    /// Whether to keep `offer` after moving into `folder` (true for Finder menu, false for direct download).
    private var keepOfferAfterFolder = false
    /// Files being moved into that folder (off the main queue).
    private var moving = false
    /// The pasteboard's change count when it got the offer's mark.
    private var marked = -1

    static let markType = NSPasteboard.PasteboardType("net.calabi.mesh-file-offer")
    static let markLocaleType = NSPasteboard.PasteboardType("net.calabi.mesh-file-offer-locale")

    init() {
        window.onCancel = { [weak self] in self?.cancelHere() }
    }

    /// Cancel in the progress window: nothing is pasted and what came is deleted.
    private func cancelHere() {
        guard plan != nil else { return }
        // Pasting from Finder's menu can be done again: the offer stays.
        let kept = (folder >= 0 && keepOfferAfterFolder) ? offer : nil
        fail("cancelled", report: true)
        if kept != nil { offer = kept }
    }

    static var root: URL {
        FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Calabi/remote-paste", isDirectory: true)
    }

    /// A new offer replaces the last one; one being received stops. Its mark goes on the pasteboard
    /// (not while the Mac is locked), in place of what was copied there, as copied text does.
    /// Direct `download` (save to ~/Downloads/Calabi) and `paste_image` (put PNG on pasteboard and
    /// inject ⌘V) start receiving immediately without waiting for a local paste gesture.
    func take(offer json: [String: Any], locked: Bool) {
        guard let next = FileOffer.parse(json) else { agentLog("a file offer broke the rules; ignored"); return }
        if plan != nil { fail("replaced", report: true) }
        offer = next
        if next.mode == .download {
            guard !locked, !moving else {
                offer = nil
                sendState?(["offer": next.id, "state": "failed", "reason": locked ? "locked" : "busy"])
                return
            }
            guard let dirFd = openDownloadsCalabiFolder() else {
                offer = nil
                sendState?(["offer": next.id, "state": "failed", "reason": "disk"])
                return
            }
            folder = dirFd
            keepOfferAfterFolder = false
            start(showWindow: true)
            return
        }
        if next.mode == .pasteImage {
            guard !locked, !moving else {
                offer = nil
                sendState?(["offer": next.id, "state": "failed", "reason": locked ? "locked" : "busy"])
                return
            }
            start(showWindow: false)
            return
        }
        guard !locked, !moving else { return }
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(next.id, forType: FileReceiver.markType)
        pb.setString(FileProgressWindow.localeCode(), forType: FileReceiver.markLocaleType)
        ClipboardBridge.noteOwnWrite()
        marked = pb.changeCount
    }

    private func openDownloadsCalabiFolder() -> Int32? {
        guard let downloads = FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask).first else { return nil }
        let target = downloads.appendingPathComponent("Calabi", isDirectory: true)
        do {
            try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
        } catch {
            agentLog("could not create Downloads/Calabi: \(error.localizedDescription)")
            return nil
        }
        let fd = open(target.path, O_RDONLY | O_DIRECTORY | O_CLOEXEC)
        return fd >= 0 ? fd : nil
    }

    /// The controller cancelled, or turned files off: the mark goes too, if it is still there.
    func cancel(_ json: [String: Any]) {
        guard let id = json["offer"] as? String, id == offer?.id else { return }
        if plan != nil { fail("cancelled", report: true) }
        offer = nil
        let pb = NSPasteboard.general
        if pb.changeCount == marked {
            pb.clearContents()
            ClipboardBridge.noteOwnWrite()
        }
        marked = -1
    }

    /// The controller copied something else (text): an offer not being received yet is dropped, so
    /// a later ⌘V pastes that instead of old files.
    func dropWaiting() {
        guard plan == nil && !moving else { return }
        let droppedId = offer?.id
        offer = nil
        let pb = NSPasteboard.general
        if pb.changeCount == marked || (droppedId != nil && pb.string(forType: FileReceiver.markType) == droppedId) {
            pb.clearContents()
            ClipboardBridge.noteOwnWrite()
        }
        marked = -1
    }

    /// Finder's menu asked to paste the offer `id` into the folder open as `dir` (which this takes),
    /// or `dir < 0` when TCC denied opening the target folder directly (falls back to cache + ⌘V).
    /// False when that offer is not the one marked on the pasteboard, or files are on their way.
    func paste(offer id: String, into dir: Int32, locked: Bool) -> Bool {
        let pb = NSPasteboard.general
        let mark = pb.string(forType: FileReceiver.markType)
        guard let offer = offer, offer.id == id, plan == nil, !moving, !locked, mark == id else {
            agentLog("Finder menu paste rejected: hasOffer=\(self.offer != nil) match=\(self.offer?.id == id) busy=\(plan != nil || moving) locked=\(locked) markMatch=\(mark == id)")
            if dir >= 0 { close(dir) }
            return false
        }
        folder = dir
        keepOfferAfterFolder = dir >= 0
        start(showWindow: true)
        return true
    }

    /// Whether the controller's key event is used up here instead of being typed.
    func intercepts(_ e: InputEvent, locked: Bool) -> Bool {
        switch gate.decide(e, waiting: offer != nil && plan == nil && !moving, busy: plan != nil || moving, locked: locked) {
        case .pass: return false
        case .swallow: return true
        case .hold: start(showWindow: true); return true
        }
    }

    private func start(showWindow: Bool) {
        guard let offer = offer else { return }
        if showWindow {
            progress = ReceiveProgress(names: offer.files.map(\.name), sizes: offer.files.map(\.size))
            window.show(progress!, display: display())
        } else {
            progress = nil
        }
        guard let drop = batchesToDrop(kept: kept.map(\.bytes), adding: offer.total) else { return }
        for old in kept.prefix(drop) { try? FileManager.default.removeItem(at: old.dir) }
        kept.removeFirst(drop)
        do {
            try FileManager.default.createDirectory(at: FileReceiver.root, withIntermediateDirectories: true,
                                                    attributes: [.posixPermissions: 0o700])
            var template = Array(FileReceiver.root.appendingPathComponent("batch-XXXXXX").path.utf8CString)
            guard let made = mkdtemp(&template) else { throw POSIXError(.EIO) }
            let dir = URL(fileURLWithPath: String(cString: made), isDirectory: true)
            batch = dir
            for entry in offer.files {
                // Exclusive create: never write into something that is already there.
                let fd = open(dir.appendingPathComponent(entry.name).path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0o600)
                guard fd >= 0 else { throw POSIXError(.EEXIST) }
                fds.append(fd)
            }
        } catch {
            fail("disk", report: true)
            return
        }
        plan = FileReadPlan(sizes: offer.files.map(\.size))
        lastData = Date()
        report("receiving", force: true)
        pump()
    }

    private func pump() {
        guard var p = plan, let offer = offer else { return }
        let reads = p.next()
        plan = p
        for r in reads { sendRead?(r, offer.id) }
        if p.complete { finish() }
    }

    /// One answer from the controller: u32 request number, u8 status, the bytes.
    func data(_ payload: [UInt8]) {
        guard var p = plan, payload.count >= 5 else { return }
        let seq = payload[0..<4].reduce(UInt32(0)) { $0 << 8 | UInt32($1) }
        guard payload[4] == 0 else {
            if p.pending[seq] != nil { fail("source", report: true) }
            return
        }
        let bytes = payload.count - 5
        guard let r = p.take(seq: seq, count: bytes) else { return }
        plan = p
        let written = payload.withUnsafeBufferPointer { buf in
            pwrite(fds[r.index], buf.baseAddress! + 5, bytes, off_t(r.offset))
        }
        guard written == bytes else { fail(errno == ENOSPC ? "full" : "disk", report: true); return }
        progress?.add(index: r.index, bytes: Int64(bytes))
        if let p = progress { window.update(p) }
        lastData = Date()
        report("receiving", force: false)
        pump()
    }

    private func finish() {
        guard let offer = offer, let dir = batch else { return }
        for fd in fds { close(fd) }
        fds = []
        if folder >= 0 { finishInFolder(offer, from: dir); return }
        if offer.mode == .pasteImage {
            finishPasteImage(offer, from: dir)
            return
        }
        let urls = offer.files.map { dir.appendingPathComponent($0.name) as NSURL }
        let pb = NSPasteboard.general
        pb.clearContents()
        let ok = pb.writeObjects(urls)
        ClipboardBridge.noteOwnWrite()
        kept.append((dir, offer.total))
        batch = nil
        plan = nil
        self.offer = nil
        end(ok ? .done : .failed("pasteboard"))
        if !ok {
            agentLog("could not put the received files on the pasteboard")
            sendState?(["offer": offer.id, "state": "failed", "reason": "pasteboard"])
            return
        }
        sendState?(["offer": offer.id, "state": "done", "done": offer.total, "total": offer.total])
        injectPaste?()
    }

    /// Puts the received image bytes directly onto NSPasteboard as PNG (or TIFF fallback) and injects ⌘V.
    private func finishPasteImage(_ offer: FileOffer, from dir: URL) {
        defer { try? FileManager.default.removeItem(at: dir) }
        batch = nil
        plan = nil
        self.offer = nil
        guard let first = offer.files.first,
              let data = try? Data(contentsOf: dir.appendingPathComponent(first.name)),
              !data.isEmpty else {
            sendState?(["offer": offer.id, "state": "failed", "reason": "disk"])
            return
        }
        let pb = NSPasteboard.general
        pb.clearContents()
        var ok = pb.setData(data, forType: .png)
        if !ok, let img = NSImage(data: data), let tiff = img.tiffRepresentation {
            ok = pb.setData(tiff, forType: .tiff)
        }
        ClipboardBridge.noteOwnWrite()
        if !ok {
            agentLog("could not put the controller's image on the pasteboard")
            sendState?(["offer": offer.id, "state": "failed", "reason": "pasteboard"])
            return
        }
        sendState?(["offer": offer.id, "state": "done", "done": offer.total, "total": offer.total])
        injectPaste?()
    }

    /// Moves the received files into the folder of Finder's menu or ~/Downloads/Calabi, a name
    /// already there getting " (1)", " (2)" ….
    private func finishInFolder(_ offer: FileOffer, from dir: URL) {
        let into = folder
        let keepOffer = keepOfferAfterFolder
        folder = -1
        keepOfferAfterFolder = false
        batch = nil
        plan = nil
        if !keepOffer { self.offer = nil }
        moving = true
        let names = offer.files.map(\.name)
        DispatchQueue.global(qos: .userInitiated).async {
            var failure: String?
            var savedNames: [String] = []
            for name in names {
                let res = moveIntoFolderNamed(dir.appendingPathComponent(name), name: name, folder: into)
                if let reason = res.error { failure = reason; break }
                if let saved = res.saved { savedNames.append(saved) }
            }
            close(into)
            try? FileManager.default.removeItem(at: dir)
            DispatchQueue.main.async { [self] in
                moving = false
                if let reason = failure {
                    agentLog("receiving files stopped: \(reason)")
                    end(.failed(reason))
                    sendState?(["offer": offer.id, "state": "failed", "reason": reason])
                } else {
                    end(.done)
                    var state: [String: Any] = ["offer": offer.id, "state": "done", "done": offer.total, "total": offer.total]
                    if let first = savedNames.first { state["saved_name"] = first }
                    sendState?(state)
                }
            }
        }
    }

    private func report(_ state: String, force: Bool) {
        guard let offer = offer, let p = plan else { return }
        let now = Date()
        guard force || now.timeIntervalSince(lastReport) >= 0.25 else { return }
        lastReport = now
        sendState?(["offer": offer.id, "state": state, "done": p.received, "total": p.total])
    }

    /// Ends the batch being received and deletes what of it was written.
    private func fail(_ reason: String, report: Bool) {
        let id = offer?.id
        end(reason == "cancelled" ? .cancelled : .failed(reason))
        for fd in fds { close(fd) }
        fds = []
        if let dir = batch { try? FileManager.default.removeItem(at: dir) }
        if folder >= 0 { close(folder); folder = -1 }
        batch = nil
        plan = nil
        if reason != "replaced" { offer = nil }
        if reason != "cancelled" && reason != "replaced" { agentLog("receiving files stopped: \(reason)") }
        if report, let id = id {
            sendState?(["offer": id, "state": reason == "cancelled" || reason == "replaced" ? "cancelled" : "failed", "reason": reason])
        }
    }

    /// The progress window keeps showing how the batch ended until it is closed.
    private func end(_ outcome: ReceiveOutcome) {
        guard var p = progress else { return }
        p.end(outcome)
        window.update(p)
        progress = nil
    }

    /// Called every second: a controller that stops answering, or a Mac that locks, ends the batch.
    func tick(locked: Bool) {
        guard plan != nil else { return }
        if locked { fail("locked", report: true) } else if Date().timeIntervalSince(lastData) > 15 { fail("timeout", report: true) }
    }

    /// Session end, and process start (a process that crashed left its batches).
    static func removeAll() {
        try? FileManager.default.removeItem(at: root)
    }
}
