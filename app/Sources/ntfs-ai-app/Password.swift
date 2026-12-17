import Foundation
import Security
import NtfsAIKit

/// The password box, and the one program it starts as root.
enum Password {
    /// Deprecated and without a replacement that leaves nothing installed, so it is looked up by name:
    /// a macOS without it gets the old way, a box for each step.
    private typealias Execute = @convention(c) (AuthorizationRef, UnsafePointer<CChar>, AuthorizationFlags,
                                                UnsafePointer<UnsafeMutablePointer<CChar>?>, UnsafeMutablePointer<UnsafeMutablePointer<FILE>?>?) -> OSStatus
    private static let prompt = "ntfs-ai needs your password once, until you quit it."

    /// nil when this copy of the app has to ask for each step. Call it once, as the app starts: what
    /// is in the app later may be another version.
    static func helper() -> RootHelper? {
        let info = Bundle.main.infoDictionary
        guard let hash = RootStart.hash(environment: ProcessInfo.processInfo.environment, info: info),
              let version = info?["CFBundleShortVersionString"] as? String,
              let cli = Bundle.main.executableURL?.deletingLastPathComponent().appendingPathComponent("ntfs-ai-cli").path else { return nil }
        return RootHelper(version: version) { try start(RootStart.shell, RootStart.arguments(cli: cli, sha256: hash)) }
    }

    private static func start(_ tool: String, _ arguments: [String]) throws -> RootHelper.Line {
        guard let found = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "AuthorizationExecuteWithPrivileges") else { throw RootHelper.Unavailable() }
        let execute = unsafeBitCast(found, to: Execute.self)
        var made: AuthorizationRef?
        guard AuthorizationCreate(nil, nil, [], &made) == errAuthorizationSuccess, let auth = made else { throw RootHelper.Unavailable() }
        // The password must not stay good for a second program.
        let forget = { _ = AuthorizationFree(auth, [.destroyRights]) }
        switch ask(auth) {
        case errAuthorizationSuccess: break
        case errAuthorizationCanceled: forget(); throw CLIFailure(code: "cancelled", message: "The password box was closed. Nothing was done.")
        case let s: forget(); throw CLIFailure(code: "other", message: "macOS did not accept the password (\(s)). Nothing was done.")
        }
        var argv: [UnsafeMutablePointer<CChar>?] = arguments.map { strdup($0) } + [nil]
        defer { argv.forEach { free($0) } }
        var pipe: UnsafeMutablePointer<FILE>?
        guard execute(auth, tool, [], &argv, &pipe) == errAuthorizationSuccess, let pipe else { forget(); throw RootHelper.Unavailable() }
        // One owner from here on, and no stdio buffer in between.
        let fd = fcntl(fileno(pipe), F_DUPFD_CLOEXEC, 3)
        fclose(pipe)
        guard fd >= 0 else { forget(); throw CLIFailure(code: "other", message: "Too many files are open. Nothing was done.") }
        return RootHelper.Line(fd: fd, done: forget)
    }

    private static func ask(_ auth: AuthorizationRef) -> OSStatus {
        "system.privilege.admin".withCString { right in prompt.withCString { words in kAuthorizationEnvironmentPrompt.withCString { name in
            var item = AuthorizationItem(name: right, valueLength: 0, value: nil, flags: 0)
            var text = AuthorizationItem(name: name, valueLength: strlen(words), value: UnsafeMutableRawPointer(mutating: words), flags: 0)
            return withUnsafeMutablePointer(to: &item) { i in withUnsafeMutablePointer(to: &text) { t in
                var rights = AuthorizationRights(count: 1, items: i), environment = AuthorizationEnvironment(count: 1, items: t)
                return AuthorizationCopyRights(auth, &rights, &environment, [.interactionAllowed, .extendRights, .preAuthorize], nil)
            } }
        } } }
    }
}
