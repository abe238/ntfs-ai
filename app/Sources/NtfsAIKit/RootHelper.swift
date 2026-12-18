import Darwin
import Foundation

/// One password each time the app starts: the private line to ntfs-ai's root side (src/helper.rs).
///
/// Only the app holds this line. The ordinary CLI never sees it, and the app never passes on what the
/// CLI printed: it sends a request made from the button the person pressed. Everything here, the
/// password box included, happens on one queue, so two drives share one box and one line and their
/// steps never mix. It closes with the app, however the app ends.
public final class RootHelper: @unchecked Sendable {
    public struct Request: Encodable, Sendable {
        public var action: String
        public var device: String
        public var serial: String?
        public var write = false
        var id = 0
        public init(_ action: String, _ device: String, serial: String? = nil, write: Bool = false) {
            self.action = action; self.device = device; self.serial = serial; self.write = write
        }
    }

    /// This Mac cannot start it at all. Only then may the app use the password box for each step.
    public struct Unavailable: Error { public init() {} }

    /// A line to a program being started as root. `done` gives up the right to start another.
    public struct Line {
        var fd: Int32, done: () -> Void
        public init(fd: Int32, done: @escaping () -> Void) { self.fd = fd; self.done = done }
    }

    /// Where the steps stand, for the words on the cards.
    public struct Turns: Equatable, Sendable {
        public var running: String?, waiting: [String] = []     // devices
        public var asking = false                               // the password box is up, or about to be
        public init() {}
    }
    public var turns: Turns { lock.withLock { standing } }
    /// Called on any thread after `turns` changed. Set it before the first step.
    public var onTurns: () -> Void = {}
    private var standing = Turns()               // under the lock
    private func note(_ change: (inout Turns) -> Void) { lock.withLock { change(&standing) }; onTurns() }

    private let version: String
    private let start: () throws -> Line
    private let startLimit: Int32
    private let queue = DispatchQueue(label: "ntfs-ai.root")
    private let lock = NSLock()
    private var round = 0, works = true          // under the lock
    private var fd: Int32 = -1, pid: pid_t = 0, lastID = 0      // on the queue only

    /// `start` shows the password box. It throws `Unavailable`, or a `CLIFailure` (code "cancelled"
    /// when the person closed the box).
    public init(version: String, startSeconds: Int = 60, start: @escaping () throws -> Line) {
        self.version = version; self.start = start; startLimit = Int32(startSeconds * 1000)
    }

    public var usable: Bool { lock.withLock { works } }
    private var now: Int { lock.withLock { round } }
    /// Steps still waiting for their turn are dropped.
    private func dropWaiting() { lock.withLock { round += 1 } }

    /// Asks for the password if nobody has yet, runs one step and returns its entries.
    public func send<T: Decodable>(_ r: Request, as type: T.Type) async throws -> [T] {
        let mine = now
        note { $0.waiting.append(r.device) }
        let answer = try await withCheckedThrowingContinuation { k in
            queue.async { k.resume(with: Result { try self.run(r, mine) }) }
        }
        return try Contract.decode(answer, as: type)
    }

    /// Someone else is about to use this Mac. A step that has begun finishes; the next one asks again.
    public func end() {
        dropWaiting()
        queue.async { self.close() }
    }

    private static let dropped = CLIFailure(code: "cancelled", message: "Nothing was done.")

    private struct ID: Decodable { var id: Int }

    private func run(_ r: Request, _ mine: Int) throws -> Data {
        note { t in
            if let i = t.waiting.firstIndex(of: r.device) { t.waiting.remove(at: i) }
            t.running = r.device
        }
        defer { note { $0.running = nil } }
        guard mine == now else { throw Self.dropped }
        // Nothing may come unasked: anything there is the end of the line. Nothing is lost by that.
        if fd >= 0, waits(0) { close() }
        if fd < 0 { try connect() }
        guard mine == now else { close(); throw Self.dropped }
        lastID += 1
        var r = r
        r.id = lastID
        // From the first byte on, no answer means nobody knows what happened. Never send it twice.
        guard let body = try? JSONEncoder().encode(r), write(body + [10]), let answer = line(limit: 8 << 20),
              (try? JSONDecoder().decode(ID.self, from: answer))?.id == lastID else {
            close()
            throw CLIFailure(code: "no_answer", message: "\(r.device): the step run with your password ended without an answer. Check the drive before you try again.")
        }
        return answer
    }

    private func connect() throws {
        guard usable else { throw Unavailable() }
        note { $0.asking = true }
        defer { note { $0.asking = false } }
        let l: Line
        do { l = try start() } catch {
            if error is Unavailable { lock.withLock { works = false } } else { dropWaiting() }      // one box, one answer
            throw error
        }
        defer { l.done() }
        // Nothing was asked of it yet, so a root side that does not come up costs nothing: each step
        // gets its own password box, as without it.
        func gaveUp(_ why: String) -> Unavailable {
            NSLog("ntfs-ai: one password for every step is not possible: %@", why)
            close()
            lock.withLock { works = false }
            return Unavailable()
        }
        fd = l.fd
        _ = fcntl(fd, F_SETFD, FD_CLOEXEC)
        // A write to a line that has ended must be an error, not the end of the app.
        guard fcntl(fd, F_SETNOSIGPIPE, 1) == 0 else { throw gaveUp("the line cannot be used") }
        struct Hello: Decodable { var `protocol`: Int?, pid: pid_t?, version: String?, error: String? }
        guard let said = line(limit: 4096, wait: startLimit), let h = try? JSONDecoder().decode(Hello.self, from: said) else {
            throw gaveUp("it did not answer")
        }
        pid = h.pid ?? 0
        if let why = h.error {
            guard why == "changed" else { throw gaveUp(why) }
            close()
            throw Self.changed
        }
        guard h.protocol == 1, h.version == version else { close(); throw Self.changed }
    }

