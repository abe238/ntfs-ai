import Foundation

// Everything a person reads or can press, as plain data so it can be tested and printed.
// The rule: never interrupt. A drive's card says what is going on, offers one obvious next
// step, and asks a question only when the answer changes what is on the drive.

/// What ntfs-ai is doing to a drive right now.
public enum Step: Hashable, CaseIterable { case open, change, check, finish, undo, eject }

/// Why a drive cannot be changed, or not opened at all.
public enum Trouble: Hashable { case asleep, needsWindows, unfinished, locked, damaged }

/// The one thing a card is telling or asking, until the person answers or the drive goes.
public enum Talk: Hashable {
    case askChange, askFinish, finishLater, askUndo(Int)
    case trouble(Trouble)
    case inUse(String?, Step), notConfirmed, changeAfterReplug, pulledBefore, cutOff
    case finished, maybeFinished, undone(Int?), undoPartly
    case wrongDrive, cannotTellDrive, listUnclear, appChanged
    case macOSTooOld(String)
    case failed(Step)
}

public enum Act: Hashable {
    case open, askChange, change, show, eject, check, askFinish, finish, finishLater, askUndo, undo, dismiss, copyDetails
}

public struct Choice: Equatable {
    public var title: String
    public var act: Act
    public init(_ title: String, _ act: Act) { self.title = title; self.act = act }
}

/// What the app remembers about one drive while it is plugged in.
/// What a step that needs the password is held up by.
public enum Hold: Equatable {
    case turn(String)       // another drive's step comes first
    case password           // the password box is up
    case maybePassword      // this Mac asks for each step, whenever it wants

    /// `turns`: nil on a Mac that cannot ask just once.
    public static func of(_ d: DriveEntry, in all: [DriveEntry], _ turns: RootHelper.Turns?) -> Hold? {
        guard let turns else { return .maybePassword }
        if turns.waiting.contains(d.device) {
            return .turn(turns.running.flatMap { r in all.first { $0.device == r }?.displayName } ?? "another one")
        }
        return turns.asking && turns.running == d.device ? .password : nil
    }
}

public struct Mind: Equatable {
    public var hold: Hold?
    public var step: Step?
    public var talk: Talk?
    public var details: String?        // the CLI's own words, shown only on request
    public var health: HealthEntry?
    public var changing = false        // it was open for changes when the step began
    public init(step: Step? = nil, talk: Talk? = nil, details: String? = nil, health: HealthEntry? = nil, changing: Bool = false, hold: Hold? = nil) {
        self.hold = hold; self.step = step; self.talk = talk; self.details = details; self.health = health; self.changing = changing
    }
}

public enum Art: Equatable, CaseIterable { case resting, working, open, changing, safe, attention }

public struct Card: Equatable {
    public var art: Art
    public var name: String
    public var line: String            // always there: the state in a few words
    public var text: String?           // only when a person needs it to decide or act
    public var main: Choice?
    public var other: Choice?
    public var more: [Choice] = []
    public var details: String?

    public init(art: Art, name: String, line: String, text: String? = nil, main: Choice? = nil, other: Choice? = nil,
                more: [Choice] = [], details: String? = nil) {
        self.art = art; self.name = name; self.line = line; self.text = text
        self.main = main; self.other = other; self.more = more; self.details = details
    }

    public static func make(_ d: DriveEntry, _ m: Mind) -> Card {
        let name = d.displayName
        if let s = m.step { return working(name, s, changing: m.changing, hold: m.hold) }
        let eject = Choice("Eject", .eject)
        if d.isProtected {
            return Card(art: .resting, name: name, line: "Protected. ntfs-ai leaves it alone.", other: eject)
        }
        if let t = m.talk { return talking(d, t, m) }
        if d.isOpen {
            return d.openedWritable == true
                ? Card(art: .changing, name: name, line: "Open. You can change files.",
                       text: "Eject before you unplug, so everything is saved.", main: Choice("Show files", .show), other: eject)
                : Card(art: .open, name: name, line: "Open", main: Choice("Show files", .show), other: eject,
                       more: [Choice("Change files...", .askChange)])
        }
        var more = [Choice("Change files...", .askChange), Choice("Check this drive", .check)]
        if let n = m.health?.undoLines, n > 0 { more.append(Choice("Undo last changes...", .askUndo)) }
        return Card(art: .resting, name: name, line: restingLine(d, m.health), main: Choice("Open", .open), other: eject, more: more,
                    details: m.health.flatMap { $0.problems.isEmpty ? nil : $0.problems.joined(separator: "\n") })
    }

