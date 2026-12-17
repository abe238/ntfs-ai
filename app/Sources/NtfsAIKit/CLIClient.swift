import Foundation

/// Runs the bundled ntfs-ai binary with --json. Never blocks the caller: work happens on a
/// background queue. stdout and stderr are drained at the same time so a chatty child cannot
/// fill a pipe and stall. There is no default timeout, because calls that show a password dialog
/// wait for a person.
public final class CLIClient: @unchecked Sendable {
    public let path: String
    public init(path: String) { self.path = path }

    /// NTFS_AI_CLI wins (tests use a stub); otherwise the binary next to the app's own executable.
    public static func locate(environment: [String: String] = ProcessInfo.processInfo.environment,
                              executableDir: URL?) -> String {
        if let p = environment["NTFS_AI_CLI"], !p.isEmpty { return p }
        return (executableDir ?? URL(fileURLWithPath: ".")).appendingPathComponent("ntfs-ai-cli").path
    }

    public struct Raw { public var status: Int32; public var out: Data; public var err: Data; public var timedOut: Bool }

    /// Blocking; call from a background context only.
    public func runBlocking(_ args: [String], timeout: TimeInterval? = nil) -> Raw {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: path)
        p.arguments = args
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
    public func call<T: Decodable>(_ args: [String], as type: T.Type, timeout: TimeInterval? = nil) async throws -> [T] {
        let raw = await withCheckedContinuation { (k: CheckedContinuation<Raw, Never>) in
            DispatchQueue.global().async { k.resume(returning: self.runBlocking(["--json"] + args, timeout: timeout)) }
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

    // MARK: Commands

    public func drives() async throws -> [DriveEntry] {
        try await call(["drives"], as: DriveEntry.self, timeout: 60).filter { $0.isNTFS }
    }
    /// `serial`: the drive the person was shown. Another one in its place is refused.
    public func open(_ device: String, writable: Bool, serial: String? = nil) async throws {
        _ = try await call(["open", device] + (writable ? ["--write"] : []) + (serial.map { ["--expect-serial", $0] } ?? []), as: EmptyEntry.self)
    }
    public func health(_ device: String) async throws -> HealthEntry {
        guard let h = try await call(["admin", "health", device], as: HealthEntry.self).first
        else { throw CLIFailure(code: "bad_output", message: "ntfs-ai gave an answer the app could not read.") }
        return h
    }
    public func repair(_ device: String, serial: String) async throws -> RepairEntry? {
        try await call(["admin", "repair", device, "--expect-serial", serial], as: RepairEntry.self).first
    }
    public func undo(_ device: String, serial: String) async throws -> UndoEntry? {
        try await call(["admin", "undo", device, "--expect-serial", serial], as: UndoEntry.self).first
    }
    public func eject(_ device: String) async throws -> EjectEntry {
        guard let e = try await call(["admin", "eject", device], as: EjectEntry.self).first
        else { throw CLIFailure(code: "bad_output", message: "ntfs-ai gave an answer the app could not read.") }
        return e
    }
    /// Turns off the older login notice so a plug-in never produces two. Failure is fine.
    public func turnOffOldAutostart() async {
        _ = try? await call(["autostart", "uninstall"], as: EmptyEntry.self, timeout: 30)
    }
}