    private static let changed = CLIFailure(code: "app_changed", message: "The ntfs-ai-cli in the app is not the one this ntfs-ai came with, so it was not started. Quit ntfs-ai and open it again.")

    private func close() {
        guard fd >= 0 else { return }
        Darwin.close(fd)
        fd = -1
        let gone = pid
        pid = 0
        // It ends with the line, after a running step. Only this one: Foundation waits for its own.
        if gone > 1 { DispatchQueue.global().async { var s: Int32 = 0; while waitpid(gone, &s, 0) == -1 && errno == EINTR {} } }
    }

    // MARK: Bytes

    /// Is there something to read, or the end, within `ms`?
    private func waits(_ ms: Int32) -> Bool {
        var p = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
        var n: Int32
        repeat { n = poll(&p, 1, ms) } while n == -1 && errno == EINTR
        return n != 0
    }

    private func write(_ d: Data) -> Bool {
        var rest = d[...]
        while !rest.isEmpty {
            let n = rest.withUnsafeBytes { Darwin.write(fd, $0.baseAddress, $0.count) }
            if n > 0 { rest = rest.dropFirst(n) } else if !(n == -1 && errno == EINTR) { return false }
        }
        return true
    }

    /// One line, or nil when it ends early, grows past `limit`, brings more than one, or (with
    /// `wait`) stays silent that long.
    private func line(limit: Int, wait: Int32 = -1) -> Data? {
        var got = Data(), b = [UInt8](repeating: 0, count: 65536)
        while got.count <= limit {
            guard waits(wait) else { return nil }
            let n = read(fd, &b, b.count)
            if n == -1 && errno == EINTR { continue }
            guard n > 0 else { return nil }
            got.append(contentsOf: b[0..<n])
            if let end = b[0..<n].firstIndex(of: 10) { return end == n - 1 ? got.dropLast() : nil }
        }
        return nil
    }
}

// MARK: The start, as root

public enum RootStart {
    /// What the password starts. It is run by /bin/sh, a file nobody can replace, with -p: without it
    /// the shell gives root up again. The app's own program could have been swapped, so it is copied
    /// to a folder only root can change and compared there, and only that copy runs.
    /// $1 the app's ntfs-ai-cli, $2 its SHA-256, $3 where the folder goes. src/helper.rs knows the
    /// names. Every tool gets an empty environment: shasum is a Perl program and would obey one.
    static let script = """
    umask 077
    exec 2>/dev/null
    run() { /usr/bin/env -i "$@"; }
    fail() { printf '{"error":"%s","pid":%d}\\n' "$1" $$; exit 1; }
    [ ${#2} -eq 64 ] || fail changed
    d=$(run /usr/bin/mktemp -d "$3/ntfs-ai-helper.XXXXXXXX") || fail 'no folder'
    f=$d/ntfs-ai-cli
    run /usr/bin/head -c 268435456 -- "$1" > "$f"
    h=$(run /usr/bin/shasum -a 256 "$f")
    h=${h%% *}
    if [ "$h" != "$2" ]; then
      run /bin/rm -f "$f"; run /bin/rmdir "$d"
      [ ${#h} -eq 64 ] || fail 'no hash'
      fail changed
    fi
    run /bin/chmod 700 "$f"
    exec /usr/bin/env -i PATH=/usr/bin:/bin:/usr/sbin:/sbin "$f" admin --root-helper serve
    """
    public static let shell = "/bin/sh"
    public static func arguments(cli: String, sha256: String, folder: String = "/var/run") -> [String] {
        ["-p", "-c", script, "ntfs-ai", cli, sha256, folder]
    }

    /// The hash to start with, or nil when each step has to use its own password box: a test's CLI, a
    /// run that must never ask, or a build without a lasting signature (the build script leaves the
    /// hash out of those).
    public static func hash(environment: [String: String], info: [String: Any]?) -> String? {
        guard (environment["NTFS_AI_CLI"] ?? "").isEmpty, environment["NTFS_AI_NO_PROMPT"] == nil,
              let h = info?["NtfsAICLISHA256"] as? String, h.count == 64, h.allSatisfy({ "0123456789abcdef".contains($0) }) else { return nil }
        return h
    }
}

/// One plugging-in of a drive. macOS gives a disk's entry in /dev a new number every time it appears,
/// even when the disk gets its old name back.
public struct Attachment: Equatable, Sendable {
    var node: UInt64
    public init?(_ device: String) {
        var s = stat()
        guard lstat(device, &s) == 0 else { return nil }
        node = s.st_ino
    }
}