    static func restingLine(_ d: DriveEntry, _ h: HealthEntry?) -> String {
        if let h, h.state == .ok {
            if let free = h.freeBytes { return "Healthy, \(size(free)) free" }
            return "Healthy"
        }
        if let b = d.sizeBytes, b > 1_000_000 { return size(b) }
        return d.size ?? "Windows drive"
    }

    static func working(_ name: String, _ s: Step, changing: Bool, hold: Hold? = nil) -> Card {
        var line: String, text: String?
        switch s {
        case .open, .change: (line, text) = ("Opening...", nil)
        case .check: (line, text) = ("Checking...", "Big drives take a few minutes.")
        case .finish: (line, text) = ("Finishing the save...", "Please don't unplug it.")
        case .undo: (line, text) = ("Putting things back...", "Please don't unplug it.")
        case .eject: (line, text) = ("Ejecting...", changing ? "Please don't unplug it. Saving can take a few minutes." : "Please don't unplug it yet.")
        }
        var more: String?
        switch hold {
        case .turn(let first):
            (line, more) = ("Waiting its turn...", "One drive at a time, and \(first) is first.")
            if s == .check { text = nil }
        case .password: more = "Your Mac is asking for your password."
        case .maybePassword: more = "Your Mac may ask for your password."
        case nil: break
        }
        let said = [text, more].compactMap { $0 }
        return Card(art: .working, name: name, line: line, text: said.isEmpty ? nil : said.joined(separator: " "))
    }

