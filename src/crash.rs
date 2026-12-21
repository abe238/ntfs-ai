//! A small, polite crash report. When ntfs-ai panics it saves a short note
//! (version, system, command name, where in the code, and the panic message
//! with every path, quoted name and long number removed). The next time it
//! runs it prints a link that opens a pre-filled GitHub issue, once, and
//! deletes the note. Nothing is sent anywhere unless the user opens the link.
//!
//! Deliberately simple: no stack traces, no logs, no upload.

use crate::invoker::{as_invoker, user_for, User};
use std::path::{Path, PathBuf};

const ISSUES: &str = "https://github.com/abe238/ntfs-ai/issues/new";
pub(crate) const COMMANDS: &[&str] = &[
    "info", "ls", "get", "put", "mkdir", "rm", "mv", "check", "windows-ready", "replay-log", "undo-replay", "mount", "drives", "open", "autostart", "streams", "stream", "xattrs", "owner", "changes", "rescue", "fix-permissions", "label", "attrib", "touch", "ln", "format", "uninstall", "demo", "skill",
    "find", "batch", "undo", "help", "mcp",
];

pub(crate) fn note_path() -> Option<PathBuf> {
    let home = crate::invoker::env_home()?;
    Some(if cfg!(target_os = "macos") {
        home.join("Library/Logs/ntfs-ai/last-crash.txt")
    } else {
        home.join(".local/state/ntfs-ai/last-crash.txt")
    })
}

/// Drop anything that could name a person, a file or a drive.
pub fn scrub(s: &str) -> String {
    let mut out = String::new();
    let mut quote: Option<char> = None;
    for word in s.split_inclusive(char::is_whitespace) {
        let (core, ws) = word.split_at(word.trim_end().len());
        if let Some(q) = quote {
            // Inside a quoted name: drop it, up to the closing quote.
            if core.trim_end_matches([':', ',', '.', ')']).ends_with(q) {
                quote = None;
                out.push_str(ws);
            }
            continue;
        }
        let first = core.chars().next();
        if matches!(first, Some('"' | '\'' | '`')) {
            let q = first.unwrap();
            let end = core.trim_end_matches([':', ',', '.', ')']);
            if !(end.len() > 1 && end.ends_with(q)) {
                quote = Some(q);
            }
            out.push_str("<name>");
        } else if core.contains('/') || core.contains('\\') {
            out.push_str("<path>");
        } else if core.chars().filter(|c| c.is_ascii_hexdigit()).count() >= 8 && core.chars().any(|c| c.is_ascii_digit()) {
            out.push_str("<number>");
        } else if !plain_word(core) {
            // Capitals, accents or a dot inside (IMG_0412.JPG, Photos, Mamá):
            // likely a name the user chose, so it goes.
            out.push_str("<name>");
        } else {
            out.extend(core.chars().filter(|c| c.is_ascii_alphanumeric() || " :.,()=_-<>".contains(*c)));
        }
        out.push_str(ws);
    }
    out.chars().take(300).collect()
}

/// Words our own error messages use: lowercase ASCII, digits and a little
/// punctuation, with no dot except at the end. Anything else may be a name.
fn plain_word(w: &str) -> bool {
    let w = w.trim_end_matches(['.', ',', ':', ';', ')']).trim_start_matches('(');
    w.len() <= 24 && w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_=-<>".contains(c))
}

/// Save a note on panic. `cmd` is the command word, kept only if it is one of ours.
pub fn install(cmd: Option<&str>) {
    let cmd = cmd.filter(|c| COMMANDS.contains(c)).unwrap_or("other").to_string();
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_default();
        // Our own source location only (src/foo.rs:12), never a user path.
        let at = info
            .location()
            .map(|l| {
                let f = l.file();
                let short = f.rsplit_once("src/").map(|(_, r)| format!("src/{r}")).unwrap_or_else(|| "other".into());
                format!("{short}:{}", l.line())
            })
            .unwrap_or_default();
        let note = format!(
            "version: {}\nsystem: {} {}\ncommand: {cmd}\nat: {at}\nmessage: {}\n",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            scrub(&msg)
        );
        if let Some(p) = note_path() {
            let _ = match user_for(&p) {
                Some(user) => save_as(&user, &p, &note),
                None => std::fs::create_dir_all(p.parent().unwrap_or(&p)).and_then(|()| std::fs::write(&p, &note)),
            };
        }
        default(info);
        eprintln!("ntfs-ai: this is a bug. Next time you run ntfs-ai it will show a link to report it.");
    }));
}

