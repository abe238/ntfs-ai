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

    func testNoNoticeForProtectedOrAlreadyOpen() throws {
        var t = NoticeTracker()
        XCTAssertEqual(t.update([DriveEntry(device: "/dev/disk0s2", isProtected: true)]).count, 0)
        XCTAssertEqual(t.update(try drives(Self.openedJSON)).count, 0)
        // opening it ourselves, then it shows as mounted again, must not notify
        XCTAssertEqual(t.update(try drives(Self.drivesJSON)).count, 0)
    }

    func testMenuForNormalDrive() throws {
        var s = MenuState(); s.drives = try drives(Self.drivesJSON)
        let m = MenuModel.build(s)
        let kids = m[0].children.compactMap { $0.action }
        XCTAssertEqual(kids, [.openReadOnly("/dev/disk4s1"), .openWithEditing("/dev/disk4s1"), .checkHealth("/dev/disk4s1"), .eject("/dev/disk4s1")])
        XCTAssertTrue(m[0].title.hasPrefix("OLD PC, 500.1 GB: Ready"))
        XCTAssertEqual(m.suffix(3).map { $0.title }, ["Open at Login", "About ntfs-ai", "Quit ntfs-ai"])
    }

    func testRepairOnlyForJournalPendingAndUndoOnlyWhenLinesExist() throws {
        var s = MenuState(); s.drives = try drives(Self.drivesJSON)
        s.health["/dev/disk4s1"] = HealthEntry(device: "/dev/disk4s1", serial: "S", state: .journalPending, undoLines: 0)
        var acts = MenuModel.build(s)[0].children.compactMap { $0.action }
        XCTAssertTrue(acts.contains(.repair("/dev/disk4s1"))); XCTAssertFalse(acts.contains(.undo("/dev/disk4s1")))
        s.health["/dev/disk4s1"] = HealthEntry(device: "/dev/disk4s1", serial: "S", state: .ok, undoLines: 5)
        acts = MenuModel.build(s)[0].children.compactMap { $0.action }
        XCTAssertFalse(acts.contains(.repair("/dev/disk4s1"))); XCTAssertTrue(acts.contains(.undo("/dev/disk4s1")))
    }

    func testProtectedOnlyOffersEject() {
        var s = MenuState(); s.drives = [DriveEntry(device: "/dev/disk0s2", label: "Mac Disk", isProtected: true)]
        let item = MenuModel.build(s)[0]
        XCTAssertEqual(item.children.compactMap { $0.action }, [.eject("/dev/disk0s2")])
        XCTAssertTrue(item.title.contains("Protected"))
    }

    func testBusyDisablesStepsAndEmptyStateIsFriendly() throws {
        var s = MenuState(); s.drives = try drives(Self.drivesJSON); s.busy = ["/dev/disk4s1"]
        XCTAssertTrue(MenuModel.build(s)[0].children.filter { $0.action != nil }.allSatisfy { !$0.enabled })
        XCTAssertEqual(MenuModel.build(MenuState())[0].title, "No Windows drives found")
    }

    func testCopyHasNoJargon() throws {
        let d = try drives(Self.drivesJSON)[0]
        var all = [Copy.noticeTitle(d), Copy.noticeBody, Copy.confirmEditing(d).body, Copy.confirmRepair(d).body, Copy.confirmUndo(d, lines: 12).title]
        for st in [DriveState.ok, .dirty, .journalPending, .hibernated, .bitlocker, .problems] {
            all.append(Copy.healthMessage(d, HealthEntry(device: d.device, state: st)).body)
        }
        for t in all { for bad in ["mount", "device", "dirty", "/dev/", "journal"] { XCTAssertFalse(t.lowercased().contains(bad), "\(bad) in \(t)") } }
        XCTAssertEqual(Copy.noticeTitle(d) + " " + Copy.noticeBody, "OLD PC is ready. Open it in Finder?")
        XCTAssertTrue(Copy.confirmUndo(d, lines: 12).title.contains("12 changes"))
    }

    func testEjectNeverClaimsSafeUnlessTold() throws {
        let d = try drives(Self.drivesJSON)[0]
        XCTAssertFalse(Copy.ejected(d, safe: false).title.contains("safe"))
        XCTAssertTrue(Copy.ejected(d, safe: true).title.contains("safe to unplug"))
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

    func testAnOpenDriveOffersOnlyWhatCanWork() {
        var st = MenuState()
        st.drives = [DriveEntry(device: "/dev/disk4s1", label: "OLD PC", openedAt: "/Volumes/OLD PC", openedWritable: false)]
        let actions = MenuModel.build(st)[0].children.compactMap { $0.action }
        XCTAssertEqual(actions, [.openReadOnly("/dev/disk4s1"), .eject("/dev/disk4s1")])
    }

    func testADriveMacOSCannotIdentifyIsListedWithoutANotice() {
        let d = DriveEntry(device: "/dev/disk4s1", label: "OLD PC", fs: "unverified")
        var t = NoticeTracker()
        XCTAssertTrue(d.isNTFS)
        XCTAssertEqual(t.update([d]).count, 0)
        XCTAssertFalse(DriveEntry(device: "/dev/disk4s1", fs: "exfat").isNTFS)
    }
}