    static func talking(_ d: DriveEntry, _ t: Talk, _ m: Mind) -> Card {
        let name = d.displayName, eject = Choice("Eject", .eject)
        let look = d.isOpen ? Choice("Show files", .show) : Choice("Open to look", .open)
        func card(_ art: Art, _ line: String, _ text: String?, _ main: Choice?, _ other: Choice?, details: Bool = false) -> Card {
            Card(art: art, name: name, line: line, text: text, main: main, other: other, details: details ? m.details : nil)
        }
        switch t {
        case .askChange:
            return card(.resting, "Change files on this drive?",
                        "You'll be able to add, edit and delete. This is new, so keep a copy of anything you can't lose.",
                        Choice("Allow changes", .change), Choice("Not now", .dismiss))
        case .changeAfterReplug:
            return card(.open, "It's open for looking only",
                        "To change files, eject it and plug it back in. Then press ... and choose Change files.", eject, Choice("Not now", .dismiss))
        case .askFinish:
            // "Is it shut down?" would get an honest, wrong yes: Windows' own Shut down leaves work behind (Fast Startup).
            return card(.attention, "Can you still start the old PC?",
                        "If so, use it. Finishing here could damage files that PC isn't done with. If that PC is gone for good, finish here.",
                        Choice("Use the old PC", .finishLater), Choice("Finish here", .finish))   // the safe answer stands out
        case .finishLater:
            return card(.attention, "Let the old PC finish",
                        "Plug this drive into it and start Windows. Then hold Shift and click Shut down. A normal shutdown isn't enough. You can still look at your files here.", look, eject)
        case .askUndo(let n):
            return card(.resting, n == 1 ? "Undo the last change?" : "Undo the last \(n) changes?",
                        "This takes back the last set of changes made by an AI assistant or the ntfs-ai command. Changes you made in Finder stay.", Choice("Undo", .undo), Choice("Not now", .dismiss))
        case .trouble(let why):
            let art = Art.attention
            switch why {
            case .asleep:
                return card(art, "Windows is asleep on this drive",
                            "You can look at your files. To change them, plug this into its old PC, start it, then hold Shift and click Shut down.", look, eject, details: true)
            case .needsWindows:
                return card(art, "Windows needs to check it",
                            "You can look at your files. To change them, plug this into a Windows PC and say yes when it offers to scan. If it doesn't, right-click the drive there and choose Properties, Tools, Check.", look, eject, details: true)
            case .unfinished:
                var c = card(art, "Windows didn't finish saving",
                             "You can look at your files. To change them, the save has to be finished first: press ... and choose Finish saving.", look, eject, details: true)
                c.more = [Choice("Finish saving...", .askFinish)]
                return c
            case .locked:
                return card(art, "Locked with BitLocker", "Unlock it on a Windows PC first. Then plug it back in here.", eject, nil, details: true)
            case .damaged:
                return card(art, "This drive has problems",
                            "Copy what matters to your Mac first. Then let a Windows PC check the drive.", look, eject, details: true)
            }
        case .inUse(let app, let s):
            let again: [Step: Act] = [.open: .open, .change: .askChange, .check: .check, .finish: .askFinish, .undo: .askUndo, .eject: .eject]
            return card(.attention, "\(app ?? "Something") is still using it",
                        "Close anything open from this drive, then try again." + (s == .eject ? " Don't unplug it yet." : ""),
                        Choice("Try again", again[s]!), nil, details: true)
        case .cutOff:
            return card(.attention, "Its files can't be reached", "ntfs-ai was closed while this drive was open. Eject it, then plug it back in.", eject, nil)
        case .pulledBefore:
            return card(.attention, "It was unplugged too soon", "Check that your last changes were saved.", Choice("Check this drive", .check), Choice("Not now", .dismiss))
        case .notConfirmed:
            return card(.attention, "Closed, but not double-checked",
                        "ntfs-ai couldn't confirm that everything was saved properly. Eject it, then let a Windows PC check it.",
                        Choice("Eject", .eject), nil, details: true)
        case .finished:
            var c = card(.open, "The save is finished", nil, Choice("Open", .open), eject)
            c.more = [Choice("Change files...", .askChange)]
            return c
        case .maybeFinished:
            return card(.attention, "It may not be finished", "ntfs-ai got no clear answer. Check this drive before you use it again.", Choice("Check this drive", .check), eject)
        case .undone(let n):
            return card(.open, n.map { $0 == 1 ? "1 change undone" : "\($0) changes undone" } ?? "Changes undone", nil, Choice("Open", .open), eject)
        case .undoPartly:
            return card(.attention, "Some changes couldn't be undone", "ntfs-ai left those as they are.", Choice("OK", .dismiss), nil, details: true)
        case .wrongDrive:
            return card(.attention, "This isn't the same drive", "ntfs-ai stopped and changed nothing.", Choice("OK", .dismiss), nil, details: true)
        case .cannotTellDrive:
            return card(.attention, "Not safe to change", "ntfs-ai couldn't read this drive's ID, so it won't change anything on it. You can still look at your files.", look, eject)
        case .listUnclear:
            return card(.attention, "This drive may be protected",
                        "Your list of protected drives has an entry ntfs-ai can't compare with this drive, so it won't change anything on it. You can still look at your files. Details says how to fix the list.", look, eject, details: true)
        case .appChanged:
            return card(.attention, "ntfs-ai changed while it was open", "Quit ntfs-ai and open it again. Then try once more.", Choice("OK", .dismiss), nil, details: true)
        case .macOSTooOld(let why):
            return card(.attention, "It can't be opened for changes", why, look, eject)
        case .failed(let s):
            switch s {
            case .open, .change: return card(.attention, "It didn't open", "Try once more. If it still won't open, try another cable or port.", Choice("Try again", s == .open ? .open : .askChange), eject, details: true)
            case .check: return card(.attention, "The check didn't finish", "You can still look at your files.", look, Choice("Try again", .check), details: true)
            case .finish, .undo: return card(.attention, "It didn't finish", "Check this drive before you use it again.", Choice("Check this drive", .check), nil, details: true)
            case .eject: return card(.attention, "It didn't eject", "Don't unplug it yet. Wait a moment, then try again.", Choice("Try again", .eject), nil, details: true)
            }
        }
    }

