import AppKit
import Combine
import DiskArbitration
import SwiftUI
import NtfsAIKit

/// The menu-bar icon, the panel under it, and the things that make the panel appear.
@MainActor
final class AppController: NSObject, NSApplicationDelegate {
    let model: PanelModel
    var statusItem: NSStatusItem!
    let popover = NSPopover()
    private var debounce: DispatchWorkItem?
    private var disks: DASession?
    private var watchers: [Any] = []
    private var bag = Set<AnyCancellable>()
    private var autoHide: DispatchWorkItem?
    private var openedByPerson = false
    private let starts = StartGuard(.standard)
    private var holdingBack = false
    // Far above what plugging in a few drives takes; a drive that keeps dropping out reaches it.
    private var looks = Breaker(limit: 20, window: 60, rest: 60)

    init(cli: CLIClient) { model = PanelModel(cli: cli); super.init() }

    func applicationDidFinishLaunching(_ n: Notification) {
        // Someone who opens the app wants to see it. A login is not that.
        let atLogin = NSAppleEventManager.shared().currentAppleEvent?.paramDescriptor(forKeyword: keyAEPropData)?.enumCodeValue == keyAELaunchedAsLogInItem
        holdingBack = starts.begin(atLogin: atLogin)
        setUp()
        NSApp.servicesProvider = self
        if holdingBack { model.log("the last starts did not last, so this one waits for a click on the icon") } else { begin() }
        if !atLogin { DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) { self.show(activate: true) } }
    }

    /// Everything the app does by itself starts here.
    private func begin() {
        holdingBack = false
        DispatchQueue.main.asyncAfter(deadline: .now() + StartGuard.seconds) { [starts] in starts.wentWell() }
        let ws = NSWorkspace.shared.notificationCenter
        for name in [NSWorkspace.didMountNotification, NSWorkspace.didUnmountNotification, NSWorkspace.didRenameVolumeNotification] {
            ws.addObserver(self, selector: #selector(volumesChanged), name: name, object: nil)
        }
        ws.addObserver(self, selector: #selector(someoneElsesTurn), name: NSWorkspace.sessionDidResignActiveNotification, object: nil)
        watchDisks()
        model.start()
        Task { await model.cli.turnOffOldAutostart() }   // never two notices
    }

    func applicationWillTerminate(_ n: Notification) { if !holdingBack { starts.wentWell() } }

    func setUp() {
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        statusItem.button?.target = self
        statusItem.button?.action = #selector(toggle)
        statusItem.button?.setAccessibilityLabel("ntfs-ai, Windows drives")
        let host = NSHostingController(rootView: PanelView(model: model))
        host.sizingOptions = .preferredContentSize
        popover.contentViewController = host
        popover.behavior = .applicationDefined     // the password box must not close it
        popover.animates = !NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
        model.announce = { [weak self] in self?.show(activate: false) }
        model.putAway = { [weak self] in self?.hide() }
        model.objectWillChange.receive(on: RunLoop.main).sink { [weak self] in self?.paintIcon() }.store(in: &bag)
        paintIcon()
        if let w = NSEvent.addGlobalMonitorForEvents(matching: [.leftMouseDown, .rightMouseDown], handler: { [weak self] _ in self?.clickedElsewhere() }) { watchers.append(w) }
        if let w = NSEvent.addLocalMonitorForEvents(matching: .keyDown, handler: { [weak self] e in
            guard e.keyCode == 53, self?.popover.isShown == true else { return e }
            self?.hide(); return nil
        }) { watchers.append(w) }
    }

    /// Filled while a drive is open or still being saved, so a glance says it is not time to unplug.
    private func paintIcon() {
        let open = model.busy || model.drives.contains { $0.isOpen }
        let img = NSImage(systemSymbolName: open ? "externaldrive.fill" : "externaldrive", accessibilityDescription: "ntfs-ai")
        img?.isTemplate = true
        statusItem.button?.image = img
    }

    // MARK: Panel

    @objc func toggle() { popover.isShown ? hide() : show(activate: true) }

    func show(activate: Bool) {
        guard let b = statusItem.button, b.window != nil else { return }
        autoHide?.cancel()
        openedByPerson = activate || (popover.isShown && openedByPerson)
        popover.appearance = NSApp.effectiveAppearance     // light or dark like the rest of the Mac, whatever the menu bar is
        if !popover.isShown { popover.show(relativeTo: b.bounds, of: b, preferredEdge: .minY) }
        // The panel can show while another app is in front; pointing at things must still explain them.
        popover.contentViewController?.view.window?.allowsToolTipsWhenApplicationIsInactive = true
        if activate {
            if holdingBack { begin() }
            model.watchAccess()
            NSApp.activate(ignoringOtherApps: true)
            popover.contentViewController?.view.window?.makeKey()
            model.refresh()
        } else {
            if !openedByPerson { hideByItself() }
            let said = model.shown.first { $0.card.art == .attention || $0.card.art == .safe } ?? model.shown.first
            if let c = said?.card {
                NSAccessibility.post(element: NSApp as Any, notification: .announcementRequested, userInfo: [
                    .announcement: "\(c.name). \(c.line). \(c.text ?? "")", .priority: NSAccessibilityPriorityLevel.high.rawValue])
            }
        }
    }

    func hide() { autoHide?.cancel(); popover.performClose(nil) }

    /// A panel nobody asked for leaves again, unless it is being used or still needed.
    private func hideByItself() {
        let w = DispatchWorkItem { [weak self] in
            guard let self, self.popover.isShown else { return }
            let frame = self.popover.contentViewController?.view.window?.frame ?? .zero
            let waiting = self.model.needsAccess || self.model.busy || self.model.shown.contains { $0.card.art == .attention }
            if waiting || frame.contains(NSEvent.mouseLocation) { self.hideByItself() } else { self.hide() }
        }
        autoHide = w
        DispatchQueue.main.asyncAfter(deadline: .now() + 12, execute: w)
    }

    private func clickedElsewhere() {
        guard popover.isShown, !model.needsAccess else { return }      // Settings needs it beside it
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) {
            if NSWorkspace.shared.frontmostApplication?.bundleIdentifier != "com.apple.SecurityAgent" { self.hide() }
        }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows: Bool) -> Bool { show(activate: true); return false }
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        // Logout, restart and shutdown say why they ask; a person choosing Quit does not.
        let why = NSAppleEventManager.shared().currentAppleEvent?.attributeDescriptor(forKeyword: AEKeyword(kAEQuitReason))
        return model.quitWhenDone(loggingOut: why != nil)
    }

    // MARK: Drives coming and going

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
        // Notices arrive in bursts: wait for the burst to end, then look once.
        debounce?.cancel()
        // When they never end, the next look waits, and it is the last one asked for that happens.
        let w = DispatchWorkItem { [weak self] in self?.lookByItself() }
        debounce = w
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.8, execute: w)
    }
    private func lookByItself() {
        let wait = looks.wait(ProcessInfo.processInfo.systemUptime)
        if wait == 0 { model.refresh(); return }
        if wait == looks.rest { model.log("drives came and went more than \(looks.limit) times in a minute, so the next look waits \(Int(wait)) seconds") }
        let w = DispatchWorkItem { [weak self] in self?.lookByItself() }
        debounce = w
        DispatchQueue.main.asyncAfter(deadline: .now() + wait, execute: w)
    }

    /// The password was for the person who typed it, not for whoever the Mac is switched to.
    @objc func someoneElsesTurn() { model.cli.root?.end() }

    // MARK: Finder Services

    @objc func openDrive(_ pboard: NSPasteboard, userData: String, error: AutoreleasingUnsafeMutablePointer<NSString>) { serve(pboard, .open) }
    @objc func ejectDrive(_ pboard: NSPasteboard, userData: String, error: AutoreleasingUnsafeMutablePointer<NSString>) { serve(pboard, .eject) }

    private func serve(_ pboard: NSPasteboard, _ act: Act) {
        let urls = (pboard.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]) ?? []
        Task {
            await model.refreshNow()
            let found = urls.compactMap { Volumes.drive(forPath: $0.path, in: model.drives) }.filter { !$0.isProtected || act == .eject }
            // Nothing found: the panel shows the drives there are, which answers the question.
            if found.isEmpty { show(activate: true) }
            for d in found { await model.run(act, d.plugKey) }
        }
    }
}
