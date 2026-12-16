import AppKit
import DiskArbitration
import ServiceManagement
import UserNotifications
import NtfsAIKit

private final class ActionBox: NSObject {
    let action: MenuAction
    init(_ a: MenuAction) { action = a }
}

@MainActor
final class AppController: NSObject, NSApplicationDelegate, NSMenuDelegate, UNUserNotificationCenterDelegate {
    let cli: CLIClient
    var state = MenuState()
    var tracker = NoticeTracker()
    var statusItem: NSStatusItem!
    var refreshing = false
    var needsAgain = false
    var debounce: DispatchWorkItem?
    var disks: DASession?
    /// Notifications need a real app bundle; a bare debug run has none.
    let canNotify = Bundle.main.bundleIdentifier != nil && Bundle.main.bundlePath.hasSuffix(".app")

    init(cli: CLIClient) { self.cli = cli; super.init() }

    // MARK: Launch

    func applicationDidFinishLaunching(_ n: Notification) {
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        if let b = statusItem.button {
            let img = NSImage(systemSymbolName: "externaldrive", accessibilityDescription: "ntfs-ai")
            img?.isTemplate = true
            b.image = img
            b.setAccessibilityLabel("ntfs-ai, Windows drives")
        }
        NSApp.servicesProvider = self
        if canNotify {
            let c = UNUserNotificationCenter.current()
            c.delegate = self
            let open = UNNotificationAction(identifier: "open", title: "Open", options: [])
            c.setNotificationCategories([UNNotificationCategory(identifier: "OPEN_DRIVE", actions: [open], intentIdentifiers: [])])
            c.requestAuthorization(options: [.alert]) { _, _ in }   // refused is fine: the menu does everything
        }
        let ws = NSWorkspace.shared.notificationCenter
        for name in [NSWorkspace.didMountNotification, NSWorkspace.didUnmountNotification, NSWorkspace.didRenameVolumeNotification] {
            ws.addObserver(self, selector: #selector(volumesChanged), name: name, object: nil)
        }
        watchDisks()
        refreshLoginState()
        rebuild()
        Task { await cli.turnOffOldAutostart() }   // never two notices
        Task { await refresh() }
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        let names = state.drives.filter { state.busy.contains($0.device) }.map { $0.displayName }
        if names.isEmpty { return .terminateNow }
        return confirm(Copy.confirmQuitWhileBusy(names)) ? .terminateNow : .terminateCancel
    }

    /// Opening the app again while it runs must show something: drop the menu down.
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool {
        Task { await refresh() }
        if NSApp.modalWindow == nil { statusItem.button?.performClick(nil) } // not over a question
        return false
    }

    // MARK: Drive list

    /// Mount notices miss a drive macOS cannot or may not mount, such as one Windows left in a
    /// bad state. Those are the drives that need help most, so watch the disks themselves too.
    func watchDisks() {
        guard let s = DASessionCreate(kCFAllocatorDefault) else { return }
        let changed: DADiskAppearedCallback = { _, context in
            guard let context else { return }
            let me = Unmanaged<AppController>.fromOpaque(context).takeUnretainedValue()
            MainActor.assumeIsolated { me.volumesChanged() }   // the session runs on the main queue
        }
        let me = Unmanaged.passUnretained(self).toOpaque()
        DARegisterDiskAppearedCallback(s, nil, changed, me)
        DARegisterDiskDisappearedCallback(s, nil, changed, me)
        DASessionSetDispatchQueue(s, .main)
        disks = s
    }

    @objc func volumesChanged() {
        // Mount notices arrive in bursts: wait for the burst to end, then look once.
        debounce?.cancel()
        let w = DispatchWorkItem { [weak self] in Task { @MainActor in await self?.refresh() } }
        debounce = w
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.8, execute: w)
    }

    func refresh() async {
        if refreshing { needsAgain = true; return }
        refreshing = true
        repeat {
            needsAgain = false
            await refreshNow()
        } while needsAgain
        refreshing = false
    }

    /// Looks at the drives right now and applies the answer. Returns false when the look failed.
    @discardableResult
    func refreshNow() async -> Bool {
        do {
            apply(try await cli.drives())
            return true
        } catch {
            state.lookupFailed = true
            rebuild()
            return false
        }
    }

    func apply(_ drives: [DriveEntry]) {
        let sorted = drives.sorted { $0.displayName.localizedCaseInsensitiveCompare($1.displayName) == .orderedAscending }
        let old = Dictionary(state.drives.map { ($0.device, $0.plugKey) }, uniquingKeysWith: { a, _ in a })
        let keep = Dictionary(sorted.map { ($0.device, $0.plugKey) }, uniquingKeysWith: { a, _ in a })
        state.health = state.health.filter { keep[$0.key] != nil && keep[$0.key] == old[$0.key] }
        state.drives = sorted
        state.lookupFailed = false
        for d in tracker.update(sorted) { notify(d) }
        rebuild()
    }

