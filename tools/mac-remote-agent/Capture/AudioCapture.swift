import AVFoundation
import ScreenCaptureKit

// The Mac's sound for the controller: a ScreenCaptureKit stream of its own
// that only carries sound (the picture stream restarts on every display change; the sound should
// not), encoded to AAC-LC, 48 kHz stereo, 128 kbit/s, one access unit (1024 samples, about 21 ms)
// per frame. ScreenCaptureKit sound needs macOS 13.
enum AudioFormat {
    static let sampleRate = 48_000.0
    static let channels: UInt32 = 2
    static let samplesPerFrame: UInt64 = 1024
    /// AudioSpecificConfig for AAC-LC, 48 kHz, 2 channels: what the controller's decoder is configured with.
    static let audioSpecificConfig = "1190"
}

@available(macOS 13.0, *)
final class AudioCapture: NSObject, SCStreamOutput, SCStreamDelegate {
    /// Called on the capture queue with the time of the first sample (microseconds) and one AAC access unit.
    var onPacket: ((UInt64, [UInt8]) -> Void)?
    var onStopped: ((String) -> Void)?
    private var stream: SCStream?
    private let queue = DispatchQueue(label: "net.calabi.audio")
    private var converter: AVAudioConverter?
    private var inputFormat: AVAudioFormat?
    private var pending: [AVAudioPCMBuffer] = []
    private var encoded: UInt64 = 0
    private(set) var packets = 0
    private let aac: AVAudioFormat = {
        var d = AudioStreamBasicDescription(mSampleRate: AudioFormat.sampleRate, mFormatID: kAudioFormatMPEG4AAC, mFormatFlags: 0,
                                            mBytesPerPacket: 0, mFramesPerPacket: UInt32(AudioFormat.samplesPerFrame), mBytesPerFrame: 0,
                                            mChannelsPerFrame: AudioFormat.channels, mBitsPerChannel: 0, mReserved: 0)
        return AVAudioFormat(streamDescription: &d)!
    }()

    func start(preferredDisplay: CGDirectDisplayID? = nil) async throws {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
        let display = preferredDisplay.flatMap { id in content.displays.first(where: { $0.displayID == id }) }
            ?? content.displays.first
        guard let display else { throw NSError(domain: "calabi.audio", code: 1, userInfo: [NSLocalizedDescriptionKey: "no display"]) }
        let cfg = SCStreamConfiguration()
        cfg.capturesAudio = true
        cfg.excludesCurrentProcessAudio = true
        cfg.sampleRate = Int(AudioFormat.sampleRate)
        cfg.channelCount = Int(AudioFormat.channels)
        // The picture of this stream is not used: as small and as rare as allowed.
        cfg.width = 2; cfg.height = 2
        cfg.minimumFrameInterval = CMTime(value: 1, timescale: 1)
        cfg.showsCursor = false
        let s = SCStream(filter: SCContentFilter(display: display, excludingWindows: []), configuration: cfg, delegate: self)
        try s.addStreamOutput(self, type: .audio, sampleHandlerQueue: queue)
        // Some systems deliver nothing to a stream without a picture output.
        try s.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
        try await s.startCapture()
        stream = s
    }

    func stop() async {
        guard let s = stream else { return }
        stream = nil
        try? await s.stopCapture()
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        self.stream = nil
        onStopped?(error.localizedDescription)
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer sb: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .audio, sb.isValid, let pcm = pcmBuffer(sb) else { return }
        encode(pcm)
    }

    /// Copies one ScreenCaptureKit sample buffer (planar float, one buffer per channel) into a PCM buffer.
    private func pcmBuffer(_ sb: CMSampleBuffer) -> AVAudioPCMBuffer? {
        guard let desc = sb.formatDescription, let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(desc) else { return nil }
        if inputFormat == nil || inputFormat!.streamDescription.pointee.mSampleRate != asbd.pointee.mSampleRate
            || inputFormat!.channelCount != asbd.pointee.mChannelsPerFrame {
            var copy = asbd.pointee
            inputFormat = AVAudioFormat(streamDescription: &copy)
            converter = nil
        }
        guard let fmt = inputFormat else { return nil }
        let frames = CMSampleBufferGetNumSamples(sb)
        guard frames > 0, let buf = AVAudioPCMBuffer(pcmFormat: fmt, frameCapacity: AVAudioFrameCount(frames)) else { return nil }
        buf.frameLength = AVAudioFrameCount(frames)
        guard CMSampleBufferCopyPCMDataIntoAudioBufferList(sb, at: 0, frameCount: Int32(frames), into: buf.mutableAudioBufferList) == noErr else { return nil }
        return buf
    }

    private func encode(_ pcm: AVAudioPCMBuffer) {
        if converter == nil, let fmt = inputFormat {
            converter = AVAudioConverter(from: fmt, to: aac)
            converter?.bitRate = 128_000
            pending.removeAll()
        }
        guard let conv = converter else { return }
        pending.append(pcm)
        while true {
            let out = AVAudioCompressedBuffer(format: aac, packetCapacity: 1, maximumPacketSize: max(conv.maximumOutputPacketSize, 1536))
            var error: NSError?
            let status = conv.convert(to: out, error: &error) { [weak self] _, inputStatus in
                guard let self, !self.pending.isEmpty else { inputStatus.pointee = .noDataNow; return nil }
                inputStatus.pointee = .haveData
                return self.pending.removeFirst()
            }
            if out.packetCount > 0, let d = out.packetDescriptions?[0], d.mDataByteSize > 0 {
                let bytes = [UInt8](UnsafeRawBufferPointer(start: out.data.advanced(by: Int(d.mStartOffset)), count: Int(d.mDataByteSize)))
                let pts = encoded * 1_000_000 / UInt64(AudioFormat.sampleRate)
                encoded += AudioFormat.samplesPerFrame
                packets += 1
                onPacket?(pts, bytes)
            }
            if status != .haveData { break }
        }
    }
}

/// The frame the controller gets: u64 time in microseconds (big endian), then one AAC access unit.
func audioFramePayload(pts: UInt64, _ unit: [UInt8]) -> [UInt8] {
    var out = [UInt8](repeating: 0, count: 8)
    for i in 0..<8 { out[i] = UInt8((pts >> (56 - 8 * UInt64(i))) & 0xFF) }
    return out + unit
}
