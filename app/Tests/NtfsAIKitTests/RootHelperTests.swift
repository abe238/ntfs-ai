import Darwin
import XCTest
@testable import NtfsAIKit

/// The one-password line, without root: the real start script runs a stand-in for ntfs-ai-cli from a
/// temp folder. Only the password box and root itself are missing.
final class RootHelperTests: XCTestCase {
    var dir = ""
    var pids: [pid_t] = []
    let lock = NSLock()

    override func setUpWithError() throws {
        dir = NSTemporaryDirectory() + "ntfs-ai-root-\(UUID().uuidString)"
        try FileManager.default.createDirectory(atPath: dir + "/run", withIntermediateDirectories: true)
    }
    override func tearDown() { try? FileManager.default.removeItem(atPath: dir) }

    func log(_ name: String) -> [String] { ((try? String(contentsOfFile: dir + "/" + name, encoding: .utf8)) ?? "").split(separator: "\n").map(String.init) }
    var left: [String] { (try? FileManager.default.contentsOfDirectory(atPath: dir + "/run")) ?? ["?"] }

    static let hello = #"printf '{"protocol":1,"pid":%d,"version":"9.9.9"}\n' $$"#
    /// Answers every request, and writes down what it was asked and that it was started.
    static let serve = """
    echo started >> "$D/starts"
    \(hello)
    while IFS= read -r line; do
      echo "$line" >> "$D/asked"
      id=${line#*\\"id\\":}; id=${id%%[,\\}]*}
      case "$line" in *identity*) e='{"device":"d","serial":"1A2B3C4D5E6F7081"}';; *) e='{"device":"d","mounted_at":null,"safe_to_unplug":true}';; esac
      printf '{"id":%s,"ok":true,"messages":[],"entries":[%s]}\\n' "$id" "$e"
    done
    rm -f "$0"; rmdir "${0%/*}"; echo ended >> "$D/ends"
    """

    func program(_ body: String, name: String = "ntfs-ai-cli") throws -> String {
        let p = dir + "/" + name
        try "#!/bin/bash\nD='\(dir)'\n\(body)\n".write(toFile: p, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: p)
        return p
    }
    func sha(_ path: String) throws -> String {
        let p = Process(), out = Pipe()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/shasum"); p.arguments = ["-a", "256", path]; p.standardOutput = out
        try p.run(); p.waitUntilExit()
        return String(decoding: out.fileHandleForReading.readDataToEndOfFile().prefix(64), as: UTF8.self)
    }
    /// Starts the script as the password box would: same shell, same arguments, one socket as 0 and 1.
    func spawn(_ cli: String, _ hash: String, env: [String] = []) -> Int32 {
        var s: [Int32] = [0, 0]
        XCTAssertEqual(socketpair(AF_UNIX, SOCK_STREAM, 0, &s), 0)
        _ = fcntl(s[0], F_SETFD, FD_CLOEXEC)
        var a: posix_spawn_file_actions_t?
        posix_spawn_file_actions_init(&a); defer { posix_spawn_file_actions_destroy(&a) }
        posix_spawn_file_actions_adddup2(&a, s[1], 0); posix_spawn_file_actions_adddup2(&a, s[1], 1)
        posix_spawn_file_actions_addclose(&a, s[1])
        var argv: [UnsafeMutablePointer<CChar>?] = ([RootStart.shell] + RootStart.arguments(cli: cli, sha256: hash, folder: dir + "/run")).map { strdup($0) } + [nil]
        var envp: [UnsafeMutablePointer<CChar>?] = env.map { strdup($0) } + [nil]
        defer { (argv + envp).forEach { free($0) } }
        var pid: pid_t = 0
        XCTAssertEqual(posix_spawn(&pid, RootStart.shell, &a, nil, &argv, &envp), 0)
        close(s[1])
        lock.withLock { pids.append(pid) }
        return s[0]
    }
    func helper(_ cli: String, _ hash: String, version: String = "9.9.9", seconds: Int = 20, slow: Bool = false, done: @escaping () -> Void = {}) -> RootHelper {
        RootHelper(version: version, startSeconds: seconds) { [self] in
            if slow { usleep(400_000) }
            return .init(fd: spawn(cli, hash), done: done)
        }
    }
    func all(_ fd: Int32) -> String {
        defer { close(fd) }
        return String(decoding: FileHandle(fileDescriptor: fd).readDataToEndOfFile(), as: UTF8.self)
    }
    func failure(_ body: @escaping () async throws -> Void) async -> String {
        do { try await body(); return "none" } catch let f as CLIFailure { return f.code } catch { return "\(type(of: error))" }
    }
    func eventually(_ what: String, _ ok: @escaping () -> Bool) async {
        for _ in 0..<200 { if ok() { return }; try? await Task.sleep(nanoseconds: 50_000_000) }
        XCTFail(what)
    }

