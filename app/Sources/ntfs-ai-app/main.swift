import AppKit
import NtfsAIKit

let args = CommandLine.arguments
let cliPath = CLIClient.locate(executableDir: Bundle.main.executableURL?.deletingLastPathComponent())

// Debug: print the menu as text and exit, without any window. Safe with a stub CLI.
if args.contains("--print-menu") {
    let cli = CLIClient(path: cliPath)
    let withHealth = args.contains("--with-health")
    let done = DispatchSemaphore(value: 0)
    Task.detached {
        var st = MenuState()
        do {
            st.drives = try await cli.drives()
            if withHealth {
                for d in st.drives where !d.isProtected { st.health[d.device] = try? await cli.health(d.device) }
            }
        } catch { st.lookupFailed = true }
        st.loginAvailable = false
        print(MenuModel.render(MenuModel.build(st)), terminator: "")
        done.signal()
    }
    done.wait()
    exit(0)
}

// A second copy of the app quietly steps aside. A file lock is released by the system when the
// first copy exits or crashes, so it can never go stale.
let lockFd = open(NSTemporaryDirectory() + "com.ntfs-ai.app.lock", O_CREAT | O_RDWR, 0o600)
if lockFd >= 0 && flock(lockFd, LOCK_EX | LOCK_NB) != 0 { exit(0) }

let app = NSApplication.shared
let controller = MainActor.assumeIsolated { AppController(cli: CLIClient(path: cliPath)) }
app.delegate = controller
app.setActivationPolicy(.accessory)
if let i = args.firstIndex(of: "--quit-after"), i + 1 < args.count, let s = Double(args[i + 1]) {
    // Test hook: quit through the normal path after a few seconds.
    DispatchQueue.main.asyncAfter(deadline: .now() + s) { NSApp.terminate(nil) }
}
app.run()
