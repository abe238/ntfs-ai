import Foundation

public enum MenuAction: Hashable {
    case openReadOnly(String), openWithEditing(String), checkHealth(String), repair(String), undo(String), eject(String)
    case toggleLogin, about, quit, refresh
}

/// The menu as plain data, so its contents can be tested and printed without AppKit.
public struct MenuItemSpec: Equatable {
    public var title: String
    public var action: MenuAction?
    public var enabled: Bool
    public var checked: Bool
    public var separator: Bool
    public var children: [MenuItemSpec]
    public var accessibilityLabel: String?

    public init(_ title: String, action: MenuAction? = nil, enabled: Bool = true, checked: Bool = false,
                children: [MenuItemSpec] = [], accessibilityLabel: String? = nil) {
        self.title = title; self.action = action; self.enabled = enabled; self.checked = checked
        self.children = children; self.separator = false; self.accessibilityLabel = accessibilityLabel
    }
    public static var divider: MenuItemSpec { var s = MenuItemSpec(""); s.separator = true; return s }
}

public struct MenuState {
    public var drives: [DriveEntry] = []
    public var health: [String: HealthEntry] = [:]   // by device
    public var busy: Set<String> = []                // devices with a step running
    public var loginAvailable = true
    public var loginOn = false
    public var lookupFailed = false
    public init() {}
}

public enum MenuModel {
    public static func build(_ s: MenuState) -> [MenuItemSpec] {
        var items: [MenuItemSpec] = []
        if s.lookupFailed {
            items.append(MenuItemSpec("Could not check for drives just now", enabled: false))
            items.append(MenuItemSpec("Try Again", action: .refresh))
            items.append(.divider)
        }
        if s.drives.isEmpty && !s.lookupFailed {
            items.append(MenuItemSpec("No Windows drives found", enabled: false))
            items.append(MenuItemSpec("Plug one in and it will show up here", enabled: false))
        }
        for d in s.drives { items.append(driveItem(d, s)) }
        if items.last?.separator != true { items.append(.divider) }
        var login = MenuItemSpec("Open at Login", action: s.loginAvailable ? .toggleLogin : nil,
                                 enabled: s.loginAvailable, checked: s.loginOn)
        login.accessibilityLabel = "Open at login, " + (s.loginOn ? "on" : "off")
        items.append(login)
        items.append(MenuItemSpec("About ntfs-ai", action: .about))
        items.append(MenuItemSpec("Quit ntfs-ai", action: .quit))
        return items
    }

    static func driveItem(_ d: DriveEntry, _ s: MenuState) -> MenuItemSpec {
        let busy = s.busy.contains(d.device)
        let h = s.health[d.device]
        let title = Copy.driveTitle(d, health: h, busy: busy)
        var kids: [MenuItemSpec] = []
        let on = !busy
        if d.isProtected {
            kids.append(MenuItemSpec("Protected: ntfs-ai keeps this drive untouched", enabled: false))
        } else {
            kids.append(MenuItemSpec("Open in Finder", action: .openReadOnly(d.device), enabled: on,
                                     accessibilityLabel: "Open \(d.displayName) in Finder, read only"))
            if d.isOpen {
                // ntfs-ai has the drive now; these steps need it closed first.
                kids.append(MenuItemSpec("Eject it first to edit it or check its health", enabled: false))
            } else {
                    kids.append(MenuItemSpec("Open with Editing (Preview)...", action: .openWithEditing(d.device), enabled: on,
                                         accessibilityLabel: "Open \(d.displayName) with editing, preview. Asks first."))
                kids.append(MenuItemSpec("Check Health", action: .checkHealth(d.device), enabled: on,
                                         accessibilityLabel: "Check the health of \(d.displayName)"))
                if h?.state == .journalPending {
                    kids.append(MenuItemSpec("Repair...", action: .repair(d.device), enabled: on,
                                             accessibilityLabel: "Repair \(d.displayName). Asks first."))
                }
                if let n = h?.undoLines, n > 0 {
                    kids.append(MenuItemSpec("Undo Last Changes...", action: .undo(d.device), enabled: on,
                                             accessibilityLabel: "Undo the last \(n) changes on \(d.displayName). Asks first."))
                }
            }
        }
        kids.append(.divider)
        kids.append(MenuItemSpec("Eject Safely", action: .eject(d.device), enabled: on,
                                 accessibilityLabel: "Eject \(d.displayName) safely"))
        return MenuItemSpec(title, enabled: true, children: kids, accessibilityLabel: title)
    }

    /// Plain-text picture of the menu for `--print-menu`.
    public static func render(_ items: [MenuItemSpec], indent: Int = 0) -> String {
        var out = ""
        let pad = String(repeating: "  ", count: indent)
        for i in items {
            if i.separator { out += pad + "----\n"; continue }
            out += pad + (i.checked ? "[x] " : "") + i.title + (i.enabled ? "" : "  (disabled)") + "\n"
            if !i.children.isEmpty { out += render(i.children, indent: indent + 1) }
        }
        return out
    }
}