/// Save the note as `user`, in a child process: a panic can come on any thread, and changing
/// this process's own ids would change them under the mount server too.
fn save_as(user: &User, p: &Path, note: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    let null = std::process::Stdio::null;
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "mkdir -p \"$1\" && cat > \"$2\"", "sh"])
        .args([p.parent().unwrap_or(p), p])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir("/")
        .uid(user.uid)
        .gid(user.gid)
        .stdin(std::process::Stdio::piped())
        .stdout(null())
        .stderr(null())
        .spawn()?;
    let sent = child.stdin.take().map_or(Ok(()), |mut i| i.write_all(note.as_bytes()));
    child.wait()?;
    sent
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// The last crash's note, forgotten once read.
fn take_note() -> Option<String> {
    let p = note_path()?;
    as_invoker(&p, || {
        let note = std::fs::read_to_string(&p).ok()?;
        let _ = std::fs::remove_file(&p);
        Some(note)
    })
    .ok()?
}

/// If the last run crashed, show the report link once and forget the note.
pub fn offer_report() {
    let Some(note) = take_note() else { return };
    let title = format!("Crash in {}", note.lines().find_map(|l| l.strip_prefix("at: ")).unwrap_or("ntfs-ai"));
    let body = format!(
        "ntfs-ai crashed. This report holds no file names, drive names or paths.\n\n```\n{note}```\n\nWhat were you doing? (optional)\n"
    );
    let url = format!("{ISSUES}?title={}&body={}", encode(&title), encode(&body));
    eprintln!("ntfs-ai: we noticed ntfs-ai crashed last time. The report holds no file names, paths or");
    eprintln!("drive serials:\n\n{}", note.lines().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n"));
    use std::io::IsTerminal;
    let ask = std::io::stdin().is_terminal() && std::io::stderr().is_terminal() && !crate::json_mode();
    if !ask {
        eprintln!("\nTo send it, open this link (it opens GitHub; nothing is sent until you submit):\n{url}");
        return;
    }
    eprint!("\nWant to send this anonymized report on GitHub? It opens in your browser for you to check first. [y/N] ");
    let mut answer = String::new();
    let _ = std::io::stdin().read_line(&mut answer);
    if answer.trim().eq_ignore_ascii_case("y") || answer.trim().eq_ignore_ascii_case("yes") {
        let opener = if cfg!(target_os = "macos") { "/usr/bin/open" } else { "xdg-open" };
        if std::process::Command::new(opener).arg(&url).status().map(|s| s.success()).unwrap_or(false) {
            eprintln!("Opened. Thank you.");
        } else {
            eprintln!("Could not open a browser; here is the link:\n{url}");
        }
    } else {
        eprintln!("Not sent. It won't ask again for this crash.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_takes_the_note_as_the_user() {
        let root = crate::invoker::sys::PretendRoot::new("note");
        let p = note_path().unwrap();
        assert!(user_for(&p).is_some(), "root would save the note itself");
        assert_eq!(take_note(), None);
        root.open(|| std::fs::create_dir_all(p.parent().unwrap()).and_then(|()| std::fs::write(&p, "at: x\n"))).unwrap();
        assert_eq!((take_note().as_deref(), take_note()), (Some("at: x\n"), None));
    }

    /// The child that saves a note when root panics, here with the test's own ids, and from a
    /// second thread, as the mount server's would be.
    #[test]
    fn a_note_is_saved_by_a_child_process() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("ntfs-ai-note \"q\" $(x) é-{}", std::process::id()));
        let p = dir.join("Logs/ntfs-ai/last-crash.txt");
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        let user = User { name: String::new(), uid, gid, home: String::new() };
        let to = p.clone();
        // Once in some hundred runs macOS ends a child before it is the shell, when another test makes
        // the process's first use of its notification library in that moment. The input then breaks off.
        let save = move |note: &str| (0..5).map(|_| save_as(&user, &to, note)).find(|r| !matches!(r, Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe));
        std::thread::spawn(move || (save("long first note\n").unwrap().unwrap(), save("at: x\n").unwrap().unwrap())).join().unwrap();
        let (text, meta) = (std::fs::read_to_string(&p), std::fs::metadata(&p));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((text.unwrap().as_str(), meta.unwrap().uid()), ("at: x\n", uid));
    }
}