    /// Shown for a moment after the drive is gone from the list.
    public static func safe(_ name: String) -> Card { Card(art: .safe, name: name, line: "Safe to unplug") }
    public static func unsure(_ name: String) -> Card {
        Card(art: .attention, name: name, line: "You can unplug it now",
             text: "Then let a Windows PC check it. ntfs-ai couldn't confirm that everything was saved.", main: Choice("OK", .dismiss))
    }
    public static func pulled(_ name: String) -> Card {
        Card(art: .attention, name: name, line: "Unplugged too soon",
             text: "Your last changes may not be saved. Plug it back in to check it.", main: Choice("OK", .dismiss))
    }

    /// "500 GB", "2 TB", "1.5 TB": the way it is printed on the box.
    public static func size(_ b: UInt64) -> String {
        let gb = Double(b) / 1_000_000_000
        if gb >= 1000 {
            let t = String(format: "%.1f", gb / 1000)
            return (t.hasSuffix(".0") ? String(t.dropLast(2)) : t) + " TB"
        }
        return gb >= 1 ? String(format: "%.0f GB", gb) : String(format: "%.0f MB", gb * 1000)
    }

    /// Shown while the pointer rests on the picture or the state: what the look means.
    public var hint: String {
        switch art {
        case .resting: return main?.act == .open ? "Plain picture: closed. Press Open to see its files." : line
        case .working: return "Moving: ntfs-ai is working on this drive. Don't unplug it."
        case .open: return "Green dot or star: open. Eject it before you unplug."
        case .changing: return "Green dot or star: open, and files can be changed. Eject it before you unplug."
        case .safe: return "Green check: safe to unplug."
        case .attention: return "Orange mark: this drive needs you. The text says what to do."
        }
    }

    public var rendered: String {
        func b(_ c: Choice?) -> String { c.map { " [\($0.title)]" } ?? "" }
        return "\(name): \(line)\(text.map { " " + $0 } ?? "")\(b(main))\(b(other))" + more.map { " (\($0.title))" }.joined()
    }
}

public extension Act {
    /// Shown while the pointer rests on a button, where the word alone may not be enough.
    var hint: String {
        switch self {
        case .open: return "Shows the files in Finder. Nothing on the drive changes."
        case .eject: return "Makes it safe to unplug."
        case .check: return "Looks for problems. Nothing on the drive changes."
        case .show: return "Shows the files in Finder."
        default: return ""
        }
    }
}

// MARK: What a CLI answer means for the card

public extension Talk {
    /// `nil` means there is nothing to say: the person closed the password box themselves.
    static func from(_ f: CLIFailure, during s: Step) -> Talk? {
        switch f.code {
        case "cancelled": return nil
        case "bitlocker": return .trouble(.locked)
        case "hibernated": return .trouble(.asleep)
        case "journal_pending": return .trouble(.unfinished)
        case "dirty": return s == .eject ? .notConfirmed : .trouble(.needsWindows)
        case "busy": return .inUse(appUsing(f.message), s)
        case "serial_mismatch": return .wrongDrive
        // A listed drive comes without a fix; with one, it is the list that has to be put right.
        case "protected" where f.fix != nil: return .listUnclear
        case "undo_incomplete": return .undoPartly
        case "app_changed": return .appChanged
        case "macos_too_old": return .macOSTooOld(f.message)     // already in plain words
        default: return .failed(s)
        }
    }

