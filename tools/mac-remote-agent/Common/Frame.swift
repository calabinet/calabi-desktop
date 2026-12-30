import Foundation

// Binary frames between the daemon and the capture process:
//   [1 byte type][4 bytes payload length, big endian][payload]
// Control payloads are JSON; video and input are compact binary.

enum DaemonToCapture {
    static let config: UInt8 = 1          // JSON
    static let selectDisplay: UInt8 = 2   // JSON {"id":n}
    static let keyframe: UInt8 = 3        // empty
    static let excludePid: UInt8 = 4      // JSON {"pid":n}
    static let input: UInt8 = 5           // binary, see parseInput
    static let unlock: UInt8 = 6          // UTF-8 password, never logged
    static let ping: UInt8 = 7            // empty
    static let bye: UInt8 = 8             // empty
    static let virtualDisplay: UInt8 = 11 // JSON {"w":n,"h":n,"scale":n} (pixels, percent) or {"off":true}
    static let displayMode: UInt8 = 10    // JSON {"id":n,"w":n,"h":n}: the display's "looks like" size
    static let clipboard: UInt8 = 12      // UTF-8 text the controller copied
    static let audio: UInt8 = 13          // JSON {"on":true}: send the Mac's sound and silence it here; from the daemon only
    static let fileOffer: UInt8 = 14      // JSON {"offer","files":[{"name","size"}]}: files copied on the controller
    static let fileData: UInt8 = 15       // u32 request number, u8 status (0 ok), the bytes
    static let fileCancel: UInt8 = 16     // JSON {"offer"}
    static let macFileRead: UInt8 = 17    // JSON {"offer","seq","index","offset","count"}: part of a file copied here
    static let filesOn: UInt8 = 18        // JSON {"on":true}: this session copies files; from the daemon only
    static let videoSelect: UInt8 = 24    // JSON TypeVideoSelect: daemon -> capture ONLY
    static let clipboardImage: UInt8 = 25 // PNG bytes the controller copied (screenshot/image)
}

enum CaptureToDaemon {
    static let hello: UInt8 = 101         // JSON
    static let displays: UInt8 = 102      // JSON
    static let video: UInt8 = 103         // u32 display, u32 seq, u64 pts (microseconds), u8 flags (1 = key frame), Annex B data
    static let unlockResult: UInt8 = 104  // JSON
    static let error: UInt8 = 105         // JSON {"code":..,"detail":..}
    static let stats: UInt8 = 106         // JSON
    static let pong: UInt8 = 107          // empty
    static let cursor: UInt8 = 108        // the pointer's shape, see CursorShape (sent when it changes)
    static let audio: UInt8 = 109         // u64 pts (microseconds), then one AAC-LC access unit
    static let clipboard: UInt8 = 110     // UTF-8 text copied on the Mac
    static let audioState: UInt8 = 111    // JSON {"state":"on"|"unsupported"|"failed", ...}
    static let fileRead: UInt8 = 112      // JSON {"offer","seq","index","offset","count"}
    static let fileState: UInt8 = 113     // JSON {"offer","state","done","total","reason"}
    static let macFileOffer: UInt8 = 114  // JSON {"offer","files":[{"name","size"}]}, {"refused":..} or {"clear":true}
    static let macFileData: UInt8 = 115   // u32 request number, u8 status (0 ok, 1 changed/unreadable, 2 offer gone), the bytes
    static let videoConfig: UInt8 = 116   // JSON TypeVideoConfig
    static let videoV2: UInt8 = 117       // 24-byte V2 header + encoded frame payload
    static let clipboardImage: UInt8 = 118 // PNG bytes copied on the Mac (screenshot/image)
}

enum VideoCodec: String, Equatable {
    case h264
    case hevc
    case av1

    var codecID: UInt8 {
        switch self {
        case .h264: return 1
        case .hevc: return 2
        case .av1:  return 3
        }
    }

    init?(name: String) {
        self.init(rawValue: name)
    }
}

/// Encodes the legacy 17-byte V1 video header + Annex B data (TypeVideo = 103).
func encodeVideoV1Payload(display: UInt32, sequence: UInt32, ptsUs: UInt64, isKey: Bool, data: [UInt8]) -> [UInt8] {
    var out = [UInt8]()
    out.reserveCapacity(17 + data.count)
    func be(_ v: UInt64, _ n: Int) {
        for i in 0..<n { out.append(UInt8((v >> UInt64(8 * (n - 1 - i))) & 0xFF)) }
    }
    be(UInt64(display), 4)
    be(UInt64(sequence), 4)
    be(ptsUs, 8)
    out.append(isKey ? 1 : 0)
    out += data
    return out
}

/// Encodes the frozen 24-byte V2 video header + encoded data (TypeVideoV2 = 117):
///   [0..4]   display_id (u32 BE)
///   [4..8]   sequence   (u32 BE)
///   [8..16]  pts_us     (u64 BE)
///   [16]     flags      (u8, bit 0 = keyframe, bits 1..7 = 0)
///   [17]     codec_id   (u8, 1=h264, 2=hevc, 3=av1)
///   [18..20] reserved   (u16 BE = 0)
///   [20..24] generation (u32 BE, >= 1)
func encodeVideoV2Payload(display: UInt32, sequence: UInt32, ptsUs: UInt64, isKey: Bool, codecID: UInt8, generation: UInt32, data: [UInt8]) -> [UInt8] {
    var out = [UInt8]()
    out.reserveCapacity(24 + data.count)
    func be(_ v: UInt64, _ n: Int) {
        for i in 0..<n { out.append(UInt8((v >> UInt64(8 * (n - 1 - i))) & 0xFF)) }
    }
    be(UInt64(display), 4)
    be(UInt64(sequence), 4)
    be(ptsUs, 8)
    out.append(isKey ? 1 : 0)
    out.append(codecID)
    out.append(0)
    out.append(0)
    be(UInt64(generation), 4)
    out += data
    return out
}

let maxFramePayload = 16 << 20

func encodeFrame(_ type: UInt8, _ payload: [UInt8] = []) -> [UInt8] {
    var out: [UInt8] = [type]
    let n = UInt32(payload.count)
    out += [UInt8(n >> 24), UInt8((n >> 16) & 0xFF), UInt8((n >> 8) & 0xFF), UInt8(n & 0xFF)]
    out += payload
    return out
}

func encodeJSONFrame(_ type: UInt8, _ object: [String: Any]) -> [UInt8] {
    let data = (try? JSONSerialization.data(withJSONObject: object, options: [.sortedKeys])) ?? Data("{}".utf8)
    return encodeFrame(type, [UInt8](data))
}

/// Accumulates bytes and hands out whole frames. A length above `maxFramePayload` marks the
/// stream as broken; the caller must drop the connection.
struct FrameDecoder {
    private var buffer: [UInt8] = []
    private(set) var broken = false

    mutating func append(_ bytes: [UInt8]) { if !broken { buffer += bytes } }

    mutating func next() -> (type: UInt8, payload: [UInt8])? {
        guard !broken, buffer.count >= 5 else { return nil }
        let n = (Int(buffer[1]) << 24) | (Int(buffer[2]) << 16) | (Int(buffer[3]) << 8) | Int(buffer[4])
        if n > maxFramePayload { broken = true; buffer.removeAll(); return nil }
        guard buffer.count >= 5 + n else { return nil }
        let frame = (type: buffer[0], payload: Array(buffer[5..<(5 + n)]))
        buffer.removeSubrange(0..<(5 + n))
        return frame
    }
}
