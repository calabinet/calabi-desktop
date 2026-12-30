import AppKit

/// The pointer's shape. The picture is captured without the
/// pointer, and the guard hides it on the Mac; the controller draws its own pointer in this shape, so it
/// moves with the hand instead of trailing a picture behind. Read from the system each tick and sent
/// only when it changed.
enum CursorShape {
    private static var last: [UInt8]?

    /// The frame payload when the shape changed since the last call, else nil:
    /// u16 width, u16 height (pixels), u16 hot spot x, u16 hot spot y (pixels),
    /// u16 pixels per point x 100, then width x height RGBA (not premultiplied), all big endian.
    static func changed() -> [UInt8]? {
        guard let payload = current(), payload != last else { return nil }
        last = payload
        return payload
    }

    /// True when the system cursor is currently the standard text I-Beam cursor.
    static func isIBeam() -> Bool {
        let check: () -> Bool = {
            guard let cur = NSCursor.currentSystem else { return false }
            let ibeam = NSCursor.iBeam
            return cur.hotSpot == ibeam.hotSpot && cur.image.size == ibeam.image.size
                && cur.image.tiffRepresentation == ibeam.image.tiffRepresentation
        }
        return Thread.isMainThread ? check() : DispatchQueue.main.sync(execute: check)
    }

    static func current() -> [UInt8]? {
        guard let cursor = NSCursor.currentSystem else { return nil }
        let size = cursor.image.size
        guard size.width >= 1, size.height >= 1 else { return nil }
        // Twice the point size keeps it sharp on a high density screen; 128 pixels is what a browser takes.
        let scale = min(2.0, 128.0 / Double(max(size.width, size.height)))
        let w = max(1, Int((Double(size.width) * scale).rounded())), h = max(1, Int((Double(size.height) * scale).rounded()))
        var cg = NSRect(x: 0, y: 0, width: size.width, height: size.height)
        guard let image = cursor.image.cgImage(forProposedRect: &cg, context: nil, hints: nil),
              let ctx = CGContext(data: nil, width: w, height: h, bitsPerComponent: 8, bytesPerRow: w * 4,
                                  space: CGColorSpace(name: CGColorSpace.sRGB)!,
                                  bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue)
        else { return nil }
        ctx.interpolationQuality = .high
        ctx.draw(image, in: CGRect(x: 0, y: 0, width: w, height: h))
        guard let data = ctx.data else { return nil }
        let px = data.bindMemory(to: UInt8.self, capacity: w * h * 4)
        var out = [UInt8](); out.reserveCapacity(10 + w * h * 4)
        func u16(_ v: Int) { let c = UInt16(clamping: max(0, v)); out += [UInt8(c >> 8), UInt8(c & 0xFF)] }
        let hx = min(w - 1, Int((Double(cursor.hotSpot.x) * scale).rounded()))
        let hy = min(h - 1, Int((Double(cursor.hotSpot.y) * scale).rounded()))
        u16(w); u16(h); u16(hx); u16(hy); u16(Int((scale * 100).rounded()))
        for i in 0..<(w * h) {
            let r = Int(px[i * 4]), g = Int(px[i * 4 + 1]), b = Int(px[i * 4 + 2]), a = Int(px[i * 4 + 3])
            if a == 0 { out += [0, 0, 0, 0]; continue }
            out += [UInt8(min(255, r * 255 / a)), UInt8(min(255, g * 255 / a)), UInt8(min(255, b * 255 / a)), UInt8(a)]
        }
        return out
    }
}
