import CoreAudio
import Foundation

// The Mac's own sound output while its sound plays on the controller: the
// capture process silences the output device and notes how it was; the capture process, the guard
// (when the session ends, even after the capture process died) and the next one to start put it
// back. ScreenCaptureKit takes the sound before the device's mute and volume, so
// silencing the device does not silence what the controller hears.
enum LocalAudio {
    private static var file: URL? {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first?
            .appendingPathComponent("Calabi/remote-audio-restore.json")
    }

    private static func address(_ selector: AudioObjectPropertySelector, _ scope: AudioObjectPropertyScope = kAudioObjectPropertyScopeGlobal) -> AudioObjectPropertyAddress {
        // Element 0 is the main element (kAudioObjectPropertyElementMain needs macOS 12; the guard builds for 11).
        AudioObjectPropertyAddress(mSelector: selector, mScope: scope, mElement: 0)
    }

    static func defaultOutput() -> AudioObjectID? {
        var id = AudioObjectID(0)
        var size = UInt32(MemoryLayout<AudioObjectID>.size)
        var a = address(kAudioHardwarePropertyDefaultOutputDevice)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &a, 0, nil, &size, &id) == noErr, id != 0 else { return nil }
        return id
    }

    static func uid(_ device: AudioObjectID) -> String? {
        var cf: Unmanaged<CFString>?
        var size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        var a = address(kAudioDevicePropertyDeviceUID)
        guard AudioObjectGetPropertyData(device, &a, 0, nil, &size, &cf) == noErr, let s = cf?.takeRetainedValue() else { return nil }
        return s as String
    }

    private static func device(uid: String) -> AudioObjectID? {
        var a = address(kAudioHardwarePropertyDevices)
        var size = UInt32(0)
        guard AudioObjectGetPropertyDataSize(AudioObjectID(kAudioObjectSystemObject), &a, 0, nil, &size) == noErr else { return nil }
        var ids = [AudioObjectID](repeating: 0, count: Int(size) / MemoryLayout<AudioObjectID>.size)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &a, 0, nil, &size, &ids) == noErr else { return nil }
        return ids.first { self.uid($0) == uid }
    }

    private static let mute = address(kAudioDevicePropertyMute, kAudioDevicePropertyScopeOutput)
    // kAudioHardwareServiceDeviceProperty_VirtualMainVolume ('vmvc'): AudioToolbox, renamed in macOS 12; the guard builds for 11.
    private static let volume = address(0x766d_7663, kAudioDevicePropertyScopeOutput)

    private static func settable(_ device: AudioObjectID, _ a: AudioObjectPropertyAddress) -> Bool {
        var a = a
        var ok: DarwinBoolean = false
        return AudioObjectHasProperty(device, &a) && AudioObjectIsPropertySettable(device, &a, &ok) == noErr && ok.boolValue
    }

    private static func get<T>(_ device: AudioObjectID, _ a: AudioObjectPropertyAddress, _ zero: T) -> T? {
        var a = a
        var v = zero
        var size = UInt32(MemoryLayout<T>.size)
        guard AudioObjectHasProperty(device, &a), AudioObjectGetPropertyData(device, &a, 0, nil, &size, &v) == noErr else { return nil }
        return v
    }

    @discardableResult
    private static func set<T>(_ device: AudioObjectID, _ a: AudioObjectPropertyAddress, _ value: T) -> Bool {
        var a = a
        var v = value
        return AudioObjectSetPropertyData(device, &a, 0, nil, UInt32(MemoryLayout<T>.size), &v) == noErr
    }

    /// Reads, changes and writes the restore file under an exclusive lock: the capture process and
    /// the guard may both be at it when a session ends.
    private static func withBook(_ change: ([SavedAudioState]) -> [SavedAudioState]) {
        guard let url = file else { return }
        try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        let lock = open(url.path + ".lock", O_CREAT | O_RDWR | O_CLOEXEC, 0o600)
        if lock >= 0 { flock(lock, LOCK_EX) }
        defer { if lock >= 0 { flock(lock, LOCK_UN); close(lock) } }
        let before = (try? Data(contentsOf: url)).flatMap { try? JSONDecoder().decode([SavedAudioState].self, from: $0) } ?? []
        let after = change(before)
        if after.isEmpty {
            try? FileManager.default.removeItem(at: url)
        } else if after != before, let data = try? JSONEncoder().encode(after) {
            try? data.write(to: url, options: .atomic)
        }
    }

    /// Silences the current output device after noting how it was. False when it cannot be
    /// silenced (no mute and no volume control): the sound then also plays on the Mac.
    @discardableResult
    static func silenceDefaultOutput() -> Bool {
        guard let dev = defaultOutput(), let id = uid(dev) else { return false }
        let method = silenceMethod(canMute: settable(dev, mute), canSetVolume: settable(dev, volume))
        if method == .none { return false }
        let entry = SavedAudioState(uid: id, mute: get(dev, mute, UInt32(0)), volume: get(dev, volume, Float32(0)),
                                    at: Date().timeIntervalSince1970)
        // Noted before it is changed, so a crash in between still finds the owner's state.
        withBook { AudioRestoreBook.note($0, entry) }
        switch method {
        case .mute: return set(dev, mute, UInt32(1))
        case .volume: return set(dev, volume, Float32(0))
        case .none: return false
        }
    }

    /// Puts back every device noted in the file that is there now; the others stay noted.
    static func restoreAll() {
        guard let url = file, FileManager.default.fileExists(atPath: url.path) else { return }
        withBook { list in
            var present = Set<String>()
            for entry in list {
                guard let dev = device(uid: entry.uid) else { continue }
                present.insert(entry.uid)
                if let v = entry.volume { set(dev, volume, v) }
                if let m = entry.mute { set(dev, mute, m) }
            }
            if !present.isEmpty { agentLog("put the Mac's own sound back on \(present.count) device(s)") }
            return AudioRestoreBook.afterRestore(list, present: present, now: Date().timeIntervalSince1970)
        }
    }

    /// Calls back on `queue` whenever the default output device changes (headphones plugged in, a
    /// display with speakers chosen). Returns false when the listener could not be added.
    @discardableResult
    static func onDefaultOutputChange(queue: DispatchQueue, _ handler: @escaping () -> Void) -> Bool {
        var a = address(kAudioHardwarePropertyDefaultOutputDevice)
        return AudioObjectAddPropertyListenerBlock(AudioObjectID(kAudioObjectSystemObject), &a, queue) { _, _ in handler() } == noErr
    }
}
