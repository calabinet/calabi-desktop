import Foundation
import VideoToolbox

/// Unified video encoder interface for calabi-capture (H.264 / HEVC; AV1 reserved).
/// Callbacks capture the encoder's immutable generation, codecID, and displayID by value
/// so late async VideoToolbox callbacks from invalidated encoders can never leak into a
/// newer generation.
protocol VideoEncoder: AnyObject {
    var codec: VideoCodec { get }
    var profile: String { get }
    var width: Int { get }
    var height: Int { get }
    var generation: UInt32 { get }
    var displayID: UInt32 { get }
    /// (annexB, isKey, ptsUs, generation, codecID, displayID)
    var onFrame: (([UInt8], Bool, UInt64, UInt32, UInt8, UInt32) -> Void)? { get set }
    /// (generation)
    var onDropped: ((UInt32) -> Void)? { get set }
    func setBitrate(_ bitrate: Int)
    func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, forceKey: Bool)
    func invalidate()
}

/// Hardware VideoToolbox encoder producing Annex B access units:
/// - H.264: SPS + PPS in front of key frames
/// - HEVC:  VPS + SPS + PPS in front of key frames
final class VideoToolboxEncoder: VideoEncoder {
    private var session: VTCompressionSession?
    let codec: VideoCodec
    let profile: String
    let width: Int
    let height: Int
    let generation: UInt32
    let displayID: UInt32

    var onFrame: (([UInt8], Bool, UInt64, UInt32, UInt8, UInt32) -> Void)?
    var onDropped: ((UInt32) -> Void)?

    /// Probes real hardware encoders via VTCopyVideoEncoderList so CaptureHello advertises
    /// only codecs backed by verified hardware acceleration (H.264 and HEVC Main; AV1 not advertised).
    static func probeHardwareEncoders() -> [[String: Any]] {
        var hasHEVCHW = false
        var hasH264HW = false

        var listCF: CFArray?
        if VTCopyVideoEncoderList(nil, &listCF) == noErr,
           let entries = listCF as? [[String: Any]] {
            for entry in entries {
                let codecType = (entry[kVTVideoEncoderList_CodecType as String] as? NSNumber)?.uint32Value ?? 0
                let isHW = (entry[kVTVideoEncoderList_IsHardwareAccelerated as String] as? Bool) ?? false
                if isHW {
                    if codecType == kCMVideoCodecType_HEVC { hasHEVCHW = true }
                    if codecType == kCMVideoCodecType_H264 { hasH264HW = true }
                }
            }
        }

        // Verify HEVC hardware session creation actually succeeds (avoids false positives on VMs / older Intel).
        if hasHEVCHW {
            hasHEVCHW = canCreateHardwareSession(codecType: kCMVideoCodecType_HEVC)
        }
        if !hasH264HW {
            hasH264HW = canCreateHardwareSession(codecType: kCMVideoCodecType_H264)
        }

        let modes: [[String: Any]] = [
            ["width": 3840, "height": 2160, "fps": 30],
            ["width": 2560, "height": 1440, "fps": 60],
            ["width": 1920, "height": 1080, "fps": 120],
        ]

        var result: [[String: Any]] = []
        if hasHEVCHW {
            result.append([
                "codec": VideoCodec.hevc.rawValue,
                "profiles": ["main"],
                "bit_depths": [8],
                "chroma": ["420"],
                "acceleration": "hardware",
                "low_latency": true,
                "modes": modes,
            ])
        }
        result.append([
            "codec": VideoCodec.h264.rawValue,
            "profiles": ["main", "high"],
            "bit_depths": [8],
            "chroma": ["420"],
            "acceleration": hasH264HW ? "hardware" : "software",
            "low_latency": true,
            "modes": modes,
        ])
        return result
    }

