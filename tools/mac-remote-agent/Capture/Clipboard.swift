import AppKit

// Clipboard text between the Mac and the controller, and files copied
// in Finder. Runs on the main queue. The text, file names and paths are never logged.
enum ClipboardBridge {
    private static var sync = ClipboardSync()

    enum Change {
        /// Files copied in Finder, when this session copies files.
        case files([URL])
        /// PNG image copied on the Mac (e.g. screenshot).
        case image([UInt8])
        /// Something else: the text to send, or nil when there is none to send.
        case text([UInt8]?)
    }

    /// What the Mac newly copied, if anything changed.
    static func poll(locked: Bool, files: Bool) -> Change? {
        let pb = NSPasteboard.general
        guard sync.changed(count: pb.changeCount, locked: locked) else { return nil }
        guard !clipboardKeptLocal(types: (pb.types ?? []).map(\.rawValue)) else { return .text(nil) }
        if files, let urls = pb.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL], !urls.isEmpty {
            sync.forgetText()
            return .files(urls)
        }
        if let str = pb.string(forType: .string), !str.isEmpty {
            return .text(sync.outgoing(Array(str.utf8)))
        }
        if let png = readPNG(from: pb), let out = sync.outgoingImage(png) {
            return .image(out)
        }
        return .text(nil)
    }

    private static func readPNG(from pb: NSPasteboard) -> [UInt8]? {
        if let data = pb.data(forType: .png), data.count <= ClipboardSync.imageLimit {
            return Array(data)
        }
        if let tiff = pb.data(forType: .tiff),
           let rep = NSBitmapImageRep(data: tiff),
           let png = rep.representation(using: .png, properties: [:]),
           png.count <= ClipboardSync.imageLimit {
            return Array(png)
        }
        return nil
    }

    /// Puts the controller's text on the Mac's clipboard.
    static func put(_ payload: [UInt8], locked: Bool) {
        guard let text = String(bytes: payload, encoding: .utf8), sync.incoming(payload, locked: locked) else { return }
        let pb = NSPasteboard.general
        pb.clearContents()
        if !pb.setString(text, forType: .string) { agentLog("could not put the controller's text on the clipboard") }
        sync.wrote(count: pb.changeCount)
    }

    /// Puts the controller's PNG image on the Mac's clipboard (both PNG and TIFF for AppKit + Electron compatibility).
    static func putImage(_ payload: [UInt8], locked: Bool) {
        guard sync.incomingImage(payload, locked: locked) else { return }
        let data = Data(payload)
        let tiff = NSImage(data: data)?.tiffRepresentation
        let pb = NSPasteboard.general
        pb.clearContents()
        var types: [NSPasteboard.PasteboardType] = [.png]
        if tiff != nil { types.append(.tiff) }
        pb.declareTypes(types, owner: nil)
        let ok = pb.setData(data, forType: .png)
        if let tiff { _ = pb.setData(tiff, forType: .tiff) }
        if !ok { agentLog("could not put the controller's image on the clipboard") }
        sync.wrote(count: pb.changeCount)
    }

    /// Notes a pasteboard change this process made itself (received files), so it is not sent back.
    static func noteOwnWrite() { sync.wrote(count: NSPasteboard.general.changeCount) }

    /// How the system treats this process reading other apps' clipboard (macOS 15.4 and later; -1 before):
    /// 0 default, 1 ask, 2 always allow, 3 always deny. Reported so a privacy prompt can be told apart.
    static var access: Int {
        if #available(macOS 15.4, *) { return NSPasteboard.general.accessBehavior.rawValue }
        return -1
    }
}
