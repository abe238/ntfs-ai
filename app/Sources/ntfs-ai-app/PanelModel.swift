import AppKit
import ServiceManagement
import NtfsAIKit

/// What the panel shows, and the steps behind its buttons. Every outcome lands on the drive's
/// own card; nothing here opens an alert.
@MainActor
final class PanelModel: ObservableObject {
    struct Shown: Identifiable { let id: String; let card: Card }

    let cli: CLIClient
    /// Bring the panel up without taking the keyboard, and put it away.
    var announce: () -> Void = {}
    var putAway: () -> Void = {}

    @Published private(set) var drives: [DriveEntry] = []
    @Published var minds: [String: Mind] = [:]                // by plugKey
    @Published private(set) var goodbyes: [Shown] = []         // gone, with one last thing to say
    @Published private(set) var looked = false
    @Published private(set) var lookFailed = false
    @Published private(set) var needsAccess = false
    @Published private(set) var loginOn = false
    @Published var showOnPlugIn: Bool { didSet { store.set(!showOnPlugIn, forKey: "quietOnPlugIn") } }

    private let store: UserDefaults
    private var tracker = NoticeTracker()
    /// Which plugging-in each card is about: another drive can get the same name in /dev.
    private var plugged: [String: Attachment] = [:]
    private var refreshing = false, needsAgain = false, misses = 0
    private var asked = 0, answered = 0
    private var accessTimer: Timer?
    private var skippedAccess = false
    /// A drive that keeps dropping out and coming back must not keep opening the panel.
    private var popUps = Breaker(limit: 5, window: 300, rest: 600)
    var updated: Bool { store.bool(forKey: "hadAccess") }

    init(cli: CLIClient, store: UserDefaults = .standard) {
        self.cli = cli; self.store = store
        showOnPlugIn = !store.bool(forKey: "quietOnPlugIn")
        cli.root?.onTurns = { [weak self] in DispatchQueue.main.async { self?.objectWillChange.send() } }
    }

    var shown: [Shown] {
        let root = cli.root.flatMap { $0.usable ? $0.turns : nil }
        return goodbyes + drives.map { d in
            var m = minds[d.plugKey] ?? Mind()
            m.hold = Hold.of(d, in: drives, root)
            return Shown(id: d.plugKey, card: Card.make(d, m))
        }
    }
    var busy: Bool { minds.values.contains { $0.step != nil } }

    // MARK: The one permission

    func start() {
        refreshLogin()
        let access = Access.state
        if access == .off && !Access.somethingIsOpen { askForAccess() } else {
            if access == .on { store.set(true, forKey: "hadAccess") }
            refresh()
        }
    }

    private func askForAccess() {
        guard !skippedAccess else { return }
        needsAccess = true
        watchAccess()
    }

    /// Looks for the switch for ten minutes. Opening the panel looks again.
    func watchAccess() {
        guard needsAccess else { return }
        accessTimer?.invalidate()
        var left = 400
        accessTimer = Timer.scheduledTimer(withTimeInterval: 1.5, repeats: true) { [weak self] t in
            left -= 1
            if left <= 0 { t.invalidate() }
            MainActor.assumeIsolated { if Access.state == .on { self?.accessDone() } }
        }
    }

    private func accessDone() {
        accessTimer?.invalidate(); accessTimer = nil
        store.set(true, forKey: "hadAccess")
        needsAccess = false
        announce(); refresh()
    }

    /// The check could be wrong on some Mac; nobody should be stuck behind it.
    func skipAccess() { skippedAccess = true; accessTimer?.invalidate(); accessTimer = nil; needsAccess = false; refresh() }

