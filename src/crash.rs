//! A small, polite crash report. When ntfs-ai panics it saves a short note
//! (version, system, command name, where in the code, and the panic message
//! with every path, quoted name and long number removed). The next time it
//! runs it prints a link that opens a pre-filled GitHub issue, once, and
//! deletes the note. Nothing is sent anywhere unless the user opens the link.
//!
//! Deliberately simple: no stack traces, no logs, no upload.

use std::path::PathBuf;

const ISSUES: &str = "https://github.com/abe238/MacOS-NTFS-Writer/issues/new";
pub(crate) const COMMANDS: &[&str] = &[
    "info", "ls", "get", "put", "mkdir", "rm", "mv", "check", "windows-ready", "replay-log", "undo-replay", "mount", "drives", "open", "autostart", "streams", "stream", "xattrs", "owner", "changes", "rescue", "label", "attrib", "touch", "ln", "format", "uninstall", "demo", "skill",
    "find", "batch", "undo", "help",
];

pub(crate) fn note_path() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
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
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if std::fs::write(&p, note).is_ok() {
                // Under sudo, leave the note readable and removable by the user.
                let env = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u32>().ok());
                if let (Some(u), Some(g)) = (env("SUDO_UID"), env("SUDO_GID")) {
                    for q in [p.parent().unwrap_or(&p), &p] {
                        if let Ok(c) = std::ffi::CString::new(q.as_os_str().as_encoded_bytes()) {
                            unsafe { libc::chown(c.as_ptr(), u, g) };
                        }
                    }
                }
            }
        }
        default(info);
        eprintln!("ntfs-ai: this is a bug. Next time you run ntfs-ai it will show a link to report it.");
    }));
}

fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// If the last run crashed, show the report link once and forget the note.
pub fn offer_report() {
    let Some(p) = note_path() else { return };
    let Ok(note) = std::fs::read_to_string(&p) else { return };
    let _ = std::fs::remove_file(&p);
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
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        if std::process::Command::new(opener).arg(&url).status().map(|s| s.success()).unwrap_or(false) {
            eprintln!("Opened. Thank you.");
        } else {
            eprintln!("Could not open a browser; here is the link:\n{url}");
        }
    } else {
        eprintln!("Not sent. It won't ask again for this crash.");
    }
}
