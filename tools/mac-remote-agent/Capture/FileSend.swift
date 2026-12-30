import Foundation

// Files copied in Finder, pasted on the controller. When they are copied
// only their names and sizes go; the controller asks for the bytes, 64 KiB at a time, when its
// Explorer pastes. A file that changed since it was copied is not read. Only the last copy is kept.
// Runs on the main queue. Paths, names and contents are never logged.
final class FileSender {
    /// Where to send a frame (type, payload).
    var send: ((UInt8, [UInt8]) -> Void)?

    private struct Source { var url: URL; var size: Int64; var mtime: timespec; var dev: dev_t; var ino: ino_t }
    private var offer: String?
    private var sources: [Source] = []
    private var fds: [Int: Int32] = [:]

    private func sendJSON(_ object: [String: Any]) {
        let data = (try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys])) ?? Data("{}".utf8)
        send?(CaptureToDaemon.macFileOffer, [UInt8](data))
    }

    /// Finder copied these: offer them, or say why not.
    func copied(_ urls: [URL]) {
        drop()
        var infos: [LocalFileInfo?] = []
        var found: [Source] = []
        for url in urls {
            var st = stat()
            guard url.isFileURL, stat(url.path, &st) == 0 else { infos.append(nil); continue }
            let isFile = st.st_mode & S_IFMT == S_IFREG
            // Names as Windows expects them (composed), not as the Mac stores them.
            infos.append(LocalFileInfo(name: url.lastPathComponent.precomposedStringWithCanonicalMapping, size: Int64(st.st_size), isFile: isFile))
            found.append(Source(url: url, size: Int64(st.st_size), mtime: st.st_mtimespec, dev: st.st_dev, ino: st.st_ino))
        }
        if let refused = checkMacOffer(infos) {
            agentLog("files copied on the Mac cannot go to the controller: \(refused.rawValue)")
            sendJSON(["refused": refused.rawValue])
            return
        }
        var bytes = [UInt8](repeating: 0, count: 12)
        _ = SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes)
        let id = bytes.map { String(format: "%02x", $0) }.joined()
        offer = id
        sources = found
        sendJSON(["offer": id, "files": zip(infos, found).map { ["name": $0.0!.name, "size": $0.1.size] }])
    }

    /// Something else was copied after the files: they can no longer be pasted.
    func cleared() {
        guard offer != nil else { return }
        drop()
        sendJSON(["clear": true])
    }

    /// One read of the controller's. While the Mac is locked nothing is read.
    func read(_ json: [String: Any], locked: Bool) {
        guard let r = MacFileRead.parse(json) else { return }
        guard let id = offer, r.offer == id, !locked else { answer(r.seq, 2); return }
        guard r.fits(sources.map(\.size)), let fd = open(r.index) else { answer(r.seq, 1); return }
        var bytes = [UInt8](repeating: 0, count: r.count)
        let n = bytes.withUnsafeMutableBytes { pread(fd, $0.baseAddress, r.count, off_t(r.offset)) }
        guard n == r.count else { answer(r.seq, 1); return }
        send?(CaptureToDaemon.macFileData, macFileDataPayload(seq: r.seq, status: 0, bytes))
    }

    private func answer(_ seq: UInt32, _ status: UInt8) {
        send?(CaptureToDaemon.macFileData, macFileDataPayload(seq: seq, status: status))
    }

    /// The file, opened once, while it is still the one that was copied (same file, size and time).
    private func open(_ index: Int) -> Int32? {
        let s = sources[index]
        let fd: Int32
        if let kept = fds[index] { fd = kept } else {
            fd = Darwin.open(s.url.path, O_RDONLY | O_CLOEXEC)
            guard fd >= 0 else { return nil }
            fds[index] = fd
        }
        var st = stat()
        guard fstat(fd, &st) == 0, st.st_dev == s.dev, st.st_ino == s.ino, Int64(st.st_size) == s.size,
              st.st_mtimespec.tv_sec == s.mtime.tv_sec, st.st_mtimespec.tv_nsec == s.mtime.tv_nsec else { return nil }
        return fd
    }

    /// Forgets the offer and closes its files (also at the session's end).
    func drop() {
        for fd in fds.values { close(fd) }
        fds = [:]
        offer = nil
        sources = []
    }
}