    func notify(_ d: DriveEntry) {
        guard canNotify else { return }
        let c = UNMutableNotificationContent()
        c.title = Copy.noticeTitle(d)
        c.body = Copy.noticeBody
        c.categoryIdentifier = "OPEN_DRIVE"
        c.userInfo = ["device": d.device]
        UNUserNotificationCenter.current().add(UNNotificationRequest(identifier: "plug-" + d.plugKey, content: c, trigger: nil))
    }

    // MARK: Notifications

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification,
                                            withCompletionHandler done: @escaping (UNNotificationPresentationOptions) -> Void) {
        done([.banner, .list])
    }

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
                                            withCompletionHandler done: @escaping () -> Void) {
        // The Open button and a click on the notice itself both open the drive.
        let device = response.notification.request.content.userInfo["device"] as? String
        let dismissed = response.actionIdentifier == UNNotificationDismissActionIdentifier
        done()
        guard let device, !dismissed else { return }
        Task { @MainActor in
            await self.refreshNow()
            if let d = self.state.drives.first(where: { $0.device == device }), !d.isProtected {
                await self.perform(.openReadOnly(device))
            }
        }
    }

    // MARK: Menu

    func rebuild() {
        let menu = NSMenu()
        menu.autoenablesItems = false
        fill(menu, MenuModel.build(state))
        statusItem.menu = menu
    }

    func fill(_ menu: NSMenu, _ specs: [MenuItemSpec]) {
        for s in specs {
            if s.separator { menu.addItem(.separator()); continue }
            let item = NSMenuItem(title: s.title, action: s.action == nil ? nil : #selector(menuClicked(_:)), keyEquivalent: "")
            item.target = self
            item.isEnabled = s.enabled
            item.state = s.checked ? .on : .off
            if let a = s.action { item.representedObject = ActionBox(a) }
            if let l = s.accessibilityLabel { item.toolTip = nil; item.setAccessibilityLabel(l) }
            if !s.children.isEmpty {
                let sub = NSMenu(title: s.title)
                sub.autoenablesItems = false
                fill(sub, s.children)
                item.submenu = sub
            }
            menu.addItem(item)
        }
    }

    @objc func menuClicked(_ sender: NSMenuItem) {
        guard let box = sender.representedObject as? ActionBox else { return }
        Task { await perform(box.action) }
    }

    // MARK: Actions

    func drive(_ device: String) -> DriveEntry? { state.drives.first { $0.device == device } }

    func perform(_ action: MenuAction) async {
        switch action {
        case .quit: NSApp.terminate(nil)
        case .refresh: await refresh()
        case .about:
            NSApp.activate(ignoringOtherApps: true)
            NSApp.orderFrontStandardAboutPanel(options: [
                .applicationName: "ntfs-ai",
                .credits: NSAttributedString(string: "Opens your Windows drives on your Mac, one careful step at a time.")])
        case .toggleLogin: toggleLogin()
        case .openReadOnly(let dev): await open(dev, writable: false)
        case .openWithEditing(let dev):
            guard let d = drive(dev), confirm(Copy.confirmEditing(d)) else { return }
            await open(dev, writable: true)
        case .checkHealth(let dev): await checkHealth(dev)
        case .repair(let dev): await repair(dev)
        case .undo(let dev): await undo(dev)
        case .eject(let dev): await eject(dev)
        }
    }

    /// Runs one step on one drive: marks it busy, turns failures into plain words, and handles
    /// a drive that vanished mid-step or a password dialog the person closed.
    func step(_ device: String, _ work: () async throws -> Copy.Message?) async {
        guard let d = drive(device), !state.busy.contains(device) else { return }
        state.busy.insert(device); rebuild()
        var message: Copy.Message?
        var blocked = false
        do { message = try await work() }
        catch let f as CLIFailure {
            if !f.isCancelled {
                await refreshNow()
                blocked = f.code == "full_disk_access" && drive(device) != nil
                message = blocked ? nil : drive(device) == nil ? Copy.gone(d.displayName) : Copy.failure(f)
            }
        } catch {
            message = Copy.failure(CLIFailure(code: "error", message: error.localizedDescription))
        }
        state.busy.remove(device); rebuild()
        if blocked { askForDiskAccess() }
        if let m = message { show(m) }
    }

    func open(_ device: String, writable: Bool) async {
        await step(device) {
            if let d = drive(device), d.isOpen, !writable || d.openedWritable == true {
                return reveal(device)
            }
            state.health[device] = nil   // what was found before may no longer hold
            try await cli.open(device, writable: writable)
            await refreshNow()
            return reveal(device)
        }
    }

    /// Shows the drive's folder in Finder. Returns a message only when it cannot.
    func reveal(_ device: String) -> Copy.Message? {
        guard let d = drive(device), let f = d.folder else {
            let name = drive(device)?.displayName ?? "The drive"
            return Copy.Message(title: "\(name) is open", body: "Look for it in the sidebar of a Finder window.")
        }
        NSWorkspace.shared.open(URL(fileURLWithPath: f))
        return nil
    }

    func checkHealth(_ device: String) async {
        await step(device) {
            let h = try await cli.health(device)
            state.health[device] = h
            guard let d = drive(device) else { return nil }
            return Copy.healthMessage(d, h)
        }
    }

    func repair(_ device: String) async {
        guard let d = drive(device), confirm(Copy.confirmRepair(d)) else { return }
        guard let serial = state.health[device]?.serial ?? d.serial else {
            show(Copy.Message(title: "ntfs-ai cannot repair this drive", body: "It could not read this drive's ID, so it will not change anything. Check the drive in Windows instead."))
            return
        }
        await step(device) {
            let r = try await cli.repair(device, serial: serial)
            // The repair reports the state itself; checking again would ask for the password twice.
            if let now = r?.state { state.health[device]?.state = now } else { state.health[device] = nil }
            return Copy.repairDone(d, state: r?.state)
        }
    }

    func undo(_ device: String) async {
        guard let d = drive(device), let h = state.health[device], h.undoLines > 0,
              confirm(Copy.confirmUndo(d, lines: h.undoLines)) else { return }
        guard let serial = h.serial ?? d.serial else {
            show(Copy.Message(title: "ntfs-ai cannot undo on this drive", body: "It could not read this drive's ID, so it will not change anything."))
            return
        }
        await step(device) {
            let u = try await cli.undo(device, serial: serial)
            state.health[device]?.undoLines = 0
            return Copy.undoDone(d, lines: u?.lines)
        }
    }

    func eject(_ device: String) async {
        await step(device) {
            guard let d = drive(device) else { return nil }
            state.health[device] = nil
            let e = try await cli.eject(device)
            await refreshNow()
            return Copy.ejected(d, safe: e.safeToUnplug)   // "safe" only when the CLI says so
        }
    }

    // MARK: Open at login

    func refreshLoginState() {
        state.loginAvailable = canNotify
        state.loginOn = canNotify && SMAppService.mainApp.status == .enabled
    }

    func toggleLogin() {
        do {
            if SMAppService.mainApp.status == .enabled { try SMAppService.mainApp.unregister() }
            else { try SMAppService.mainApp.register() }
        } catch {
            show(Copy.Message(title: "Could not change Open at Login", body: error.localizedDescription))
        }
        refreshLoginState(); rebuild()
    }

    // MARK: Alerts

    func show(_ m: Copy.Message) {
        log("\(m.title): \(m.body)")
        NSApp.activate(ignoringOtherApps: true)
        let a = NSAlert()
        a.messageText = m.title
        a.informativeText = m.body
        a.addButton(withTitle: "OK")
        a.runModal()
    }

    /// Only the person can give this permission; take them to the right page of Settings.
    func askForDiskAccess() {
        log(Copy.diskAccess.title)
        guard confirm(Copy.diskAccess) else { return }
        NSWorkspace.shared.open(URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles")!)
    }

    /// A message is gone once closed; keep its words in ~/Library/Logs/ntfs-ai-app.log.
    func log(_ text: String) {
        let url = FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Library/Logs/ntfs-ai-app.log")
        let line = Data("\(Date().formatted(.iso8601)) \(text.replacingOccurrences(of: "\n", with: " "))\n".utf8)
        guard let f = try? FileHandle(forWritingTo: url) else { try? line.write(to: url); return }
        defer { try? f.close() }
        _ = try? f.seekToEnd()
        try? f.write(contentsOf: line)
    }

    /// Cancel is the default button, so pressing Return never changes a drive.
    func confirm(_ c: Copy.Confirm) -> Bool {
        NSApp.activate(ignoringOtherApps: true)
        let a = NSAlert()
        a.messageText = c.title
        a.informativeText = c.body
        a.addButton(withTitle: "Cancel")
        a.addButton(withTitle: c.go)
        return a.runModal() == .alertSecondButtonReturn
    }

    // MARK: Finder Services

    @objc func openDrive(_ pboard: NSPasteboard, userData: String, error: AutoreleasingUnsafeMutablePointer<NSString>) {
        serve(pboard) { .openReadOnly($0) }
    }
    @objc func ejectDrive(_ pboard: NSPasteboard, userData: String, error: AutoreleasingUnsafeMutablePointer<NSString>) {
        serve(pboard) { .eject($0) }
    }

    func serve(_ pboard: NSPasteboard, _ make: @escaping (String) -> MenuAction) {
        let urls = (pboard.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]) ?? []
        Task {
            await refreshNow()
            var found = false
            for u in urls {
                if let d = Volumes.drive(forPath: u.path, in: state.drives) { found = true; await perform(make(d.device)) }
            }
            if !found { show(Copy.Message(title: "Not one of your Windows drives", body: "ntfs-ai could not find a Windows drive at that spot.")) }
        }
    }
}
