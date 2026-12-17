import Foundation

/// Runs the bundled ntfs-ai binary with --json. Never blocks the caller: work happens on a
/// background queue. stdout and stderr are drained at the same time so a chatty child cannot
/// fill a pipe and stall. There is no default timeout, because calls that show a password dialog
/// wait for a person.
public final class CLIClient: @unchecked Sendable {
    public let path: String
    /// The way to root that asks for the password once. Without it, the CLI asks for each step.
    public let root: RootHelper?
    public init(path: String, root: RootHelper? = nil) { self.path = path; self.root = root }

    /// NTFS_AI_CLI wins (tests use a stub); otherwise the binary next to the app's own executable.
    public static func locate(environment: [String: String] = ProcessInfo.processInfo.environment,
                              executableDir: URL?) -> String {
        if let p = environment["NTFS_AI_CLI"], !p.isEmpty { return p }
        return (executableDir ?? URL(fileURLWithPath: ".")).appendingPathComponent("ntfs-ai-cli").path
    }

    public struct Raw { public var status: Int32; public var out: Data; public var err: Data; public var timedOut: Bool }

    /// Blocking; call from a background context only.
    public func runBlocking(_ args: [String], timeout: TimeInterval? = nil, mayAsk: Bool = true) -> Raw {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: path)
        p.arguments = args
        if !mayAsk { p.environment = ProcessInfo.processInfo.environment.merging(["NTFS_AI_NO_PROMPT": "1"]) { $1 } }
        let outPipe = Pipe(), errPipe = Pipe()
        p.standardOutput = outPipe
        p.standardError = errPipe
        p.standardInput = FileHandle.nullDevice
        do { try p.run() } catch {
            return Raw(status: 127, out: Data(), err: Data("could not start: \(error.localizedDescription)".utf8), timedOut: false)
        }
        final class Box: @unchecked Sendable { var data = Data() }
        let outBox = Box(), errBox = Box(), group = DispatchGroup()
        for (pipe, box) in [(outPipe, outBox), (errPipe, errBox)] {
            group.enter()
            DispatchQueue.global().async {
                box.data = pipe.fileHandleForReading.readDataToEndOfFile()
                group.leave()
            }
        }
        final class Flag: @unchecked Sendable { var set = false }
        let timedOut = Flag()
        var timer: DispatchWorkItem?
        if let t = timeout {
            let w = DispatchWorkItem { timedOut.set = true; if p.isRunning { p.terminate() } }
            timer = w
            DispatchQueue.global().asyncAfter(deadline: .now() + t, execute: w)
        }
        p.waitUntilExit()
        timer?.cancel()
        group.wait()
        return Raw(status: p.terminationStatus, out: outBox.data, err: errBox.data, timedOut: timedOut.set)
    }

    /// Runs `ntfs-ai --json <args>` and decodes the entries, or throws a CLIFailure.
    /// `mayAsk`: false makes it answer `needs_password` instead of showing a password box.
    public func call<T: Decodable>(_ args: [String], as type: T.Type, timeout: TimeInterval? = nil, mayAsk: Bool = true) async throws -> [T] {
        let raw = await withCheckedContinuation { (k: CheckedContinuation<Raw, Never>) in
            DispatchQueue.global().async { k.resume(returning: self.runBlocking(["--json"] + args, timeout: timeout, mayAsk: mayAsk)) }
        }
        if raw.timedOut { throw CLIFailure(code: "timed_out", message: "That took longer than expected, so ntfs-ai stopped waiting.") }
        // Failures are JSON on stdout; fall back to stderr if stdout is empty.
        let body = raw.out.isEmpty ? raw.err : raw.out
        do { return try Contract.decode(body, as: type) }
        catch let f as CLIFailure {
            if f.code == "bad_output", raw.status != 0 {
                let text = String(decoding: raw.err.prefix(400), as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
                throw CLIFailure(code: "error", message: text.isEmpty ? f.message : text)
            }
            throw f
        }
    }

    /// A step that may need root. The CLI makes every check it can as the person, and does the step
    /// itself when it can. `asRoot` is the same step for the root side, made here from what the person
    /// chose and never from the CLI's answer.
    private func step<T: Decodable>(_ args: [String], as type: T.Type, asRoot: (RootHelper) async throws -> [T]) async throws -> [T] {
        guard let root, root.usable else { return try await call(args, as: type) }
        do { return try await call(args, as: type, mayAsk: false) }
        catch let f as CLIFailure where f.code == "needs_password" {
            do { return try await asRoot(root) }
            catch is RootHelper.Unavailable { return try await call(args, as: type) }
        }
    }

    // MARK: Commands

    public func drives() async throws -> [DriveEntry] {
        try await call(["drives"], as: DriveEntry.self, timeout: 60).filter { $0.isNTFS }
    }
    /// `serial`: the drive the person was shown. Another one in its place is refused.
    public func open(_ device: String, writable: Bool, serial: String? = nil) async throws {
        let chosen = Attachment(device)
        _ = try await step(["open", device] + (writable ? ["--write"] : []) + (serial.map { ["--expect-serial", $0] } ?? []), as: EmptyEntry.self) { root in
            var serial = serial
            if writable && serial == nil {
                // Nothing is changed on a drive that is not known by its ID, and only root can read that.
                serial = try await root.send(.init("identity", device), as: IdentityEntry.self).first?.serial
                guard chosen != nil, chosen == Attachment(device) else {
                    throw CLIFailure(code: "serial_mismatch", message: "\(device) was unplugged in the meantime. Nothing was opened.")
                }
            }
            return try await root.send(.init("open", device, serial: serial, write: writable), as: EmptyEntry.self)
        }
    }
    public func health(_ device: String) async throws -> HealthEntry {
        guard let h = try await step(["admin", "health", device], as: HealthEntry.self, asRoot: { try await $0.send(.init("health", device), as: HealthEntry.self) }).first
        else { throw CLIFailure(code: "bad_output", message: "ntfs-ai gave an answer the app could not read.") }
        return h
    }
    public func repair(_ device: String, serial: String) async throws -> RepairEntry? {
        try await step(["admin", "repair", device, "--expect-serial", serial], as: RepairEntry.self, asRoot: { try await $0.send(.init("repair", device, serial: serial), as: RepairEntry.self) }).first
    }
    public func undo(_ device: String, serial: String) async throws -> UndoEntry? {
        try await step(["admin", "undo", device, "--expect-serial", serial], as: UndoEntry.self, asRoot: { try await $0.send(.init("undo", device, serial: serial), as: UndoEntry.self) }).first
    }
    /// The CLI ejects as the person first. Root then does what is left, and only to the drive with `serial`, if known.
    public func eject(_ device: String, serial: String? = nil) async throws -> EjectEntry {
        guard let e = try await step(["admin", "eject", device] + (serial.map { ["--expect-serial", $0] } ?? []), as: EjectEntry.self, asRoot: { try await $0.send(.init("eject", device, serial: serial), as: EjectEntry.self) }).first
        else { throw CLIFailure(code: "bad_output", message: "ntfs-ai gave an answer the app could not read.") }
        return e
    }
    /// Turns off the older login notice so a plug-in never produces two. Failure is fine.
    public func turnOffOldAutostart() async {
        _ = try? await call(["autostart", "uninstall"], as: EmptyEntry.self, timeout: 30)
    }
}
