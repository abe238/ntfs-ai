import AppKit
import NtfsAIKit

let args = CommandLine.arguments
let cliPath = CLIClient.locate(executableDir: Bundle.main.executableURL?.deletingLastPathComponent())

// Debug: print what the panel would say and exit, without any window. Safe with a stub CLI.
if args.contains("--print-menu") {
    let cli = CLIClient(path: cliPath)
    let withHealth = args.contains("--with-health")
    let done = DispatchSemaphore(value: 0)
    Task.detached {
        do {
            let drives = try await cli.drives()
            if drives.isEmpty { print(Words.empty) }
            for d in drives {
                let h = withHealth && !d.isProtected ? try? await cli.health(d.device) : nil
                print(Card.make(d, Mind(talk: h.flatMap { Talk.from($0) }, health: h)).rendered)
            }
        } catch { print(Words.lookFailed) }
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
let controller = MainActor.assumeIsolated { AppController(cli: CLIClient(path: cliPath, root: Password.helper())) }
app.delegate = controller
app.setActivationPolicy(.accessory)
if let i = args.firstIndex(of: "--quit-after"), i + 1 < args.count, let s = Double(args[i + 1]) {
    // Test hook: quit through the normal path after a few seconds.
    DispatchQueue.main.asyncAfter(deadline: .now() + s) { NSApp.terminate(nil) }
}
app.run()