    static func from(_ h: HealthEntry) -> Talk? {
        switch h.state {
        case .ok: return nil
        case .dirty: return .trouble(.needsWindows)
        case .journalPending: return .trouble(.unfinished)
        case .hibernated: return .trouble(.asleep)
        case .bitlocker: return .trouble(.locked)
        case .problems: return .trouble(.damaged)
        }
    }

    /// After `repair`: the state the drive was found in once the save was finished.
    static func afterRepair(_ state: DriveState?) -> Talk {
        switch state {
        case .ok: return .finished
        case nil: return .maybeFinished
        case .dirty, .journalPending: return .trouble(.needsWindows)
        case .hibernated: return .trouble(.asleep)
        case .bitlocker: return .trouble(.locked)
        case .problems: return .trouble(.damaged)
        }
    }

    /// macOS says "... dissented by PID 12 (Finder)". The name is the useful part.
    static func appUsing(_ said: String) -> String? {
        guard let r = said.range(of: #"PID \d+ \([^()]+\)"#, options: .regularExpression),
              let open = said[r].firstIndex(of: "(") else { return nil }
        let name = said[said.index(after: open)..<said.index(before: r.upperBound)]
        let last = name.split(separator: "/").last.map(String.init) ?? String(name)
        return last == "kernel" ? nil : last
    }
}

/// Is the Full Disk Access switch on? Found out by opening a file only such a program may open.
public enum SwitchState: Equatable {
    case on, off, unknown
    public static func from(opened: Bool, errno e: Int32) -> SwitchState {
        if opened { return .on }
        return e == EPERM ? .off : .unknown      // any other answer says nothing about the switch
    }
}

/// Is this the source of a mount of ntfs-ai's own, as the system's mount table has it? The same
/// rule as `is_our_mount` in the command, which says why.
public func isOurMount(_ from: String) -> Bool {
    from == "localhost:/" || from.range(of: #"^<(/private/var/run|/private/var/folders/[^/]{2}/[^/]{3,}/C)/ntfs-ai-mount\.[0-9a-f]{16}/nfs>:/\z"#, options: .regularExpression) != nil
}

/// Is `device` being ejected along with another part of its disk? `ejecting` are the plug keys of
/// the drives with an eject under way.
public func leavesWithAnEject(_ device: String, ejecting: [String]) -> Bool {
    /// "/dev/disk4" for "/dev/disk4s1|OLD PC".
    func disk(_ s: String) -> Substring? {
        guard s.hasPrefix("/dev/disk") else { return nil }
        let number = s.dropFirst(9).prefix { $0.isNumber }
        return number.isEmpty ? nil : number
    }
    guard let mine = disk(device) else { return false }
    return ejecting.contains { disk($0) == mine }
}

// MARK: Words that belong to no drive

public enum Words {
    public static let empty = "Plug in a Windows drive"
    public static let looking = "Looking for drives..."
    public static let lookFailed = "Couldn't look for drives"
    /// The Mac lets ntfs-ai read a drive only while the app runs, so quitting would cut it off.
    public static func quitWaits(busy: Bool, open: [String]) -> String {
        busy ? "Will quit when this is done." : "Will quit after you eject \(open.count == 1 ? open[0] : "your drives"). Quit again to quit now."
    }
    public struct Access: Equatable { public var title, text, go, drag: String }
    public static func access(afterUpdate: Bool) -> Access {
        afterUpdate
            ? Access(title: "Turn it on once more", text: "ntfs-ai was updated, so your Mac needs your OK again. In the list, remove the old ntfs-ai with the minus button. Then drag this one in.",
                     go: "Open Settings", drag: "Drag me into the list")
            : Access(title: "One switch, then you're set", text: "Your Mac keeps drives private until you say so. Turn on ntfs-ai in the list that opens. If your Mac offers to reopen it, say yes.",
                     go: "Open Settings", drag: "Not there, or already on? Remove the old one with the minus button, then drag me in.")
    }
}
