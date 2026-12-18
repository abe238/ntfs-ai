import XCTest
@testable import NtfsAIKit

final class KitTests: XCTestCase {
    static let drivesJSON = #"{"ok":true,"command":"drives","messages":["x"],"entries":[{"device":"/dev/disk4s1","label":"OLD PC","size_bytes":500107862016,"size":"500.1 GB","fs":"ntfs","mounted_at":"/Volumes/OLD PC","read_only":true,"uuid":"0F0F0F0F-0000-4000-8000-000000000001","serial":null,"serial_status":"needs_sudo","protected":false,"opened_at":null,"opened_writable":null}]}"#
    static let openedJSON = #"{"ok":true,"command":"drives","messages":[],"entries":[{"device":"/dev/disk4s1","label":"OLD PC","size_bytes":500107862016,"size":"500.1 GB","fs":"ntfs","mounted_at":null,"read_only":null,"uuid":"0F0F0F0F-0000-4000-8000-000000000001","serial":null,"serial_status":"needs_sudo","protected":false,"opened_at":"/Volumes/OLD PC","opened_writable":false}]}"#

    func drives(_ s: String) throws -> [DriveEntry] { try Contract.decode(Data(s.utf8), as: DriveEntry.self) }

    func testDecodeContractSamples() throws {
        let d = try drives(Self.drivesJSON)[0]
        XCTAssertEqual(d.displayName, "OLD PC"); XCTAssertFalse(d.isProtected); XCTAssertFalse(d.isOpen)
        XCTAssertEqual(d.folder, "/Volumes/OLD PC")
        let o = try drives(Self.openedJSON)[0]
        XCTAssertTrue(o.isOpen); XCTAssertEqual(o.openedWritable, false)
        let h = try Contract.decode(Data(#"{"ok":true,"command":"admin","messages":[],"entries":[{"action":"health","device":"/dev/disk4s1","label":"OLD PC","serial":null,"size_bytes":1,"free_bytes":null,"state":"journal_pending","problems":["a"],"windows_ready":false,"undo_lines":3}]}"#.utf8), as: HealthEntry.self)[0]
        XCTAssertEqual(h.state, .journalPending); XCTAssertEqual(h.undoLines, 3); XCTAssertNil(h.serial)
        let e = try Contract.decode(Data(#"{"ok":true,"command":"admin","messages":[],"entries":[{"action":"eject","device":"/dev/disk4s1","safe_to_unplug":false}]}"#.utf8), as: EjectEntry.self)[0]
        XCTAssertFalse(e.safeToUnplug)
    }

    func testMissingProtectedFlagMeansProtected() throws {
        let d = try drives(#"{"ok":true,"command":"drives","entries":[{"device":"/dev/disk9s1"}]}"#)[0]
        XCTAssertTrue(d.isProtected)
    }

    func testFailureKeepsCliWords() {
        let j = #"{"ok":false,"command":"admin","messages":[],"code":"needs_password","message":"M","fix":"F","error":"E"}"#
        XCTAssertThrowsError(try Contract.decodeOK(Data(j.utf8))) { XCTAssertEqual($0 as? CLIFailure, CLIFailure(code: "needs_password", message: "M", fix: "F")) }
        let c = #"{"ok":false,"command":"admin","code":"cancelled","message":"closed"}"#
        XCTAssertThrowsError(try Contract.decodeOK(Data(c.utf8))) { XCTAssertTrue(($0 as! CLIFailure).isCancelled) }
    }

    func testNoticeOncePerPlugInAndAgainAfterReplug() throws {
        var t = NoticeTracker()
        let a = try drives(Self.drivesJSON)
        XCTAssertEqual(t.update(a).count, 1)
        XCTAssertEqual(t.update(a).count, 0, "same listing twice")
        XCTAssertEqual(t.update([]).count, 0)
        XCTAssertEqual(t.update(a).count, 1, "replug")
    }

    func testAThingThatKeepsHappeningIsStoppedAndGetsAnotherChance() {
        var b = Breaker(limit: 3, window: 10, rest: 60)
        XCTAssertEqual([0, 1, 2].map { b.wait($0) }, [0, 0, 0])
        XCTAssertEqual(b.wait(3), 60, "one too many")
        XCTAssertEqual(b.wait(43), 20, "asking during the rest does not make it longer")
        XCTAssertEqual([63, 64, 65].map { b.wait($0) }, [0, 0, 0], "a fresh start after it")
        XCTAssertEqual(b.wait(66), 60)
        var slow = Breaker(limit: 3, window: 10, rest: 60)
        XCTAssertTrue(stride(from: 0.0, to: 1000, by: 5).allSatisfy { slow.wait($0) == 0 }, "ordinary use never meets it")
        // A drive that drops out every second for an hour.
        var looks = Breaker(limit: 20, window: 60, rest: 60), n = 0
        for s in 0..<3600 where looks.wait(Double(s)) == 0 { n += 1 }
        XCTAssertLessThanOrEqual(n, 20 * 46)
    }

    func testAfterThreeStartsThatDidNotLastALoginWaitsForAPerson() {
        let name = "ntfs-ai-test-\(UUID().uuidString)", store = UserDefaults(suiteName: name)!
        defer { store.removePersistentDomain(forName: name) }
        let g = StartGuard(store)
        XCTAssertEqual((0..<3).map { _ in g.begin(atLogin: true) }, [false, false, false])
        XCTAssertTrue(g.begin(atLogin: true))
        XCTAssertTrue(g.begin(atLogin: true), "it stays that way")
        XCTAssertFalse(g.begin(atLogin: false), "a person who opens the app always gets it")
        g.wentWell()
        XCTAssertFalse(g.begin(atLogin: true))
        store.set(-5, forKey: StartGuard.key)
        XCTAssertFalse(g.begin(atLogin: true))
    }

    func testNoNoticeForProtectedOrAlreadyOpen() throws {
        var t = NoticeTracker()
        XCTAssertEqual(t.update([DriveEntry(device: "/dev/disk0s2", isProtected: true)]).count, 0)
        XCTAssertEqual(t.update(try drives(Self.openedJSON)).count, 0)
        // opening it ourselves, then it shows as mounted again, must not notify
        XCTAssertEqual(t.update(try drives(Self.drivesJSON)).count, 0)
    }

    func acts(_ c: Card) -> [Act] { [c.main, c.other].compactMap { $0?.act } + c.more.map { $0.act } }
    func card(_ t: Talk?, open: Bool? = nil, health: HealthEntry? = nil, details: String? = nil) -> Card {
        Card.make(DriveEntry(device: "/dev/disk4s1", label: "OLD PC", size: "500.1 GB", openedAt: open == nil ? nil : "/Volumes/OLD PC", openedWritable: open),
                  Mind(talk: t, details: details, health: health))
    }
    static let tooOld = "Writing in Finder needs macOS 13.3 or later, because earlier versions can lose data this way. The update is free. Opening the drive to read still works."
    static let talks: [Talk] = [.askChange, .askFinish, .finishLater, .askUndo(1), .askUndo(12), .trouble(.asleep), .trouble(.needsWindows),
        .trouble(.unfinished), .trouble(.locked), .trouble(.damaged), .inUse(nil, .eject), .inUse("Photos", .eject), .inUse(nil, .open), .inUse(nil, .finish), .pulledBefore, .cutOff, .notConfirmed, .changeAfterReplug, .finished,
        .undone(nil), .undone(1), .undoPartly, .wrongDrive, .cannotTellDrive, .listUnclear, .maybeFinished, .macOSTooOld(tooOld)] + Step.allCases.map { .failed($0) }

    func testAReadyDriveHasOneObviousStep() throws {
        let c = Card.make(try drives(Self.drivesJSON)[0], Mind())
        XCTAssertEqual(c.line, "500 GB"); XCTAssertNil(c.text)
        XCTAssertEqual(c.main, Choice("Open", .open)); XCTAssertEqual(c.other?.act, .eject)
        XCTAssertEqual(c.more.map { $0.act }, [.askChange, .check])
    }

    /// Nothing that writes to a drive is one press away: a question always comes first.
    func testEveryChangeIsAskedFirst() {
        let writes: Set<Act> = [.change, .finish, .undo]
        let asks: [Talk: Act] = [.askChange: .change, .askFinish: .finish, .askUndo(1): .undo, .askUndo(12): .undo]
        for t in Self.talks { for o in [nil, false, true] as [Bool?] {
            let found = Set(acts(card(t, open: o))).intersection(writes)
            XCTAssertEqual(found, asks[t].map { [$0] } ?? [], "\(t)")
        } }
        for o in [nil, false, true] as [Bool?] { XCTAssertTrue(Set(acts(card(nil, open: o))).isDisjoint(with: writes)) }
    }

    func testUndoOnlyWhenThereIsSomethingToUndo() {
        let h = HealthEntry(device: "/dev/disk4s1", serial: "S", state: .ok, undoLines: 5)
        XCTAssertTrue(acts(card(nil, health: h)).contains(.askUndo)); XCTAssertFalse(acts(card(nil)).contains(.askUndo))
    }

    func testProtectedOnlyOffersEjectWhateverHappened() {
        let d = DriveEntry(device: "/dev/disk0s2", label: "Mac Disk", isProtected: true)
        for t in Self.talks { XCTAssertEqual(acts(Card.make(d, Mind(talk: t))), [.eject]) }
    }

    func testNothingToPressWhileWorking() {
        for s in Step.allCases {
            let c = Card.make(DriveEntry(device: "/dev/disk4s1", label: "OLD PC"), Mind(step: s, talk: .askChange))
            XCTAssertEqual(acts(c), []); XCTAssertEqual(c.art, .working)
        }
        for s in [Step.finish, .undo, .eject] { XCTAssertTrue(Card.working("X", s, changing: true).text!.contains("don't unplug")) }
    }

    /// Nobody is told to expect a password box that will not come, or that a drive is being checked when it waits.
    func testAWaitingDriveSaysSoAndOnlyARealPasswordBoxIsMentioned() {
        let a = DriveEntry(device: "/dev/disk4s1", label: "OLD PC"), b = DriveEntry(device: "/dev/disk5s1", label: "PHOTOS")
        var t = RootHelper.Turns()
        t.running = a.device; t.waiting = [b.device]; t.asking = true
        XCTAssertEqual(Hold.of(a, in: [a, b], t), .password); XCTAssertEqual(Hold.of(b, in: [a, b], t), .turn("OLD PC"))
        t.asking = false
        XCTAssertNil(Hold.of(a, in: [a, b], t)); XCTAssertEqual(Hold.of(a, in: [a, b], nil), .maybePassword)
        for s in Step.allCases {
            let c = { (h: Hold?) in Card.make(b, Mind(step: s, hold: h)) }
            XCTAssertFalse((c(nil).text ?? "").contains("password"))
            XCTAssertTrue(c(.password).text!.contains("password")); XCTAssertTrue(c(.maybePassword).text!.contains("password"))
            XCTAssertTrue(c(.turn("OLD PC")).line.contains("Waiting")); XCTAssertTrue(c(.turn("OLD PC")).text!.contains("OLD PC is first"))
        }
    }

    func testAnOpenDriveOffersOnlyWhatCanWork() {
        XCTAssertEqual(acts(card(nil, open: false)), [.show, .eject, .askChange])
        XCTAssertEqual(acts(card(nil, open: true)), [.show, .eject])
        XCTAssertTrue(card(nil, open: true).text!.contains("Eject before you unplug"))
    }

    func testPlainShortWords() {
        var all = Self.talks.map { card($0, details: "tech") } + Step.allCases.map { Card.working("OLD PC", $0, changing: true) } + [.safe("OLD PC"), .unsure("OLD PC"), .pulled("OLD PC")]
        for u in [true, false] { let a = Words.access(afterUpdate: u); all.append(Card(art: .resting, name: "", line: a.title, text: a.text)) }
        for c in all {
            let said = (c.line + " " + (c.text ?? "")).lowercased()
            for bad in ["mount", "device", "dirty", "/dev/", "journal", "volume", "ntfs ", "partition", "hibernat", "metadata", "chkdsk", "`", "serial"] {
                XCTAssertFalse(said.contains(bad), "\(bad) in: \(said)")
            }
            XCTAssertLessThanOrEqual(c.line.count, 34, c.line)
            XCTAssertLessThanOrEqual((c.text ?? "").split(separator: " ").count, 42, c.text ?? "")
        }
    }

    /// Technical words stay behind "Details", for every code the CLI can answer with.
    func testCliWordsOnlyInDetails() {
        for code in ["hibernated", "dirty", "journal_pending", "bitlocker", "busy", "serial_mismatch", "undo_incomplete", "other", "timed_out", "made_up"] {
            for s in Step.allCases {
                let t = Talk.from(CLIFailure(code: code, message: "/dev/disk4s1 RAW"), during: s)!
                let c = card(t, details: "/dev/disk4s1 RAW")
                XCTAssertFalse((c.line + (c.text ?? "")).contains("RAW"))
                XCTAssertEqual(c.details, "/dev/disk4s1 RAW", "\(code) during \(s)")
            }
        }
        XCTAssertNil(Talk.from(CLIFailure(code: "cancelled", message: ""), during: .open))
    }

    /// The command's own words, and no advice that cannot help.
    func testAMacTooOldForChangesIsToldSo() {
        let c = card(Talk.from(CLIFailure(code: "macos_too_old", message: Self.tooOld), during: .change))
        XCTAssertEqual(c.text, Self.tooOld)
        XCTAssertEqual(acts(c), [.open, .eject])
    }

    func testOnlyMountsOfOurOwnAreOurs() {
        let hex = "0123456789abcdef", user = "/private/var/folders/ab/cdefgh0000gn"
        for ours in ["localhost:/", "</private/var/run/ntfs-ai-mount.\(hex)/nfs>:/", "<\(user)/C/ntfs-ai-mount.\(hex)/nfs>:/"] { XCTAssertTrue(isOurMount(ours), ours) }
        for other in ["", "<>:/", "</tmp/s>:/", "server:/", "localhost:/x", "</private/var/run/ntfs-ai-mount.\(hex)/nfs>:/x", "</private/var/run/ntfs-ai-mount.\(hex)/nfs>:/\n",
                      "</private/var/run/ntfs-ai-mount.\(hex)0/nfs>:/", "</private/var/run/ntfs-ai-mount.\(hex.uppercased())/nfs>:/", "<\(user)/T/ntfs-ai-mount.\(hex)/nfs>:/",
                      "</private/tmp/ntfs-ai-mount.\(hex)/nfs>:/"] { XCTAssertFalse(isOurMount(other), other) }
    }

    func testEveryHealthStateHasACard() {
        for st in [DriveState.dirty, .journalPending, .hibernated, .bitlocker, .problems] { XCTAssertNotNil(Talk.from(HealthEntry(device: "x", state: st))) }
        XCTAssertNil(Talk.from(HealthEntry(device: "x", state: .ok)))
        XCTAssertTrue(acts(card(.trouble(.unfinished))).contains(.askFinish))
        XCTAssertFalse(acts(card(.trouble(.locked))).contains(.open))
    }

    func testNeverSaysSafeAfterAFailedEject() {
        for code in ["dirty", "busy", "other", "timed_out"] {
            let c = card(Talk.from(CLIFailure(code: code, message: ""), during: .eject))
            XCTAssertFalse((c.line + (c.text ?? "")).lowercased().contains("safe to")); XCTAssertEqual(c.main?.act, .eject)
        }
    }

    /// Windows' ordinary Shut down is not a full one, so the safe answer is the obvious button.
    func testFinishingPointsToTheOldPCFirst() {
        XCTAssertEqual(card(.askFinish).main?.act, .finishLater); XCTAssertEqual(card(.askFinish).other?.act, .finish)
        XCTAssertTrue(card(.finishLater).text!.contains("normal shutdown isn't enough"))
    }

    func testTheEjectTextHoldsWhileTheListChanges() {
        let closed = DriveEntry(device: "/dev/disk4s1", label: "OLD PC")
        XCTAssertTrue(Card.make(closed, Mind(step: .eject, changing: true)).text!.contains("few minutes"))
    }

    func testPointingAtAPictureExplainsIt() {
        XCTAssertTrue(card(nil).hint.contains("closed")); XCTAssertTrue(card(nil, open: false).hint.contains("open"))
        XCTAssertEqual(Set(Art.allCases.map { Card(art: $0, name: "", line: "x", main: Choice("Open", .open)).hint }).count, Art.allCases.count)
    }

    /// "It's finished" only when the answer says so.
    func testARepairWithoutAnAnswerIsNotFinished() {
        XCTAssertEqual(Talk.afterRepair(.ok), .finished)
        XCTAssertEqual(Talk.afterRepair(.problems), .trouble(.damaged)); XCTAssertEqual(Talk.afterRepair(.dirty), .trouble(.needsWindows))
        let c = card(Talk.afterRepair(nil))
        XCTAssertNotEqual(Talk.afterRepair(nil), .finished)
        XCTAssertEqual(c.art, .attention); XCTAssertEqual(c.main?.act, .check)
    }

    func testOnlyAClearAnswerSaysTheSwitchIsOn() {
        XCTAssertEqual(SwitchState.from(opened: true, errno: 0), .on)
        XCTAssertEqual(SwitchState.from(opened: false, errno: EPERM), .off)
        for e in [ENOENT, EACCES, EMFILE, EIO] { XCTAssertEqual(SwitchState.from(opened: false, errno: e), .unknown, "errno \(e)") }
    }

    func testOnlyAnEjectOfTheSameDiskExplainsAMissingDrive() {
        XCTAssertTrue(leavesWithAnEject("/dev/disk4s2", ejecting: ["/dev/disk4s1|OLD PC"]))
        XCTAssertTrue(leavesWithAnEject("/dev/disk4s1", ejecting: ["/dev/disk7s1|X", "/dev/disk4s1|OLD PC"]))
        XCTAssertFalse(leavesWithAnEject("/dev/disk4s1", ejecting: []))
        XCTAssertFalse(leavesWithAnEject("/dev/disk5s1", ejecting: ["/dev/disk4s1|OLD PC"]))
        XCTAssertFalse(leavesWithAnEject("/dev/disk10s1", ejecting: ["/dev/disk1s1|A"]))
        XCTAssertFalse(leavesWithAnEject("odd", ejecting: ["odder|A"]), "a name that cannot be read explains nothing")
    }

    func testNamesTheAppThatIsUsingTheDrive() {
        XCTAssertEqual(Talk.appUsing("could not be ejected (Unmount was dissented by PID 12 (Finder))"), "Finder")
        XCTAssertEqual(Talk.appUsing("dissented by PID 98 (/Applications/Photos.app/Contents/MacOS/Photos)"), "Photos")
        XCTAssertNil(Talk.appUsing("dissented by PID 0 (kernel)")); XCTAssertNil(Talk.appUsing("busy"))
    }

    func testSizesReadLikeTheBox() {
        XCTAssertEqual(Card.size(500_107_862_016), "500 GB"); XCTAssertEqual(Card.size(2_000_398_934_016), "2 TB")
        XCTAssertEqual(Card.size(1_500_301_910_016), "1.5 TB"); XCTAssertEqual(Card.size(64_000_000), "64 MB")
    }

    func testVolumePathMatching() throws {
        let ds = try drives(Self.drivesJSON)
        XCTAssertNotNil(Volumes.drive(forPath: "/Volumes/OLD PC", in: ds))
        XCTAssertNil(Volumes.drive(forPath: "/Volumes/OLD PC2", in: ds))
    }

    // MARK: CLI client against the stub (temp scripts only)

    func script(_ body: String) throws -> String {
        let p = NSTemporaryDirectory() + "stub-\(UUID().uuidString).sh"
        try ("#!/bin/bash\n" + body).write(toFile: p, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: p)
        addTeardownBlock { try? FileManager.default.removeItem(atPath: p) }
        return p
    }

    func testClientDoesNotDeadlockOnLargeStderrAndStdout() async throws {
        let p = try script("head -c 400000 /dev/zero | tr '\\0' e >&2\nprintf '{\"ok\":true,\"command\":\"drives\",\"entries\":[]}'")
        let r = try await CLIClient(path: p).drives()
        XCTAssertEqual(r.count, 0)
    }

    func testClientSurfacesCodedFailureAndExitStatus() async throws {
        let p = try script("echo '{\"ok\":false,\"command\":\"admin\",\"code\":\"cancelled\",\"message\":\"m\"}'; exit 1")
        do { _ = try await CLIClient(path: p).health("/dev/x"); XCTFail() }
        catch let f as CLIFailure { XCTAssertTrue(f.isCancelled) }
    }

    func testClientPassesJsonFlagAndArguments() async throws {
        let p = try script("echo \"{\\\"ok\\\":true,\\\"command\\\":\\\"x\\\",\\\"messages\\\":[\\\"$*\\\"],\\\"entries\\\":[]}\" > /dev/null; if [ \"$*\" = '--json open /dev/disk9s1 --write' ]; then echo '{\"ok\":true,\"command\":\"open\"}'; else echo '{\"ok\":false,\"code\":\"bad\",\"message\":\"got '\"$*\"'\"}'; fi")
        try await CLIClient(path: p).open("/dev/disk9s1", writable: true)
    }

    func testOpenNamesTheDriveThatWasShown() async throws {
        let p = try script("if [ \"$*\" = '--json open /dev/disk9s1 --write --expect-serial 1A2B3C4D5E6F7081' ]; then echo '{\"ok\":true,\"command\":\"open\"}'; else echo '{\"ok\":false,\"code\":\"bad\",\"message\":\"got '\"$*\"'\"}'; fi")
        try await CLIClient(path: p).open("/dev/disk9s1", writable: true, serial: "1A2B3C4D5E6F7081")
    }

    /// The list, not the drive, has to be put right: only then does the CLI send a fix.
    func testAnEntryThatCannotBeComparedIsExplained() {
        for s in [Step.change, .finish, .undo] {
            let t = Talk.from(CLIFailure(code: "protected", message: "RAW", fix: "To fix: RAW"), during: s)
            XCTAssertEqual(t, .listUnclear)
            XCTAssertEqual(card(t, details: "RAW").main?.act, .open); XCTAssertEqual(card(t, details: "RAW").details, "RAW")
            XCTAssertEqual(Talk.from(CLIFailure(code: "protected", message: "RAW"), during: s), .failed(s))
        }
    }

    func testGarbageOutputIsPlainFailure() async throws {
        let p = try script("echo not json; exit 3")
        do { _ = try await CLIClient(path: p).drives(); XCTFail() } catch let f as CLIFailure { XCTAssertFalse(f.message.isEmpty) }
    }

    func testTimeoutKillsAndReports() async throws {
        let p = try script("sleep 20")
        do { _ = try await CLIClient(path: p).call(["drives"], as: DriveEntry.self, timeout: 0.5); XCTFail() }
        catch let f as CLIFailure { XCTAssertEqual(f.code, "timed_out") }
    }

    func testLosingTheMountIsNotANewPlugIn() {
        var t = NoticeTracker()
        let mounted = DriveEntry(device: "/dev/disk4s1", label: "OLD PC", mountedAt: "/Volumes/OLD PC", uuid: "U")
        let bare = DriveEntry(device: "/dev/disk4s1", label: "OLD PC")
        XCTAssertEqual(t.update([mounted]).count, 1)
        XCTAssertEqual(t.update([bare]).count, 0)
        XCTAssertEqual(t.update([]).count, 0)
        XCTAssertEqual(t.update([bare]).count, 1)
    }

    func testADriveMacOSCannotIdentifyIsListedWithoutANotice() {
        let d = DriveEntry(device: "/dev/disk4s1", label: "OLD PC", fs: "unverified")
        var t = NoticeTracker()
        XCTAssertTrue(d.isNTFS)
        XCTAssertEqual(t.update([d]).count, 0)
        XCTAssertFalse(DriveEntry(device: "/dev/disk4s1", fs: "exfat").isNTFS)
    }
}
