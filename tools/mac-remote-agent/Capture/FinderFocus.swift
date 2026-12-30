import AppKit

// Whether a Windows file-manager key (Delete, Enter, F2 …) is meant for Finder's files: Finder is in
// front and the focus is not in something being typed into, such as a name being changed or the
// search field. Needs the accessibility access the capture already has.
enum FinderFocus {
    static func fileKeysApply() -> Bool {
        guard NSWorkspace.shared.frontmostApplication?.bundleIdentifier == "com.apple.finder" else { return false }
        let system = AXUIElementCreateSystemWide()
        // A busy Finder must not hold the input up.
        AXUIElementSetMessagingTimeout(system, 0.2)
        var focused: CFTypeRef?
        let asked = AXUIElementCopyAttributeValue(system, kAXFocusedUIElementAttribute as CFString, &focused)
        // Nothing focused: the desktop. Any other failure (no answer in time, no access): the key
        // goes as it is, rather than move files to the Bin by mistake.
        if asked == .noValue { return true }
        guard asked == .success, let element = focused, CFGetTypeID(element) == AXUIElementGetTypeID() else { return false }
        let item = element as! AXUIElement
        var role: CFTypeRef?
        _ = AXUIElementCopyAttributeValue(item, kAXRoleAttribute as CFString, &role)
        var subrole: CFTypeRef?
        _ = AXUIElementCopyAttributeValue(item, kAXSubroleAttribute as CFString, &subrole)
        return !isTypingRole(role: role as? String, subrole: subrole as? String)
    }

    private static var axEnabledPids = Set<pid_t>()

    private static let terminalBundles: Set<String> = [
        "com.apple.Terminal",
        "com.googlecode.iterm2",
        "dev.warp.Warp-Stable",
        "net.kovidgoyal.kitty",
        "org.alacritty",
        "com.github.wez.wezterm",
        "com.mitchellh.ghostty",
        "co.zeit.hyper",
    ]

    private static let nonTypingRoles: Set<String> = [
        "AXButton", "AXMenuItem", "AXMenu", "AXMenuBar", "AXMenuBarItem",
        "AXTabGroup", "AXRadioButton", "AXCheckBox", "AXPopUpButton",
        "AXToolbar", "AXLink", "AXImage", "AXDisclosureTriangle",
    ]

    private static func enableManualAccessibilityIfNeeded(for app: NSRunningApplication) {
        let pid = app.processIdentifier
        guard pid > 0, !axEnabledPids.contains(pid) else { return }
        axEnabledPids.insert(pid)
        if axEnabledPids.count > 64 { axEnabledPids.removeAll(); axEnabledPids.insert(pid) }
        let appEl = AXUIElementCreateApplication(pid)
        AXUIElementSetMessagingTimeout(appEl, 0.1)
        // Chromium / Chrome / Electron (VS Code, Antigravity, Cursor, Slack…) disable their
        // internal web AX tree by default until an assistive client enables AXManualAccessibility.
        _ = AXUIElementSetAttributeValue(appEl, "AXManualAccessibility" as CFString, kCFBooleanTrue)
    }

    private static func isElementEditable(_ item: AXUIElement) -> Bool? {
        AXUIElementSetMessagingTimeout(item, 0.12)

        var editableRef: CFTypeRef?
        let hasEditableAttr = AXUIElementCopyAttributeValue(item, "AXEditable" as CFString, &editableRef) == .success
        let editableFlag = editableRef as? Bool

        var roleRef: CFTypeRef?
        _ = AXUIElementCopyAttributeValue(item, kAXRoleAttribute as CFString, &roleRef)
        let role = roleRef as? String

        var subroleRef: CFTypeRef?
        _ = AXUIElementCopyAttributeValue(item, kAXSubroleAttribute as CFString, &subroleRef)
        let subrole = subroleRef as? String

        if hasEditableAttr, let editableFlag {
            if editableFlag { return true }
            // Explicit AXEditable == false on a non-terminal web node means read-only.
            if role == "AXWebArea" || role == "AXStaticText" || role == "AXGroup" { return false }
        }

        if isTypingRole(role: role, subrole: subrole) || subrole == "AXSecureTextField" {
            // Note: do NOT reject when AXValue is not settable — Terminal.app and some
            // Chromium/Electron text areas report AXValue settable=false while still accepting typing.
            if hasEditableAttr, editableFlag == false { return false }
            return true
        }

        if let role, nonTypingRoles.contains(role) {
            return false
        }

        var rangeRef: CFTypeRef?
        if AXUIElementCopyAttributeValue(item, kAXSelectedTextRangeAttribute as CFString, &rangeRef) == .success,
           rangeRef != nil {
            var settable: DarwinBoolean = false
            if AXUIElementIsAttributeSettable(item, kAXValueAttribute as CFString, &settable) == .success,
               settable.boolValue {
                return true
            }
        }
        return nil
    }

    /// Whether the system-wide focused UI element is an editable text input (native Cocoa text
    /// fields/areas, search/combo boxes, password fields, Chromium/Electron web inputs, or
    /// terminal emulators). Used by mobile controllers to automatically show/hide the soft keyboard.
    static func isEditableFocused() -> Bool {
        guard AXIsProcessTrusted() else { return false }
        let front = NSWorkspace.shared.frontmostApplication
        if let front {
            enableManualAccessibilityIfNeeded(for: front)
        }
        let isTerminal = front?.bundleIdentifier.map { terminalBundles.contains($0) } ?? false

        let system = AXUIElementCreateSystemWide()
        AXUIElementSetMessagingTimeout(system, 0.15)
        var focused: CFTypeRef?
        let asked = AXUIElementCopyAttributeValue(system, kAXFocusedUIElementAttribute as CFString, &focused)

        if asked == .success, let element = focused, CFGetTypeID(element) == AXUIElementGetTypeID() {
            var current = element as! AXUIElement
            // Inspect focused element and up to 2 ancestors (rich text / web editors like Google
            // search or Electron ProseMirror often focus an inner AXStaticText/AXGroup inside an
            // AXEditable container).
            for depth in 0..<3 {
                if let verdict = isElementEditable(current) {
                    if verdict { return true }
                    if depth == 0 && !isTerminal { return false }
                }
                var parentRef: CFTypeRef?
                guard AXUIElementCopyAttributeValue(current, kAXParentAttribute as CFString, &parentRef) == .success,
                      let parent = parentRef, CFGetTypeID(parent) == AXUIElementGetTypeID() else {
                    break
                }
                current = parent as! AXUIElement
            }
            if isTerminal {
                var roleRef: CFTypeRef?
                _ = AXUIElementCopyAttributeValue(element as! AXUIElement, kAXRoleAttribute as CFString, &roleRef)
                if let role = roleRef as? String, nonTypingRoles.contains(role) { return false }
                return true
            }
            return false
        }

        // Terminal apps or custom GPU-rendered editors that don't expose an AX focused element:
        if isTerminal { return true }
        return CursorShape.isIBeam()
    }
}
