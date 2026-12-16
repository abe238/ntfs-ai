import Foundation

/// Every sentence the person reads. Short, warm, plain.
public enum Copy {
    public struct Message: Equatable { public var title: String; public var body: String
        public init(title: String, body: String) { self.title = title; self.body = body } }
    public struct Confirm: Equatable { public var title: String; public var body: String; public var go: String
        public init(title: String, body: String, go: String) { self.title = title; self.body = body; self.go = go } }

    public static func noticeTitle(_ d: DriveEntry) -> String { "\(d.displayName) is ready." }
    public static let noticeBody = "Open it in Finder?"

    public static func stateLine(_ d: DriveEntry, health: HealthEntry?) -> String {
        if d.isProtected { return "Protected" }
        if d.isOpen { return d.openedWritable == true ? "Open for editing" : "Open to look at" }
        if let h = health { return healthPhrase(h.state) }
        return "Ready"
    }

    public static func healthPhrase(_ s: DriveState) -> String {
        switch s {
        case .ok: return "Healthy"
        case .dirty: return "Windows did not close it properly"
        case .journalPending: return "Has unfinished changes"
        case .hibernated: return "Windows left it asleep"
        case .bitlocker: return "Locked by BitLocker"
        case .problems: return "Has problems"
        }
    }

    public static func driveTitle(_ d: DriveEntry, health: HealthEntry?, busy: Bool) -> String {
        let size = d.size.map { ", \($0)" } ?? ""
        return "\(d.displayName)\(size): " + (busy ? "Working..." : stateLine(d, health: health))
    }

    public static func confirmEditing(_ d: DriveEntry) -> Confirm {
        Confirm(title: "Open \(d.displayName) with editing?",
                body: "This is a preview. You will be able to add, change and delete files on \(d.displayName) from Finder, and the changes are saved to the drive. If you only want to look at your files, choose Open in Finder instead.",
                go: "Open with Editing")
    }
    public static func confirmRepair(_ d: DriveEntry) -> Confirm {
        Confirm(title: "Finish the unfinished changes on \(d.displayName)?",
                body: "Windows stopped partway through saving some changes. This finishes them. A copy of everything it replaces is saved on your Mac first. You may be asked for your Mac password.",
                go: "Repair")
    }
    public static func confirmUndo(_ d: DriveEntry, lines: Int) -> Confirm {
        let n = lines == 1 ? "1 change" : "\(lines) changes"
        return Confirm(title: "Undo the last \(n) on \(d.displayName)?",
                       body: "This puts \(d.displayName) back the way it was before those \(lines == 1 ? "change" : "changes"). You may be asked for your Mac password.",
                       go: "Undo")
    }
    public static func confirmQuitWhileBusy(_ names: [String]) -> Confirm {
        Confirm(title: "ntfs-ai is still working.",
                body: "It is busy with \(names.joined(separator: ", ")). Quitting now will not stop that work, but you will not see how it ends.",
                go: "Quit Anyway")
    }

    public static func healthMessage(_ d: DriveEntry, _ h: HealthEntry) -> Message {
        var lines: [String] = []
        switch h.state {
        case .ok: lines.append("\(d.displayName) looks healthy.")
        case .dirty: lines.append("Windows did not close \(d.displayName) properly last time. Plug it into a Windows PC and eject it there to clear this.")
        case .journalPending: lines.append("\(d.displayName) has some unfinished changes from Windows. Choose Repair in this menu to finish them.")
        case .hibernated: lines.append("Windows put \(d.displayName) to sleep instead of shutting down. Start Windows on it, then shut down fully.")
        case .bitlocker: lines.append("\(d.displayName) is locked by BitLocker. Unlock it in Windows first.")
        case .problems: lines.append("\(d.displayName) has problems that need Windows to fix.")
        }
        if let free = h.freeBytes, let total = h.sizeBytes, total > 0 {
            lines.append("\(gigabytes(free)) free of \(gigabytes(total)).")
        }
        if !h.windowsReady && h.state == .ok { lines.append("Windows may ask to check the drive the next time you plug it in.") }
        lines += h.problems.map { "- \($0)" }
        return Message(title: h.state == .ok ? "\(d.displayName) is in good shape" : "\(d.displayName) needs a little help",
                       body: lines.joined(separator: "\n"))
    }

    public static func repairDone(_ d: DriveEntry, state: DriveState?) -> Message {
        Message(title: "Done", body: state == .ok || state == nil
                ? "The unfinished changes on \(d.displayName) are finished. A copy of what was replaced is saved on your Mac."
                : "The repair ran, but \(d.displayName) still needs attention: \(healthPhrase(state!)).")
    }
    public static func undoDone(_ d: DriveEntry, lines: Int?) -> Message {
        Message(title: "Done", body: lines.map { "\($0) \($0 == 1 ? "change was" : "changes were") undone on \(d.displayName)." } ?? "The last changes on \(d.displayName) were undone.")
    }
    public static func ejected(_ d: DriveEntry, safe: Bool) -> Message {
        safe ? Message(title: "\(d.displayName) is safe to unplug", body: "You can take it out now.")
             : Message(title: "Almost done with \(d.displayName)", body: "Please wait a moment and do not unplug it yet. Try Eject again if it still shows up here.")
    }
    public static func gone(_ name: String) -> Message {
        Message(title: "\(name) was unplugged", body: "It went away before this finished. Nothing was lost by the app; if you were changing files, plug it back in and check its health.")
    }
    public static func failure(_ f: CLIFailure) -> Message {
        Message(title: "That did not work", body: f.fix.map { "\(f.message)\n\n\($0)" } ?? f.message)
    }

    public static let diskAccess = Confirm(
        title: "macOS needs your OK first",
        body: "macOS does not let an app read a whole drive until you allow it. In Settings, turn on ntfs-ai under Full Disk Access, then try again.\n\nIf ntfs-ai is already on there, this is a newer version of the app: remove it from the list with the minus button, add it again with plus, and turn it on.",
        go: "Open Settings")

    static func gigabytes(_ b: UInt64) -> String {
        String(format: "%.1f GB", Double(b) / 1_000_000_000)
    }
}