    private static func canCreateHardwareSession(codecType: CMVideoCodecType) -> Bool {
        var s: VTCompressionSession?
        let spec: [CFString: Any] = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: true,
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: true,
        ]
        let status = VTCompressionSessionCreate(
            allocator: nil, width: 640, height: 360, codecType: codecType,
            encoderSpecification: spec as CFDictionary,
            imageBufferAttributes: nil, compressedDataAllocator: nil,
            outputCallback: nil, refcon: nil, compressionSessionOut: &s)
        if let s { VTCompressionSessionInvalidate(s) }
        return status == noErr && s != nil
    }

    init?(codec: VideoCodec, profile: String = "main", width: Int, height: Int, fps: Int, bitrate: Int,
          keyframeSeconds: Double, generation: UInt32 = 1, displayID: UInt32 = 0) {
        guard codec == .h264 || codec == .hevc else { return nil }
        self.codec = codec
        self.profile = profile
        self.width = width
        self.height = height
        self.generation = generation
        self.displayID = displayID

        let cmCodec: CMVideoCodecType = (codec == .hevc) ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264
        var spec: [CFString: Any] = [
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: true,
        ]
        if codec == .hevc {
            // Never silently fall back to slow CPU HEVC encoding.
            spec[kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder] = true
        }

        var s: VTCompressionSession?
        let status = VTCompressionSessionCreate(
            allocator: nil, width: Int32(width), height: Int32(height), codecType: cmCodec,
            encoderSpecification: spec as CFDictionary,
            imageBufferAttributes: nil, compressedDataAllocator: nil,
            outputCallback: { refcon, _, status, flags, sample in
                guard let refcon = refcon else { return }
                Unmanaged<VideoToolboxEncoder>.fromOpaque(refcon).takeUnretainedValue().output(status, flags, sample)
            }, refcon: Unmanaged.passUnretained(self).toOpaque(), compressionSessionOut: &s)
        guard status == noErr, let session = s else { return nil }
        self.session = session

        func set(_ key: CFString, _ value: CFTypeRef) { VTSessionSetProperty(session, key: key, value: value) }
        set(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue)
        set(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse)
        switch codec {
        case .hevc:
            set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_HEVC_Main_AutoLevel)
        case .h264:
            let pl = (profile == "high") ? kVTProfileLevel_H264_High_AutoLevel : kVTProfileLevel_H264_Main_AutoLevel
            set(kVTCompressionPropertyKey_ProfileLevel, pl)
        case .av1:
            break
        }
        set(kVTCompressionPropertyKey_AverageBitRate, bitrate as CFNumber)
        set(kVTCompressionPropertyKey_DataRateLimits, [bitrate / 8 * 2, 1] as CFArray)
        set(kVTCompressionPropertyKey_ExpectedFrameRate, fps as CFNumber)
        // Let KeyframeScheduler drive active periodic keyframes so VideoToolbox does not inject
        // large unsolicited I-frames every few seconds while the desktop is idle.
        set(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, max(300.0, keyframeSeconds) as CFNumber)
        VTCompressionSessionPrepareToEncodeFrames(session)
    }

    func setBitrate(_ bitrate: Int) {
        guard let session = session else { return }
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: bitrate as CFNumber)
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_DataRateLimits, value: [bitrate / 8 * 2, 1] as CFArray)
    }

    func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, forceKey: Bool) {
        guard let session = session else { return }
        let props: CFDictionary? = forceKey ? [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary : nil
        VTCompressionSessionEncodeFrame(session, imageBuffer: pixelBuffer, presentationTimeStamp: pts, duration: .invalid,
                                        frameProperties: props, sourceFrameRefcon: nil, infoFlagsOut: nil)
    }

    func invalidate() {
        if let s = session {
            VTCompressionSessionCompleteFrames(s, untilPresentationTimeStamp: .invalid)
            VTCompressionSessionInvalidate(s)
        }
        session = nil
    }

    private func output(_ status: OSStatus, _ flags: VTEncodeInfoFlags, _ sample: CMSampleBuffer?) {
        let gen = self.generation
        let cid = self.codec.codecID
        let disp = self.displayID
        if status != noErr || flags.contains(.frameDropped) {
            onDropped?(gen)
            return
        }
        guard let sample = sample, CMSampleBufferDataIsReady(sample),
              let block = CMSampleBufferGetDataBuffer(sample) else { return }

        var isKey = true
        if let arr = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: false) as? [[CFString: Any]],
           let first = arr.first, let notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool {
            isKey = !notSync
        }

        var out: [UInt8] = []
        let startCode: [UInt8] = [0, 0, 0, 1]
        if isKey, let fmt = CMSampleBufferGetFormatDescription(sample) {
            appendParameterSets(fmt: fmt, to: &out, startCode: startCode)
        }

        var length = 0
        var base: UnsafeMutablePointer<CChar>?
        guard CMBlockBufferGetDataPointer(block, atOffset: 0, lengthAtOffsetOut: nil,
                                          totalLengthOut: &length, dataPointerOut: &base) == noErr,
              let base = base else { return }
        let bytes = UnsafeRawBufferPointer(start: base, count: length)
        var off = 0
        while off + 4 <= length {  // 4-byte big-endian NAL length prefix (AVCC / HVCC)
            let n = Int(bytes[off]) << 24 | Int(bytes[off + 1]) << 16 | Int(bytes[off + 2]) << 8 | Int(bytes[off + 3])
            off += 4
            guard n > 0, off + n <= length else { break }
            out += startCode
            out += bytes[off..<(off + n)]
            off += n
        }
        let pts = CMSampleBufferGetPresentationTimeStamp(sample)
        onFrame?(out, isKey, UInt64(max(0, CMTimeGetSeconds(pts)) * 1_000_000), gen, cid, disp)
    }

    private func appendParameterSets(fmt: CMFormatDescription, to out: inout [UInt8], startCode: [UInt8]) {
        var count = 0
        switch codec {
        case .h264:
            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt, parameterSetIndex: 0, parameterSetPointerOut: nil, parameterSetSizeOut: nil,
                parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil)
            for i in 0..<count {
                var p: UnsafePointer<UInt8>?
                var size = 0
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmt, parameterSetIndex: i, parameterSetPointerOut: &p, parameterSetSizeOut: &size,
                    parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil) == noErr, let p = p {
                    out += startCode
                    out += UnsafeBufferPointer(start: p, count: size)
                }
            }
        case .hevc:
            // Returns VPS (index 0), SPS (index 1), PPS (index 2) in standard order.
            CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                fmt, parameterSetIndex: 0, parameterSetPointerOut: nil, parameterSetSizeOut: nil,
                parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil)
            for i in 0..<count {
                var p: UnsafePointer<UInt8>?
                var size = 0
                if CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    fmt, parameterSetIndex: i, parameterSetPointerOut: &p, parameterSetSizeOut: &size,
                    parameterSetCountOut: nil, nalUnitHeaderLengthOut: nil) == noErr, let p = p {
                    out += startCode
                    out += UnsafeBufferPointer(start: p, count: size)
                }
            }
        case .av1:
            break
        }
    }
}