    func openAccessSettings() {
        NSWorkspace.shared.open(URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles")!)
    }

    // MARK: The drive list

    func refresh() {
        Task { await refreshAll() }
    }

    private func refreshAll() async {
        if refreshing { needsAgain = true; return }
        refreshing = true
        repeat { needsAgain = false; await refreshNow() } while needsAgain
        refreshing = false
    }

    func refreshNow() async {
        asked += 1
        let mine = asked
        do {
            let now = try await cli.drives()
            guard mine > answered else { return }      // a newer list is already shown
            answered = mine
            let first = !looked
            apply(now); misses = 0; lookFailed = false
            if first { for d in drives { checkReach(d) } }
        } catch {
            misses += 1
            if misses < 3 { DispatchQueue.main.asyncAfter(deadline: .now() + 3) { [weak self] in self?.refresh() }; return }
            else { lookFailed = drives.isEmpty; misses = 0 }
        }
        looked = true
    }

    /// An open drive lost its reader if the app that opened it quit or was replaced: Finder then
    /// shows nothing and says nothing. Without the switch the reader cannot work either, and
    /// looking would only make macOS ask, so that counts as cut off without a look.
    private func checkReach(_ d: DriveEntry) {
        guard d.isOpen, !d.isProtected, let folder = d.folder else { return }
        guard Access.state != .off else { cutOff(d.plugKey); return }
        Task.detached { [weak self] in
            guard (try? FileManager.default.contentsOfDirectory(atPath: folder)) == nil else { return }
            await self?.cutOff(d.plugKey)
        }
    }
    private func cutOff(_ id: String) {
        guard drives.contains(where: { $0.plugKey == id && $0.isOpen }), minds[id]?.step == nil else { return }
        say(id, .cutOff); announce()
    }

    private func apply(_ now: [DriveEntry]) {
        let before = drives
        drives = now.sorted { $0.displayName.localizedCaseInsensitiveCompare($1.displayName) == .orderedAscending }
        let here = Set(now.map { $0.plugKey })
        let nodes = Dictionary(now.compactMap { d in Attachment(d.device).map { (d.plugKey, $0) } }, uniquingKeysWith: { a, _ in a })
        // What was found or asked about the drive before it does not hold for this one.
        for (id, node) in nodes where plugged[id] != nil && plugged[id] != node && minds[id]?.step == nil { minds[id] = nil }
        plugged = nodes
        for g in goodbyes where here.contains(g.id) && g.card == .pulled(g.card.name) { minds[g.id] = Mind(talk: .pulledBefore) }
        goodbyes.removeAll { here.contains($0.id) }
        for d in before where !here.contains(d.plugKey) && minds[d.plugKey]?.step == nil {
            minds[d.plugKey] = nil
            // Ejecting one Windows part of a disk takes its other parts along.
            if d.openedWritable == true && !leavesWithAnEject(d.device, ejecting: minds.filter { $0.value.step == .eject }.map(\.key)) { Task { await confirmPulled(d) } }
        }
        let fresh = tracker.update(now)
        if !fresh.isEmpty && looked && showOnPlugIn && popUps.wait(ProcessInfo.processInfo.systemUptime) == 0 { announce() }
    }

    /// Looks a second time before saying something worrying.
    private func confirmPulled(_ d: DriveEntry) async {
        try? await Task.sleep(nanoseconds: 2_000_000_000)
        guard let now = try? await cli.drives(), !now.contains(where: { $0.plugKey == d.plugKey }) else { return }
        pulled(d)
    }

    private func pulled(_ d: DriveEntry) {
        goodbyes.removeAll { $0.id == d.plugKey }
        goodbyes.append(Shown(id: d.plugKey, card: .pulled(d.displayName)))
        announce()
    }

    private func sayGoodbye(_ d: DriveEntry, sure: Bool) {
        goodbyes.append(Shown(id: d.plugKey, card: sure ? .safe(d.displayName) : .unsure(d.displayName)))
        DispatchQueue.main.asyncAfter(deadline: .now() + 20) { [weak self] in
            self?.goodbyes.removeAll { $0.id == d.plugKey && $0.card.art == .safe }
        }
    }

    // MARK: Buttons

    func press(_ act: Act, _ id: String) { Task { await run(act, id) } }

    func run(_ act: Act, _ id: String) async {
        guard let d = drives.first(where: { $0.plugKey == id }) else {
            goodbyes.removeAll { $0.id == id }
            return
        }
        guard minds[id]?.step == nil else { return }
        if quitting && !busy && act != .eject { quitting = false }     // changed their mind
        // The card may be about a drive that was swapped for another since: look again, do nothing.
        if let was = plugged[id], Attachment(d.device) != was { await refreshNow(); announce(); return }
        switch act {
        case .open: await open(d, change: false)
        case .change: await open(d, change: true)
        case .show: reveal(d)
        case .eject: await eject(d)
        case .check: await check(d)
        case .finish: await finish(d)
        case .undo: await undo(d)
        case .askChange: say(id, d.isOpen ? .changeAfterReplug : .askChange)
        case .askFinish: say(id, .askFinish)
        case .finishLater: say(id, .finishLater)
        case .askUndo: say(id, .askUndo(minds[id]?.health?.undoLines ?? 0))
        case .dismiss: say(id, nil)
        case .copyDetails:
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(Card.make(d, minds[id] ?? Mind()).details ?? "", forType: .string)
        }
    }

    private func say(_ id: String, _ t: Talk?, details: String? = nil) {
        minds[id, default: Mind()].talk = t
        minds[id, default: Mind()].details = details
    }

    /// Runs one step on one drive and puts whatever comes of it on the card.
    private func step(_ s: Step, _ d: DriveEntry, _ work: () async throws -> Talk?) async {
        let id = d.plugKey
        minds[id, default: Mind()].step = s
        minds[id]?.changing = d.openedWritable == true
        say(id, nil)
        var result: Talk?, details: String?, tell = true
        do { result = try await work(); tell = result != nil }
        catch {
            let f = error as? CLIFailure ?? CLIFailure(code: "error", message: error.localizedDescription)
            await refreshNow()
            result = Talk.from(f, during: s)
            details = [f.message, f.fix].compactMap { $0 }.joined(separator: "\n\n")
            log("\(s) failed (\(f.code)): \(details ?? "")")
            if !drives.contains(where: { $0.plugKey == id }) {
                minds[id] = nil
                // Looking only: nothing can be lost, so there is nothing to say.
                if s == .change || s == .finish || s == .undo || d.openedWritable == true { pulled(d) }
                finishQuit(); return
            }
            if f.code == "serial_mismatch" { minds[id]?.health = nil }     // that was another drive's check
            if f.code == "full_disk_access" && Access.state != .on { result = nil; tell = true; skippedAccess = false; askForAccess() }
            else { tell = result != nil }
        }
        minds[id]?.step = nil
        if minds[id] != nil { say(id, result, details: result == nil ? nil : details ?? minds[id]?.health.map { $0.problems.joined(separator: "\n") }) }
        if tell { announce() }
        finishQuit()
    }

    private func open(_ d: DriveEntry, change: Bool) async {
        if d.isOpen { reveal(d); return }
        var opened = false
        await step(change ? .change : .open, d) {
            let serial = minds[d.plugKey]?.health?.serial ?? d.serial
            minds[d.plugKey]?.health = nil      // what was found before may no longer hold
            do { try await cli.open(d.device, writable: change, serial: serial) }
            catch {
                // Opened, but Finder could not show it: that is still open.
                await refreshNow()
                guard drives.first(where: { $0.plugKey == d.plugKey })?.openedWritable == change else { throw error }
            }
            await refreshNow()
            opened = true
            return nil
        }
        // The files are what the person came for: get out of the way.
        if opened, let now = drives.first(where: { $0.plugKey == d.plugKey }) { reveal(now) }
    }

    private func reveal(_ d: DriveEntry) {
        if let f = d.folder { NSWorkspace.shared.open(URL(fileURLWithPath: f)); putAway(); checkReach(d) }
        else { announce() }
    }

    private func check(_ d: DriveEntry) async {
        await step(.check, d) {
            let h = try await cli.health(d.device)
            minds[d.plugKey]?.health = h
            return Talk.from(h)
        }
        announce()
    }

    private func finish(_ d: DriveEntry) async {
        await step(.finish, d) {
            // The repair must name the drive by its ID, and only a check can read that.
            var serial = minds[d.plugKey]?.health?.serial ?? d.serial
            if serial == nil {
                let h = try await cli.health(d.device)
                minds[d.plugKey]?.health = h
                guard h.state == .journalPending else { return Talk.from(h) ?? .finished }
                serial = h.serial
            }
            guard let serial else { return .cannotTellDrive }
            let r = try await cli.repair(d.device, serial: serial)
            minds[d.plugKey]?.health = nil
            return Talk.afterRepair(r?.state)
        }
    }

    private func undo(_ d: DriveEntry) async {
        await step(.undo, d) {
            guard let serial = minds[d.plugKey]?.health?.serial ?? d.serial else { return .cannotTellDrive }
            let u = try await cli.undo(d.device, serial: serial)
            minds[d.plugKey]?.health?.undoLines = 0
            return .undone(u?.lines)
        }
    }

    private func eject(_ d: DriveEntry) async {
        let sure = minds[d.plugKey]?.talk != .notConfirmed
        var safe = false
        await step(.eject, d) {
            let e = try await cli.eject(d.device, serial: minds[d.plugKey]?.health?.serial ?? d.serial)
            guard e.safeToUnplug else { return .failed(.eject) }   // "safe" only when the CLI says so
            safe = true
            await refreshNow()
            return nil
        }
        guard safe else { return }
        minds[d.plugKey] = nil
        // Still listed means it came straight back: then its normal card is the truth.
        if !drives.contains(where: { $0.plugKey == d.plugKey }) { sayGoodbye(d, sure: sure) }
        announce()
    }

    // MARK: Quit waits for a step instead of asking about it

    @Published private(set) var quitting = false
    var quitNote: String? { quitting ? Words.quitWaits(busy: busy, open: openOnes.map { $0.displayName }) : nil }
    private var openOnes: [DriveEntry] { drives.filter { $0.isOpen && !$0.isProtected && minds[$0.plugKey]?.talk != .cutOff } }

    /// Once the app is gone, macOS stops the part that serves an open drive: its files vanish and
    /// changes stop saving. Logging out is held up only for a drive that is being changed.
    func quitWhenDone(loggingOut: Bool) -> NSApplication.TerminateReply {
        let open = loggingOut ? openOnes.filter { $0.openedWritable != false } : openOnes
        guard busy || !open.isEmpty, !quitting else { return .terminateNow }    // asking twice means now
        quitting = true
        announce()
        return .terminateCancel
    }
    private func finishQuit() {
        guard quitting, !busy, openOnes.isEmpty else { return }
        // Long enough to read that the drive is safe to unplug.
        DispatchQueue.main.asyncAfter(deadline: .now() + 5) { [weak self] in if self?.quitting == true { NSApp.terminate(nil) } }
    }

    // MARK: Settings

    var loginAvailable: Bool { Bundle.main.bundleIdentifier != nil && Bundle.main.bundlePath.hasSuffix(".app") }
    func refreshLogin() { loginOn = loginAvailable && SMAppService.mainApp.status == .enabled }
    func toggleLogin() {
        do {
            if SMAppService.mainApp.status == .enabled { try SMAppService.mainApp.unregister() } else { try SMAppService.mainApp.register() }
        } catch {
            log("open at login: \(error.localizedDescription)")
            SMAppService.openSystemSettingsLoginItems()     // the place where it can be fixed
        }
        refreshLogin()
    }

    func about() {
        NSApp.activate(ignoringOtherApps: true)
        NSApp.orderFrontStandardAboutPanel(options: [
            .applicationName: "ntfs-ai",
            .credits: NSAttributedString(string: "Old drive in. Memories out.")])
    }

    /// Kept in ~/Library/Logs/ntfs-ai-app.log for whoever is helping.
    func log(_ text: String) {
        let url = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Logs/ntfs-ai-app.log")
        let line = Data("\(Date().formatted(.iso8601)) \(text.replacingOccurrences(of: "\n", with: " "))\n".utf8)
        guard let f = try? FileHandle(forWritingTo: url) else { try? line.write(to: url); return }
        defer { try? f.close() }
        _ = try? f.seekToEnd()
        try? f.write(contentsOf: line)
    }
}

enum Access {
    /// Only a program with Full Disk Access may open this file. It is opened and closed, never read.
    static var state: SwitchState {
        if let t = ProcessInfo.processInfo.environment["NTFS_AI_ACCESS"] { return t == "yes" ? .on : .off }   // tests
        let fd = Darwin.open("/Library/Application Support/com.apple.TCC/TCC.db", O_RDONLY)
        let e = errno
        if fd >= 0 { close(fd) }
        return SwitchState.from(opened: fd >= 0, errno: e)
    }

    /// A drive ntfs-ai opened earlier must stay reachable, switch or no switch: it has to be ejected.
    static var somethingIsOpen: Bool {
        if ProcessInfo.processInfo.environment["NTFS_AI_ACCESS"] != nil { return false }   // tests
        var list: UnsafeMutablePointer<statfs>?
        let n = getmntinfo(&list, MNT_NOWAIT)
        guard n > 0, let list else { return false }
        return (0..<Int(n)).contains { i in
            isOurMount(withUnsafeBytes(of: list[i].f_mntfromname) { String(decoding: $0.prefix { $0 != 0 }, as: UTF8.self) })
        }
    }
}
