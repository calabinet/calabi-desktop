import AppKit

/// `calabi-capture --check [--request]`: reports which privacy permissions this application
/// bundle has, as one line of JSON, and exits. With --request it also asks the system for each
/// missing one, which is what registers the app in System Settings and shows the prompts.
/// Only the application itself can answer this: the daemon cannot read other users' grants.
/// Never captures and never touches input.
func permissionReport(request: Bool) -> String {
    if request {
        // Prompts belong to a running app.
        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)
        if !CGPreflightScreenCaptureAccess() { _ = CGRequestScreenCaptureAccess() }
        if !CGPreflightListenEventAccess() { _ = CGRequestListenEventAccess() }
        if !CGPreflightPostEventAccess() { _ = CGRequestPostEventAccess() }
        _ = AXIsProcessTrustedWithOptions([kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary)
        // Give the system a moment to register the app before this process goes away.
        RunLoop.current.run(until: Date().addingTimeInterval(1.0))
    }
    let v = ProcessInfo.processInfo.operatingSystemVersion
    let result: [String: Any] = [
        "screen_recording": CGPreflightScreenCaptureAccess(),
        "input_monitoring": CGPreflightListenEventAccess(),
        "accessibility": AXIsProcessTrusted(),
        "post_event": CGPreflightPostEventAccess(),
        "os": "\(v.majorVersion).\(v.minorVersion).\(v.patchVersion)",
    ]
    let data = (try? JSONSerialization.data(withJSONObject: result, options: [.sortedKeys])) ?? Data("{}".utf8)
    return String(decoding: data, as: UTF8.self)
}

func runPermissionCheck(request: Bool) -> Never {
    print(permissionReport(request: request))
    exit(0)
}

/// `--check-socket PATH`: the way the daemon asks. A root process cannot run this directly
/// (the grants would be counted against it), so the daemon starts this program in the user's
/// session through launchd, it connects to the daemon's socket, reads one line ("check" or
/// "request"), answers with the JSON line and leaves.
func runPermissionCheckViaSocket(path: String) -> Never {
    let link = LineSocket()
    guard link.connect(path: path) else { agentLog("cannot connect to \(path)"); exit(2) }
    link.onLine = { line in
        guard line == "check" || line == "request" else { return }
        DispatchQueue.main.async {
            link.send(permissionReport(request: line == "request"))
            exit(0)
        }
    }
    link.onClose = { exit(0) }
    link.startReading()
    DispatchQueue.main.asyncAfter(deadline: .now() + 45) { exit(3) }  // never linger
    dispatchMain()
}
