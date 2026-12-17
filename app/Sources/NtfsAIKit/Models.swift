import Foundation

/// One line of `ntfs-ai --json drives`.
public struct DriveEntry: Decodable, Equatable {
    public var device: String
    public var label: String?
    public var sizeBytes: UInt64?
    public var size: String?
    public var fs: String?
    public var mountedAt: String?
    public var readOnly: Bool?
    public var uuid: String?
    public var serial: String?
    public var serialStatus: String?
    public var isProtected: Bool
    public var openedAt: String?
    public var openedWritable: Bool?

    enum CodingKeys: String, CodingKey {
        case device, label, size, fs, uuid, serial
        case sizeBytes = "size_bytes"
        case mountedAt = "mounted_at"
        case readOnly = "read_only"
        case serialStatus = "serial_status"
        case isProtected = "protected"
        case openedAt = "opened_at"
        case openedWritable = "opened_writable"
    }

    public init(device: String, label: String? = nil, size: String? = nil, fs: String? = "ntfs",
                mountedAt: String? = nil, uuid: String? = nil, serial: String? = nil,
                isProtected: Bool = false, openedAt: String? = nil, openedWritable: Bool? = nil) {
        self.device = device; self.label = label; self.size = size; self.fs = fs
        self.mountedAt = mountedAt; self.uuid = uuid; self.serial = serial
        self.isProtected = isProtected; self.openedAt = openedAt; self.openedWritable = openedWritable
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        device = try c.decode(String.self, forKey: .device)
        label = try c.decodeIfPresent(String.self, forKey: .label)
        sizeBytes = try c.decodeIfPresent(UInt64.self, forKey: .sizeBytes)
        size = try c.decodeIfPresent(String.self, forKey: .size)
        fs = try c.decodeIfPresent(String.self, forKey: .fs)
        mountedAt = try c.decodeIfPresent(String.self, forKey: .mountedAt)
        readOnly = try c.decodeIfPresent(Bool.self, forKey: .readOnly)
        uuid = try c.decodeIfPresent(String.self, forKey: .uuid)
        serial = try c.decodeIfPresent(String.self, forKey: .serial)
        serialStatus = try c.decodeIfPresent(String.self, forKey: .serialStatus)
        // A missing flag must never make a drive look unprotected.
        isProtected = try c.decodeIfPresent(Bool.self, forKey: .isProtected) ?? true
        openedAt = try c.decodeIfPresent(String.self, forKey: .openedAt)
        openedWritable = try c.decodeIfPresent(Bool.self, forKey: .openedWritable)
    }

    /// The name a person knows the drive by.
    public var displayName: String {
        let t = (label ?? "").trimmingCharacters(in: .whitespaces)
        return t.isEmpty ? "Windows drive" : t
    }

    /// "unverified" is a Windows partition macOS cannot identify: a damaged or locked drive.
    /// It belongs in the menu, since every step checks the drive itself, but gets no notice.
    public var isNTFS: Bool { let f = (fs ?? "ntfs").lowercased(); return f.contains("ntfs") || f == "unverified" }
    public var isIdentified: Bool { fs?.lowercased() != "unverified" }
    public var isOpen: Bool { openedAt != nil }
    /// Where the drive's files can be seen in Finder right now, if anywhere.
    public var folder: String? { openedAt ?? mountedAt }
    /// Identity for "one notice per plug-in". Not the uuid: macOS only knows it while the drive
    /// is mounted, so every unmount would look like a new drive.
    public var plugKey: String { device + "|" + (label ?? "") }
}

public enum DriveState: String, Decodable {
    case ok, dirty, journalPending = "journal_pending", hibernated, bitlocker, problems
}

/// `admin health` entry.
public struct HealthEntry: Decodable, Equatable {
    public var device: String
    public var label: String?
    public var serial: String?
    public var sizeBytes: UInt64?
    public var freeBytes: UInt64?
    public var state: DriveState
    public var problems: [String]
    public var windowsReady: Bool
    public var undoLines: Int

    enum CodingKeys: String, CodingKey {
        case device, label, serial, state, problems
        case sizeBytes = "size_bytes", freeBytes = "free_bytes"
        case windowsReady = "windows_ready", undoLines = "undo_lines"
    }

    public init(device: String, label: String? = nil, serial: String? = nil, state: DriveState,
                problems: [String] = [], windowsReady: Bool = true, undoLines: Int = 0) {
        self.device = device; self.label = label; self.serial = serial; self.state = state
        self.problems = problems; self.windowsReady = windowsReady; self.undoLines = undoLines
        self.sizeBytes = nil; self.freeBytes = nil
    }
}

public struct RepairEntry: Decodable, Equatable { public var device: String; public var undoFile: String?; public var state: DriveState?
    enum CodingKeys: String, CodingKey { case device, state; case undoFile = "undo_file" } }
public struct UndoEntry: Decodable, Equatable { public var device: String; public var lines: Int? }
public struct EjectEntry: Decodable, Equatable { public var device: String; public var safeToUnplug: Bool
    enum CodingKeys: String, CodingKey { case device; case safeToUnplug = "safe_to_unplug" } }

public struct IdentityEntry: Decodable, Equatable { public var device: String; public var serial: String? }

/// A failed CLI call, with the CLI's own words.
public struct CLIFailure: Error, Equatable {
    public var code: String
    public var message: String
    public var fix: String?
    public init(code: String, message: String, fix: String? = nil) { self.code = code; self.message = message; self.fix = fix }
    /// The person closed the password dialog: not an error worth showing.
    public var isCancelled: Bool { code == "cancelled" }
}

private struct Header: Decodable {
    var ok: Bool
    var messages: [String]?
    var code: String?
    var message: String?
    var fix: String?
    var error: String?
}
private struct Entries<T: Decodable>: Decodable { var entries: [T]? }

public enum Contract {
    /// Decodes one CLI answer. `nil` entry type means "only success or failure matters".
    public static func decode<T: Decodable>(_ data: Data, as: T.Type) throws -> [T] {
        let dec = JSONDecoder()
        guard let h = try? dec.decode(Header.self, from: data) else {
            throw CLIFailure(code: "bad_output", message: "ntfs-ai gave an answer the app could not read.")
        }
        guard h.ok else {
            let msg = h.message ?? h.error ?? "Something went wrong."
            throw CLIFailure(code: h.code ?? "error", message: msg, fix: h.fix)
        }
        guard let e = try? dec.decode(Entries<T>.self, from: data) else {
            throw CLIFailure(code: "bad_output", message: "ntfs-ai gave an answer the app could not read.")
        }
        return e.entries ?? []
    }
    public static func decodeOK(_ data: Data) throws {
        _ = try decode(data, as: EmptyEntry.self)
    }
}
public struct EmptyEntry: Decodable {}
