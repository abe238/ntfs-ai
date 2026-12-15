import Foundation

/// Decides which drives deserve a "ready" notice: one per plug-in, again after a replug,
/// never for protected drives or ones ntfs-ai already has open.
public struct NoticeTracker {
    private var seen = Set<String>()
    public init() {}

    public mutating func update(_ drives: [DriveEntry]) -> [DriveEntry] {
        let present = Set(drives.map { $0.plugKey })
        seen.formIntersection(present)           // unplugged drives are forgotten
        var fresh: [DriveEntry] = []
        for d in drives where !d.isProtected && d.isIdentified {
            if d.isOpen { seen.insert(d.plugKey); continue }
            if seen.insert(d.plugKey).inserted { fresh.append(d) }
        }
        return fresh
    }
}

public enum Volumes {
    /// Finds the drive that a Finder volume path belongs to (for the Services entries).
    public static func drive(forPath path: String, in drives: [DriveEntry]) -> DriveEntry? {
        let p = (path as NSString).standardizingPath
        return drives.first { d in
            guard let f = d.folder else { return false }
            let root = (f as NSString).standardizingPath
            return p == root || p.hasPrefix(root + "/")
        }
    }
}