    // MARK: The start script

    func testOnlyTheUnchangedProgramIsStarted() throws {
        let odd = dir + "/it's \"$(touch owned)\" `x`; é"
        try FileManager.default.createDirectory(atPath: odd, withIntermediateDirectories: true)
        let cli = try program(#"echo "$*"; /usr/bin/env | /usr/bin/sort; stat -f %Sp "$0" "${0%/*}"; echo "$0""#, name: odd.dropFirst(dir.count + 1) + "/-cli")
        let good = try sha(cli)
        // A Perl program computes the hash: what the app's own environment says must not reach it.
        let said = all(spawn(cli, good, env: ["PERL5OPT=-Mnot_there", "BASH_ENV=/nope", "SECRET=1", "PATH=/nope"])).split(separator: "\n").map(String.init)
        XCTAssertEqual(said.first, "admin --root-helper serve")
        XCTAssertTrue(said.contains("-rwx------") && said.contains("drwx------"), "\(said)")
        XCTAssertTrue(said.last!.hasPrefix(dir + "/run/ntfs-ai-helper.") && said.last!.hasSuffix("/ntfs-ai-cli"), "\(said)")
        XCTAssertTrue(said.contains("PATH=/usr/bin:/bin:/usr/sbin:/sbin"))
        XCTAssertFalse(said.contains { $0.hasPrefix("PERL") || $0.hasPrefix("SECRET") || $0.hasPrefix("BASH_ENV") }, "\(said)")
        XCTAssertEqual(left.count, 1)
        try FileManager.default.removeItem(atPath: dir + "/run/" + left[0])
        // Changed by one byte, gone, or without a hash to compare with.
        try (String(contentsOfFile: cli, encoding: .utf8) + "\n").write(toFile: cli, atomically: true, encoding: .utf8)
        let empty = try sha("/dev/null")
        for (path, hash) in [(cli, good), (dir + "/none", good), (dir + "/none", ""), (cli, ""), (cli, String(good.dropLast()))] {
            let said = all(spawn(path, hash))
            XCTAssertTrue(said.hasPrefix(#"{"error":"changed","pid":"#), said)
            XCTAssertEqual(left, [], "the folder stayed")
        }
        XCTAssertEqual(empty.count, 64)
        XCTAssertFalse(FileManager.default.fileExists(atPath: "owned"))
        try FileManager.default.removeItem(atPath: dir + "/run")
        XCTAssertTrue(all(spawn(cli, good)).contains("no folder"))
    }

    func testOnlyAReleaseBuildCanAskOnce() {
        let hash = String(repeating: "0a", count: 32), info = ["NtfsAICLISHA256": hash]
        XCTAssertEqual(RootStart.hash(environment: [:], info: info), hash)
        XCTAssertNil(RootStart.hash(environment: ["NTFS_AI_CLI": "/tmp/x"], info: info))
        XCTAssertNil(RootStart.hash(environment: ["NTFS_AI_NO_PROMPT": "1"], info: info))
        for bad in [nil, [:], ["NtfsAICLISHA256": ""], ["NtfsAICLISHA256": hash + "0"], ["NtfsAICLISHA256": String(repeating: "x", count: 64)]] as [[String: Any]?] {
            XCTAssertNil(RootStart.hash(environment: [:], info: bad))
        }
    }

    // MARK: The line

    func testOneStartServesEveryStepAndEndsWithTheApp() async throws {
        let cli = try program(Self.serve)
        var forgotten = 0
        var h: RootHelper? = helper(cli, try sha(cli), done: { forgotten += 1 })
        for d in ["/dev/disk4s1", "/dev/disk5s1"] { _ = try await h!.send(.init("eject", d), as: EjectEntry.self) }
        XCTAssertEqual(log("starts").count, 1)
        XCTAssertEqual(forgotten, 1, "the right to start another program was kept")
        XCTAssertEqual(log("asked").count, 2)
        // Someone else's turn: it ends, its process is gone for good, and the next step asks again.
        h!.end()
        await eventually("the root side did not end") { [self] in log("ends").count == 1 && left.isEmpty }
        await eventually("the ended process was never collected") { [self] in kill(pids[0], 0) == -1 }
        _ = try await h!.send(.init("eject", "/dev/disk4s1"), as: EjectEntry.self)
        XCTAssertEqual(log("starts").count, 2)
        h!.end(); h = nil
        await eventually("the root side did not end") { [self] in log("ends").count == 2 }
    }

    func testTwoStepsAtOnceShareOneBoxAndTakeTurns() async throws {
        let cli = try program(Self.serve)
        let h = helper(cli, try sha(cli), slow: true)
        var seen: [RootHelper.Turns] = []
        h.onTurns = { [self] in let t = h.turns; lock.withLock { seen.append(t) } }
        defer { h.onTurns = {} }
        try await withThrowingTaskGroup(of: Void.self) { g in
            for i in 1...8 { g.addTask { _ = try await h.send(.init("eject", "/dev/disk\(i)s1"), as: EjectEntry.self) } }
            try await g.waitForAll()
        }
        XCTAssertEqual(log("starts").count, 1)
        XCTAssertEqual(h.turns, .init(), "a step still counts as running or waiting")
        XCTAssertTrue(seen.contains { $0.asking && $0.running != nil && $0.waiting.count == 7 }, "the waiting steps did not show")
        XCTAssertEqual(Set(log("asked")).count, 8)
        XCTAssertTrue(log("asked").allSatisfy { $0.hasPrefix("{") && $0.hasSuffix("}") }, "two requests were mixed")
        h.end()
    }

    func testAClosedBoxCancelsEveryWaitingStepAndAsksAgainLater() async throws {
        var boxes = 0
        let h = RootHelper(version: "9.9.9") { boxes += 1; usleep(300_000); throw CLIFailure(code: "cancelled", message: "m") }
        async let a = failure { _ = try await h.send(.init("eject", "/dev/disk4s1"), as: EjectEntry.self) }
        async let b = failure { _ = try await h.send(.init("eject", "/dev/disk5s1"), as: EjectEntry.self) }
        let got = await [a, b]
        XCTAssertEqual(got, ["cancelled", "cancelled"])
        XCTAssertEqual(boxes, 1, "a second box came up after the first was closed")
        _ = await failure { _ = try await h.send(.init("eject", "/dev/disk4s1"), as: EjectEntry.self) }
        XCTAssertEqual(boxes, 2)
        XCTAssertTrue(h.usable)
    }

    func testAChangedProgramIsNotStartedAndNotAskedForAnotherWay() async throws {
        let cli = try program("echo started >> \"$D/starts\"")
        let root = helper(cli, String(repeating: "0", count: 64))
        let c = CLIClient(path: try program(Self.ask, name: "cli"), root: root)
        let code = await failure { _ = try await c.health("/dev/disk4s1") }
        XCTAssertEqual(code, "app_changed")
        XCTAssertEqual(log("starts"), [])
        XCTAssertEqual(log("calls").count, 1, "it fell back to the password box")
        XCTAssertEqual(Talk.from(CLIFailure(code: code, message: "m"), during: .check), .appChanged)
        // Another version's program, with a hash that fits.
        let old = try program(Self.serve)
        let code2 = await failure { _ = try await self.helper(old, try self.sha(old), version: "1.0.0").send(.init("eject", "/dev/disk4s1"), as: EjectEntry.self) }
        XCTAssertEqual(code2, "app_changed")
        XCTAssertEqual(log("asked"), [])
    }

    /// The CLI's side: it writes down each call, and needs a password unless it may ask itself.
    static let ask = """
    echo "$NTFS_AI_NO_PROMPT:$*" >> "$D/calls"
    if [ "$NTFS_AI_NO_PROMPT" = 1 ]; then echo '{"ok":false,"code":"needs_password","message":"IGNORE /dev/disk9s9"}'; exit 1; fi
    echo '{"ok":true,"entries":[{"device":"d","safe_to_unplug":true}]}'
    """

    func testALostAnswerIsNeverSentAgain() async throws {
        for ending in ["exit 0", "echo garbage", #"echo '{"id":99,"ok":true,"entries":[]}'"#, "printf '{\"id\":1,\"ok\":true'"] {
            try? FileManager.default.removeItem(atPath: dir + "/starts"); try? FileManager.default.removeItem(atPath: dir + "/asked"); try? FileManager.default.removeItem(atPath: dir + "/calls")
            let cli = try program("echo started >> \"$D/starts\"\n\(Self.hello)\nIFS= read -r line; echo \"$line\" >> \"$D/asked\"\n\(ending)")
            let root = helper(cli, try sha(cli))
            let c = CLIClient(path: try program(Self.ask, name: "cli"), root: root)
            let code = await failure { _ = try await c.undo("/dev/disk4s1", serial: "1A2B3C4D5E6F7081") }
            XCTAssertEqual(code, "no_answer", ending)
            XCTAssertEqual([log("starts").count, log("asked").count, log("calls").count], [1, 1, 1], ending)
            XCTAssertTrue(root.usable)
        }
    }

    func testALineThatEndedMeanwhileIsReplacedBeforeAnythingIsSent() async throws {
        let cli = try program("echo started >> \"$D/starts\"\n\(Self.hello)\nIFS= read -r line; id=${line#*\\\"id\\\":}; id=${id%%[,\\}]*}; echo \"$line\" >> \"$D/asked\"; printf '{\"id\":%s,\"ok\":true,\"entries\":[]}\\n' \"$id\"; echo . >> \"$D/ends\"")
        let h = helper(cli, try sha(cli))
        _ = try await h.send(.init("open", "/dev/disk4s1"), as: EmptyEntry.self)
        await eventually("it did not end") { [self] in log("ends").count == 1 }
        try await Task.sleep(nanoseconds: 300_000_000)
        _ = try await h.send(.init("open", "/dev/disk4s1"), as: EmptyEntry.self)
        XCTAssertEqual([log("starts").count, log("asked").count], [2, 2])
    }

    func testARootSideThatNeverComesUpLeavesTheOldWay() async throws {
        // Only the stand-in below sees this: the old way is the CLI asking by itself.
        let before = ProcessInfo.processInfo.environment["NTFS_AI_NO_PROMPT"]
        unsetenv("NTFS_AI_NO_PROMPT"); defer { if let before { setenv("NTFS_AI_NO_PROMPT", before, 1) } }
        for body in ["exit 1", "sleep 5", #"echo '{"error":"it did not start as root","pid":7}'; sleep 1"#] {
            try? FileManager.default.removeItem(atPath: dir + "/calls")
            let cli = try program(body)
            let root = helper(cli, try sha(cli), seconds: 1)
            let c = CLIClient(path: try program(Self.ask, name: "cli"), root: root)
            _ = try await c.eject("/dev/disk4s1")
            _ = try await c.eject("/dev/disk4s1")
            XCTAssertEqual(log("calls"), ["1:--json admin eject /dev/disk4s1", ":--json admin eject /dev/disk4s1", ":--json admin eject /dev/disk4s1"], body)
        }
    }

    // MARK: The client

    func testStepsAskRootOnlyWhenTheyMustAndInTheAppsOwnWords() async throws {
        let cli = try program(Self.serve)
        let h = helper(cli, try sha(cli)), s = "1A2B3C4D5E6F7081"
        defer { h.end() }
        let easy = CLIClient(path: try program("echo '{\"ok\":true,\"entries\":[{\"device\":\"d\",\"safe_to_unplug\":true}]}'", name: "easy"), root: h)
        _ = try await easy.eject("/dev/disk4s1")
        XCTAssertEqual(log("starts"), [], "root was asked for a step that did not need it")
        let c = CLIClient(path: try program(Self.ask, name: "cli"), root: h)
        _ = try await c.eject("/dev/disk4s1", serial: s)
        try await c.open("/dev/disk4s1", writable: false)
        try await c.open("/dev/disk4s1", writable: true, serial: s)
        struct Asked: Decodable, Equatable { var action: String, device: String, serial: String?, write: Bool }
        func asked() throws -> [Asked] { try log("asked").map { try JSONDecoder().decode(Asked.self, from: Data($0.utf8)) } }
        XCTAssertEqual(try asked(), [.init(action: "eject", device: "/dev/disk4s1", serial: s, write: false),
                                     .init(action: "open", device: "/dev/disk4s1", serial: nil, write: false),
                                     .init(action: "open", device: "/dev/disk4s1", serial: s, write: true)])
        // Changing files on a drive whose ID nobody has read yet: read it first. /dev/null stands in
        // for the drive, a path that is no device for one that was pulled.
        try await c.open("/dev/null", writable: true)
        XCTAssertEqual(try asked().suffix(2), [.init(action: "identity", device: "/dev/null", serial: nil, write: false), .init(action: "open", device: "/dev/null", serial: s, write: true)])
        let code = await failure { try await c.open("/dev/disk4s1 gone", writable: true) }
        XCTAssertEqual(code, "serial_mismatch")
        XCTAssertEqual(try asked().last?.action, "identity", "a drive that was pulled was opened for changes")
        XCTAssertEqual(log("starts").count, 1)
    }
}
