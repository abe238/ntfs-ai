//! ntfs-ai: read and write NTFS volumes on macOS from the command line.

/// Prints a line of human output, or in `--json` mode keeps it as a message.
macro_rules! out {
    ($($t:tt)*) => { $crate::emit(format!($($t)*)) };
}

mod batch;
mod crash;
mod demo;
mod drives;
mod extras_read;
mod extras_write;
mod find;
mod help;
mod invoker;
mod mcp;
mod mount;
mod names;
mod names_resolve;
mod rust_engine;
mod skill;
mod uninstall;
mod ux;
mod winready;

use std::fs::File;
use std::io::Read;
use std::cell::RefCell;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

const USAGE: &str = "\
ntfs-ai: read and write NTFS volumes on macOS (pure Rust)

usage: ntfs-ai [--dry-run] [--allow-device --expect-serial <serial>] <command> <volume> [args]

<volume> is an NTFS image file, or an UNMOUNTED partition such as /dev/disk9s1
(unmount with `diskutil unmount /dev/disk9s1`; device access needs sudo), or the name of
an attached drive in any case, such as \"OLD PC\". A file with that name comes first, and
a name two drives share is refused. `format` takes a path only.

read-only commands:
  info  <volume>                       volume size and free space
  ls    <volume> [path] [-l]           list a directory (default /)
  find  <volume> [dir] [filters]       everything under <dir> (default /), recursively: one line per
                                       match, <path> TAB <size, or - for a folder> TAB <YYYY-MM-DD HH:MM> (UTC).
                                       Filters: --name <glob> (* and ?, any case), --ext jpg,png,
                                       --min-size/--max-size <n> (bytes, or 10K 5M 1G: K = 1024),
                                       --newer <date> (modified on or after), --older <date> (before),
                                       dates YYYY or YYYY-MM-DD in UTC, --type f|d
  windows-ready <volume> [--plan <file>]   will Windows open it cleanly? names, case clashes, paths
                                       over 260 characters, permissions, Mac clutter, dirty flag; --plan
                                       writes a batch file that fixes what it can
  get   <volume> <ntfs-path> <local>   copy a file out (refuses to overwrite <local>)
  streams <volume> <path>              list a file's named data streams (e.g. Zone.Identifier) with sizes
  stream get <volume> <path> <name> <local>   copy one named stream out (refuses to overwrite)
  xattrs <volume> <path>               list extended attributes (names, sizes)
  owner  <volume> <path>               the file's Windows owner, group and permissions
  changes <volume> [--since <usn>] [--limit N]   the change journal: what changed, when, why
                                       (default 1000 records; prints the --since to continue)
  rescue <device-or-image> <out-image> [--map <file>] [--resume]
                                       copy every readable byte of a failing drive to a new
                                       image (zeros where unreadable, ranges listed in --map).
                                       Reads the source only. Needs about twice its size free
                                       beside <out-image> (an archive, <out-image>.rescue, is
                                       kept if ranges were unreadable, for --resume)

write commands:
  put   <volume> <local> <ntfs-path>   copy a file in (refuses to overwrite), then verify it
  mkdir <volume> <ntfs-path>           make one directory
  rm    <volume> <ntfs-path>           remove a file or an empty directory
  mv    <volume> <old> <new>           rename or move (refuses to overwrite)
  fix-permissions <volume>             let every Windows user open what ntfs-ai 0.3 and earlier saved
  label <volume> <new-label>           set the volume label
  attrib <volume> <path> [+h|-h] [+r|-r] [+s|-s]
                                       set or clear hidden, read-only, system;
                                       with no flags, print the attributes (read-only)
  touch <volume> <path> --mtime <unix-seconds> [--ctime-created <unix-seconds>]
                                       set the modification and/or creation time
  ln    <volume> <existing> <new>      make a hard link (refuses to overwrite)
  ln -s <volume> <target> <new>        make a symbolic link to <target>
  stream put <volume> <path> <name> <local>
                                       write <local> into the named stream <path>:<name>, then verify it
  stream rm  <volume> <path> <name>    remove the named stream <path>:<name>
  batch <volume> [file|-]              run write commands, one per line (stdin by default), written as
                                       above without `ntfs-ai` and the volume: mkdir /A, mv /a /A/a,
                                       put ./x /x, rm, touch, attrib, label, ln, stream put|rm.
                                       \"Double quotes\" or backslashes for spaces; # starts a comment.
                                       Every line is checked first and one bad line refuses them all;
                                       then one lock and one write session; stops at the first failure
  undo  <volume>                       reverse the last batch on this volume (rm, stream and a few
                                       others can't be undone; batch says which before it runs)

format (erases the target):
  format <image-or-device> [--label L] [--cluster N] [--force] [--erase <device>]
                                       make a new, empty NTFS volume. An image must already
                                       exist at its size (truncate -s 64M x.img) and is refused
                                       if it holds a volume, unless --force. A device needs
                                       --allow-device and --erase repeating its /dev path

find and open a drive (macOS):
  drives                               list attached NTFS partitions: device, label, size, how
                                       macOS mounted them, protected or not, serial (needs sudo)
  open <device|name> [--write]         one step to Finder: asks for your password in the macOS
                                       dialog, takes macOS's read-only mount away, mounts the
                                       volume with ntfs-ai (read-only unless --write), shows it.
                                       --expect-serial refuses any other drive. No --dry-run
  autostart install|uninstall|status   a per-user LaunchAgent that posts a notification when an
                                       NTFS drive is plugged in, offering `ntfs-ai open <device>`.
                                       It mounts nothing and asks for nothing by itself

try it and remove it:
  demo [path]                          make a small sample NTFS image (default ./ntfs-ai-demo.img,
                                       64 MB, label DEMO, a few folders and text files) and print
                                       commands to try on it. Refuses to overwrite
  uninstall                            remove what ntfs-ai created on this account (the plug-in
                                       notice agent, crash note, logs); with --dry-run, list only.
                                       Your protected-volumes list stays. Then delete the binary

mount:
  mount <volume> [mountpoint]          show the volume in Finder (default /Volumes/<label> under
                                       sudo, else ~/NTFS/<label>); read-only unless --write.
                                       Stays running until ejected; Ctrl-C ejects too

repair commands:
  check      <volume>                  read-only check of the volume's structures
  replay-log <volume> --undo <file>    redo what the Windows journal holds, as Windows does at
                                       mount, and leave the journal clean (the dirty flag stays);
                                       saves what it overwrites to <file>, a new file
  undo-replay <volume> <file>          put back what that replay overwrote

for scripts and AI agents:
  help [--json]                        this text; with --json, every command as data
  skill [install|uninstall]            print the agent skill, or add it to Claude Code, Codex,
                                       OpenCode, pi, Kiro and Antigravity (--project <dir>
                                       for one project)
  mcp                                  an MCP server on stdin/stdout for AI clients: the same commands
                                       as tools; writes are dry runs unless dry_run is false

--json          print one JSON object on stdout with ok, command and messages, plus
                entries for ls, find, batch, undo and help; on failure also error, code
                (a stable word such as not_found, exists, dirty, mounted: see docs/guide.md) and
                fix when there is one; never asks a question. Exit status: 0 done, 1 failed,
                2 bad arguments found before the command started
--write         with mount: allow changes (marks the volume in use until ejected)
--dry-run       open the volume read-only and report what a write command would do,
                including whether Windows left the volume unsafe to write
--allow-device  required for write commands on a /dev path (images need nothing)
--min-free <pct> before a copy, warn when it would leave less than this percentage
                of the volume free (and, for an image file, of the disk holding it);
                a terminal asks whether to go on, a script stops. Default 5; 0 turns it off
--expect-serial required with --allow-device: the NTFS serial number that `ntfs-ai info` shows
                for the drive you mean. Disk numbers change when drives are replugged.

The volume is refused if Windows left it hibernated, dirty or with an unclean journal; the
message says how to fix it. A BitLocker drive is refused until it is unlocked in Windows.
New names Windows can't use (a trailing dot or space, one of < > : \" \\ | ? *, or CON, NUL, COM1...)
are refused.
A device listed in ~/.config/ntfs-ai/protected-volumes is never written. One entry per line:
label:<volume label>, serial:<NTFS serial>, or a volume UUID as `diskutil info` shows it.
Prefer serial: a UUID can be compared only while macOS itself has a drive mounted, and as long
as one cannot be compared, every write to a device is refused. Reading stays allowed.
";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // First of all: this one runs as root, and nothing below is meant for it.
    #[cfg(target_os = "macos")]
    if args == drives::helper::WORDS {
        return drives::helper::main();
    }
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("ntfs-ai {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    JSON.store(take_flag(&mut args, "--json"), Ordering::Relaxed);
    let dry_run = take_flag(&mut args, "--dry-run");
    let allow_device = take_flag(&mut args, "--allow-device");
    let long = take_flag(&mut args, "-l");
    let write_mount = take_flag(&mut args, "--write");
    let expect_serial = match take_value(&mut args, "--expect-serial") {
        Ok(v) => v,
        Err(e) => return bad_args(&args, &e),
    };
    let min_free = match take_value(&mut args, "--min-free").and_then(|v| match v {
        None => Ok(5),
        Some(v) => v.parse::<u8>().ok().filter(|p| *p <= 100)
            .ok_or_else(|| format!("--min-free takes a whole percentage from 0 to 100, not {v}")),
    }) {
        Ok(p) => p,
        Err(e) => return bad_args(&args, &e),
    };
    rust_engine::MIN_FREE_PCT.store(min_free, std::sync::atomic::Ordering::Relaxed);
    if args.first().map(String::as_str) != Some("uninstall") {
        crash::offer_report(); // uninstall removes the note itself
    }
    crash::install(args.first().map(String::as_str));
    if std::env::var_os("NTFSW_TEST_PANIC").is_some() {
        panic!("test crash on \"Mamá's photos\" at /Users/someone/secret.jpg, serial 1A2B3C4D5E6F7081, file IMG_0412.JPG");
    }
    let undo = match take_value(&mut args, "--undo") {
        Ok(v) => v,
        Err(e) => return bad_args(&args, &e),
    };
    extras_write::normalize(&mut args);
    let one_word = args.first().is_some_and(|a| matches!(a.as_str(), "drives" | "uninstall" | "demo" | "help" | "skill" | "mcp"));
    if args.is_empty() || (args.len() < 2 && !one_word) || args[0] == "-h" || args[0] == "--help" {
        if json_mode() {
            return bad_args(&args, "missing command or volume; see --help");
        }
        eprint!("{USAGE}");
        return ExitCode::from(2);
    }
    let result = run(&args, dry_run, allow_device, long, write_mount, expect_serial.as_deref(), undo.as_deref());
    if json_mode() && args[0] != "mcp" {
        let list = |v: &Vec<String>, quote: bool| -> String {
            let items: Vec<String> = v.iter().map(|m| if quote { json_str(m) } else { m.clone() }).collect();
            format!("[{}]", items.join(","))
        };
        let messages = MESSAGES.with(|m| list(&m.borrow(), true));
        let entries = ENTRIES.with(|e| list(&e.borrow(), false));
        let mut doc = format!("{{\"ok\":{},\"command\":{},\"messages\":{messages}", result.is_ok(), json_str(&args[0]));
        // batch and undo list every line they ran, the failed one included.
        if (matches!(args[0].as_str(), "ls" | "drives" | "streams" | "xattrs" | "owner" | "changes" | "rescue" | "find" | "windows-ready" | "help" | "admin") && result.is_ok())
            || matches!(args[0].as_str(), "batch" | "undo")
        {
            doc.push_str(&format!(",\"entries\":{entries}"));
        }
        if let Err(e) = &result {
            // `error` stays last, where it always was.
            doc.push_str(&error_fields(e.as_ref()));
            doc.push_str(&format!(",\"error\":{}", json_str(&e.to_string())));
        }
        println!("{doc}}}");
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ntfs-ai: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `--json` fields for a failure: its stable `code`, the `message` without
/// the how-to-fix line, and that line as `fix` when there is one.
fn error_fields(e: &(dyn std::error::Error + 'static)) -> String {
    let code = ux::error_code(e);
    let text = e.to_string();
    let fix = ux::fix_for(code).or_else(|| text.ends_with(UUID_ENTRY_FIX).then_some(UUID_ENTRY_FIX));
    let message = fix.and_then(|f| text.strip_suffix(&format!("\n{f}"))).unwrap_or(&text);
    let fix = fix.map(|f| format!(",\"fix\":{}", json_str(f))).unwrap_or_default();
    format!(",\"code\":{},\"message\":{}{fix}", json_str(code), json_str(message))
}

/// An argument error found before any command runs: exit code 2, and with
/// `--json` the usual failure object, code `invalid_args`.
fn bad_args(args: &[String], msg: &str) -> ExitCode {
    eprintln!("ntfs-ai: {msg}");
    if json_mode() {
        let cmd = args.first().map(|c| json_str(c)).unwrap_or_else(|| "null".into());
        println!("{{\"ok\":false,\"command\":{cmd},\"messages\":[],\"code\":\"invalid_args\",\"message\":{m},\"error\":{m}}}", m = json_str(msg));
    }
    ExitCode::from(2)
}

static JSON: AtomicBool = AtomicBool::new(false);

thread_local! {
    static MESSAGES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// `ls` entries, each already a JSON object.
    static ENTRIES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn json_mode() -> bool {
    JSON.load(Ordering::Relaxed)
}

pub(crate) fn emit(line: String) {
    if json_mode() {
        MESSAGES.with(|m| m.borrow_mut().push(line));
    } else {
        // A closed stdout (`| head`) must not stop a command part way through
        // its writes, so a failed print is dropped rather than a panic.
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "{line}");
    }
}

pub(crate) fn emit_entry(json_object: String) {
    ENTRIES.with(|e| e.borrow_mut().push(json_object));
}

/// A JSON string literal for `s`.
pub(crate) fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn take_flag(args: &mut Vec<String>, flag: &str) -> bool {
    let before = args.len();
    args.retain(|a| a != flag);
    args.len() != before
}

fn take_value(args: &mut Vec<String>, flag: &str) -> Result<Option<String>, String> {
    match args.iter().position(|a| a == flag) {
        None => Ok(None),
        Some(i) if i + 1 < args.len() => {
            let v = args.remove(i + 1);
            args.remove(i);
            Ok(Some(v))
        }
        Some(_) => Err(format!("{flag} needs a value")),
    }
}

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

/// Take the advisory lock that says this process is the volume's only writer.
fn own_volume(dev: &str, cmd: &str) -> BoxResult<File> {
    use std::os::unix::io::AsRawFd;
    let f = File::open(dev).map_err(|e| format!("{dev}: {e}"))?;
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let what = if cmd == "mount" { "mount it" } else { "change it" };
        return Err(format!("{dev} is already open in ntfs-ai (mounted, or another command is writing); eject it or wait, then {what} again").into());
    }
    Ok(f)
}

fn run(args: &[String], dry_run: bool, allow_device: bool, long: bool, write_mount: bool, expect_serial: Option<&str>, undo: Option<&str>) -> BoxResult<()> {
    match args[0].as_str() {
        "uninstall" => return uninstall::run(&args[1..], dry_run),
        "demo" => return demo::run(&args[1..], dry_run),
        "help" => return help::run(&args[1..]),
        "skill" => return skill::run(&args[1..], dry_run),
        "mcp" => return mcp::run(&args[1..]),
        _ => {}
    }
    if let Some(note) = std::env::var_os(NAME_NOTE) {
        std::env::remove_var(NAME_NOTE); // not for the commands this one starts
        for line in note.to_string_lossy().lines() {
            if json_mode() { emit(line.to_string()) } else { eprintln!("{line}") }
        }
    }
    // Only the step that started this command sets it; not for the commands this one starts.
    let seen = std::env::var(SEEN_UUID).ok();
    std::env::remove_var(SEEN_UUID);
    // A drive's name becomes its device here, and this process starts over with the device on
    // its command line. `drives` and `admin eject` find what ntfs-ai has open by that line: a
    // mount they cannot see would be called safe to unplug.
    if let Some(i) = names_resolve::volume_index(args) {
        if let Some((dev, note)) = device_for_name(&args[i])? {
            use std::os::unix::process::CommandExt;
            let mut words = args.to_vec();
            words[i] = dev;
            let mut c = std::process::Command::new(std::env::current_exe()?);
            for (on, flag) in [(json_mode(), "--json"), (dry_run, "--dry-run"), (allow_device, "--allow-device"), (long, "-l"), (write_mount, "--write")] {
                if on {
                    c.arg(flag);
                }
            }
            for (flag, value) in [("--expect-serial", expect_serial), ("--undo", undo)] {
                if let Some(v) = value {
                    c.args([flag, v]);
                }
            }
            c.args(["--min-free", &rust_engine::MIN_FREE_PCT.load(Ordering::Relaxed).to_string()]);
            return Err(format!("could not start again with the device: {}", c.args(&words).env(NAME_NOTE, note).exec()).into());
        }
    }
    if let Some(done) = drives::dispatch(args, write_mount, dry_run, expect_serial) {
        return done;
    }
    let cmd = args[0].as_str();
    let dev = args[1].as_str();
    let rest = &args[2..];
    let writes = matches!(cmd, "put" | "mkdir" | "rm" | "mv" | "replay-log" | "undo-replay" | "batch" | "undo") || (cmd == "mount" && write_mount)
        || extras_write::writes(cmd, rest);
    let need = |n: usize| -> BoxResult<()> {
        if rest.len() != n {
            return Err(format!("{cmd} takes {n} argument(s) after the volume; see --help").into());
        }
        Ok(())
    };

    if dev.starts_with("/dev/rdisk") {
        // The raw node needs sector-aligned I/O; the engine reads and writes
        // at any offset. The buffered block node takes any offset.
        return Err(format!("use the block device {} instead of the raw {dev}", dev.replacen("/dev/rdisk", "/dev/disk", 1)).into());
    }
    // A link to a device, or `disk4s1` typed in /dev, would pass for an image file and skip the
    // mounted, protected and serial checks below.
    if !dev.starts_with("/dev/") && std::fs::metadata(dev).is_ok_and(|m| {
        use std::os::unix::fs::FileTypeExt;
        m.file_type().is_block_device() || m.file_type().is_char_device()
    }) {
        let real = std::fs::canonicalize(dev).map(|p| p.display().to_string()).unwrap_or_default();
        return Err(Box::new(ux::Coded { code: "invalid_args", message: format!("{dev} is a device, not an image file; use its full name {real}") }));
    }
    if cmd == "format" {
        return extras_write::format(dev, rest, dry_run, allow_device, expect_serial);
    }
    // Before anything reads the volume: a name Windows can't use is refused with nothing written.
    if let Some(msg) = names::check_command(cmd, rest) {
        return Err(msg.into());
    }
    // Before anything opens the volume.
    if cmd == "mount" && write_mount {
        mount::may_write()?;
    }
    // One look at the boot sector first: BitLocker, or macOS blocking the disk. `rescue` copies
    // raw bytes, so it works on a BitLocker drive and makes its own opens.
    if cmd != "rescue" {
        ux::preflight(dev)?;
    }
    let mut checked = None;
    if dev.starts_with("/dev/") {
        if let Some(mp) = mounted_at(dev)? {
            return Err(format!("{dev} is mounted at {mp}; unmount it first (diskutil unmount)").into());
        }
        if writes {
            let mut id = identity(dev)?;
            id.uuid = seen.as_deref().and_then(|s| s.strip_prefix(&id.serial)).map(|u| u.trim().to_string()).filter(|u| u.len() == 36);
            id.uuid = check_protected(dev, &id, true)?;
            if dry_run {
                out!("volume: label \"{}\", serial {}", id.label, id.serial);
            } else {
                if !allow_device {
                    return Err("writing to a device needs --allow-device (try --dry-run first)".into());
                }
                match expect_serial {
                    None => return Err(format!("writing to a device needs --expect-serial; this volume's is {} (label \"{}\")", id.serial, id.label).into()),
                    Some(s) if !s.eq_ignore_ascii_case(&id.serial) => {
                        return Err(format!("{dev} has serial {} (label \"{}\"), not {s}; refusing to write", id.serial, id.label).into())
                    }
                    Some(_) => {}
                }
            }
            checked = Some(id);
        }
    }
    // Refused with nothing written: a dirty volume, Windows hibernated or
    // Fast Startup, a $LogFile that may hold work. Checked read-only.
    // One writer per volume: a mount holds this lock until it is ejected, and
    // every write command takes it too, so they never run at the same time.
    let _owner = if (writes || cmd == "mount") && !dry_run { Some(own_volume(dev, cmd)?) } else { None };
    // The checks above took time, and the name can have passed to another drive since.
    if let (Some(id), Some(_)) = (&checked, &_owner) {
        still_allowed(dev, id, true)?;
    }
    if writes && !matches!(cmd, "replay-log" | "undo-replay") {
        if let Err(e) = rust_engine::check_writable(dev) {
            let verb = if dry_run { "would be" } else { "is" };
            return Err(ux::with_fix(&format!("{cmd} {verb} refused: {e}")).into());
        }
    }
    // `stream get <volume> ...` reads; `stream put|rm` (volume moved to args[1]) writes.
    if extras_read::handles(cmd) && (cmd != "stream" || dev == "get") {
        return extras_read::run(cmd, dev, rest);
    }
    if extras_write::handles(cmd) {
        return extras_write::run(cmd, dev, rest, dry_run);
    }
    match cmd {
        "find" => return find::run(dev, rest),
        "windows-ready" => return winready::run(dev, rest),
        "batch" => return batch::run(dev, rest, dry_run, &boot_serial(dev)?),
        "undo" => return batch::undo(dev, rest, dry_run, &boot_serial(dev)?),
        _ => {}
    }
    match cmd {
        "info" | "check" | "replay-log" => need(0)?,
        "ls" if rest.len() > 1 => need(1)?,
        "get" | "put" | "mv" => need(2)?,
        "mkdir" | "rm" | "undo-replay" => need(1)?,
        "ls" => {}
        "mount" if rest.len() > 1 => need(1)?,
        "mount" => {}
        other => return Err(format!("unknown command {other}; see --help").into()),
    }
    if cmd == "mount" {
        if dry_run {
            return Err("mount has no --dry-run; it is read-only unless --write is given".into());
        }
        return mount::mount(dev, rest.first().map(String::as_str), write_mount);
    }
    if cmd == "info" {
        return rust_engine::info(dev, boot_serial(dev)?);
    }
    if cmd == "check" {
        return match rust_engine::check(dev)? {
            true => Ok(()),
            false => Err("the check found problems (listed above)".into()),
        };
    }
    if cmd == "replay-log" {
        return rust_engine::replay_log(dev, dry_run, &boot_serial(dev)?, undo);
    }
    if cmd == "undo-replay" {
        if dry_run {
            return Err("undo-replay has no --dry-run; it checks everything before writing".into());
        }
        return rust_engine::undo_replay(dev, &boot_serial(dev)?, &rest[0]);
    }
    if dry_run && writes {
        return rust_engine::dry_run(cmd, dev, rest);
    }
    rust_engine::run(cmd, dev, rest, long)
}

/// Carries what `device_for_name` has to say over to the restarted process.
const NAME_NOTE: &str = "NTFS_AI_NAME_NOTE";

/// The device of the attached drive called `arg` and what to tell the person about it, or
/// `None` when `arg` is a path.
fn device_for_name(arg: &str) -> BoxResult<Option<(String, String)>> {
    if !names_resolve::may_be_name(arg) {
        return Ok(None);
    }
    let coded = |code, message| -> Box<dyn std::error::Error> { Box::new(ux::Coded { code, message }) };
    let drives = drives::named()
        .map_err(|e| coded("not_found", format!("{arg}: no such file, and the attached drives could not be listed ({e})")))?;
    let unread: Vec<String> =
        drives.iter().filter(|d| d.label.is_empty() && ux::open_to_read(&d.device).is_err()).map(|d| d.device.clone()).collect();
    let root = unsafe { libc::geteuid() } == 0;
    let hit = names_resolve::pick(arg, &drives, &unread, root).map_err(|(code, message)| coded(code, message))?;
    // Printed on stderr, so the output of `ls` or `find` stays clean for a pipe.
    let mut note = format!("\"{}\" is {}", hit.label, hit.device);
    if let Some(more) = names_resolve::unread_note(&unread, root) {
        note.push_str(&format!("\n{more}"));
    }
    Ok(Some((hit.device.clone(), note)))
}

#[derive(Default)]
struct Identity {
    label: String,
    serial: String,
    /// The volume UUID, when the step this belongs to read it while macOS had the volume mounted.
    uuid: Option<String>,
}

/// Carries a volume's serial number and the UUID macOS showed for it, "<serial> <uuid>", from the
/// step that unmounted it to the command that writes to it. macOS does not show the UUID then, and
/// the protected list may name it. A UUID macOS shows now always wins.
const SEEN_UUID: &str = "NTFS_AI_SEEN_UUID";

/// `c`, told what `id` says about the volume's UUID.
fn with_seen_uuid<'a>(c: &'a mut std::process::Command, id: &Identity) -> &'a mut std::process::Command {
    match &id.uuid {
        Some(u) => c.env(SEEN_UUID, format!("{} {u}", id.serial)),
        None => c,
    }
}

/// The NTFS volume serial number, from the boot sector (offset 0x48), as 16 hex digits.
fn boot_serial(dev: &str) -> BoxResult<String> {
    ntfs_serial(dev)?.ok_or_else(|| format!("{dev}: no NTFS boot sector").into())
}

/// The same, or `None` for a volume that is not NTFS. A first sector that cannot be read is an
/// error: nobody knows which drive that is.
fn ntfs_serial(dev: &str) -> BoxResult<Option<String>> {
    let mut boot = [0u8; 4096]; // whole sectors: the raw device takes nothing less
    match ux::open_to_read(dev) {
        // While macOS has the volume mounted, only the raw device can be read.
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) && dev.starts_with("/dev/disk") => File::open(dev.replacen("/dev/disk", "/dev/rdisk", 1))?,
        f => f?,
    }
    .read_exact(&mut boot)
    .map_err(|e| format!("{dev}: its first sector cannot be read ({e})"))?;
    Ok(serial_in(&boot))
}

/// The serial number in a volume's first sector, if that is NTFS.
fn serial_in(boot: &[u8; 4096]) -> Option<String> {
    (&boot[3..11] == b"NTFS    ").then(|| format!("{:016X}", u64::from_le_bytes(boot[0x48..0x50].try_into().unwrap())))
}

fn identity(dev: &str) -> BoxResult<Identity> {
    let serial = boot_serial(dev)?;
    let label = match File::open(dev) {
        // Mounted by macOS, which then knows the label and keeps everyone else out.
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => drives::label(dev)?,
        _ => rust_engine::label(dev)?,
    };
    Ok(Identity { label, serial, uuid: None })
}

/// Looked at again at the last moment, once macOS or another ntfs-ai has let go of `dev`: the name
/// can pass to another drive in the meantime, and only now can the label on the drive itself be
/// read. The list takes time to go through, so the serial number comes last.
fn still_allowed(dev: &str, id: &Identity, write: bool) -> BoxResult<()> {
    let same = |serial: String| -> BoxResult<()> {
        if serial != id.serial {
            return Err(Box::new(ux::Coded { code: "serial_mismatch", message: format!("{dev} changed to another drive; nothing done") }));
        }
        Ok(())
    };
    let mut now = identity(dev)?;
    same(now.serial.clone())?;
    now.uuid = id.uuid.clone();
    check_protected(dev, &now, write)?;
    same(boot_serial(dev)?)
}

/// Refuse a device listed in ~/.config/ntfs-ai/protected-volumes.
/// Entries: `label:<label>` (case-insensitive), `serial:<NTFS serial>`, or a
/// volume UUID as `diskutil info` shows it (only visible while macOS has the
/// volume mounted). `#` starts a comment. The list lives outside the
/// repository so it can name real drives.
fn check_not_protected(dev: &str, id: &Identity) -> BoxResult<()> {
    check_protected(dev, id, false).map(drop)
}

const UUID_ENTRY_FIX: &str = "To fix: in that list, replace the entry with `serial:` and the serial number of the drive it protects (`ntfs-ai info` shows it).";

/// What one protected list says about a volume.
#[derive(Debug, PartialEq)]
enum Listed<'a> {
    Yes,
    No,
    /// This entry is a UUID, and the volume's own is not known.
    Unclear(&'a str),
}

fn listed<'a>(text: &'a str, id: &Identity, uuid: Option<&str>) -> Listed<'a> {
    let mut answer = Listed::No;
    for entry in text.lines().map(|l| l.split('#').next().unwrap_or("").trim()).filter(|l| !l.is_empty()) {
        let hit = if let Some(l) = entry.strip_prefix("label:") {
            l.trim().to_lowercase() == id.label.to_lowercase()
        } else if let Some(s) = entry.strip_prefix("serial:") {
            s.trim().eq_ignore_ascii_case(&id.serial)
        } else if let Some(u) = uuid {
            u.eq_ignore_ascii_case(entry)
        } else {
            answer = Listed::Unclear(entry);
            false
        };
        if hit {
            return Listed::Yes;
        }
    }
    answer
}

/// [`check_not_protected`], and for a `write` also refuse when the list has a UUID that cannot be
/// compared: it may be this very volume's. Returns the volume's UUID when it is known.
fn check_protected(dev: &str, id: &Identity, write: bool) -> BoxResult<Option<String>> {
    let (list, text) = read_protected_lists(&user_home())?;
    if text.is_empty() {
        return Ok(None);
    }
    let block = dev.replacen("/dev/rdisk", "/dev/disk", 1);
    // Volume UUIDs come from diskutil, so they match on macOS only; label and
    // serial entries match everywhere.
    let uuid = if cfg!(target_os = "macos") {
        let out = std::process::Command::new("/usr/sbin/diskutil").args(["info", &block]).output()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|l| l.trim().strip_prefix("Volume UUID:").map(|u| u.trim().to_uppercase()))
    } else {
        None
    }
    .or_else(|| id.uuid.clone());
    match listed(&text, id, uuid.as_deref()) {
        Listed::Yes => Err(format!("{dev} (label \"{}\") is on the protected list {}; refusing to write", id.label, list.display()).into()),
        Listed::Unclear(entry) if write => Err(Box::new(ux::Coded {
            code: "protected",
            message: format!(
                "{dev} (label \"{}\") may be protected: the list {} has the entry {entry}, and a UUID can be compared only while macOS itself has the drive open; nothing was changed\n{UUID_ENTRY_FIX}",
                id.label,
                list.display()
            ),
        })),
        _ => Ok(uuid),
    }
}

/// Every protected-volumes list under `home`, joined, and the path to name
/// in a refusal. A list that is there but cannot be read is an error, never
/// an empty list. The list from before the rename (~/.config/ntfsw) still
/// counts: a rename must never drop a drive's protection.
fn read_protected_lists(home: &std::path::Path) -> BoxResult<(std::path::PathBuf, String)> {
    let paths = [home.join(".config/ntfs-ai/protected-volumes"), home.join(".config/ntfsw/protected-volumes")];
    let mut text = String::new();
    let mut named = paths[0].clone();
    for path in paths {
        match invoker::as_invoker(&path, || std::fs::read_to_string(&path))? {
            Ok(t) => {
                if text.is_empty() {
                    named = path;
                }
                text.push_str(&t);
                text.push('\n');
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", path.display()).into()),
        }
    }
    Ok((named, text))
}

#[cfg(test)]
mod protected_tests {
    #[test]
    fn the_list_from_before_the_rename_still_protects() {
        let home = std::env::temp_dir().join(format!("ntfs-ai-prot-{}", std::process::id()));
        let old = home.join(".config/ntfsw");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("protected-volumes"), "label:Keep\n").unwrap();
        let (named, text) = super::read_protected_lists(&home).unwrap();
        assert!(text.contains("label:Keep") && named.starts_with(&old), "{named:?} {text}");
        let new = home.join(".config/ntfs-ai");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("protected-volumes"), "serial:AB\n").unwrap();
        let (_, text) = super::read_protected_lists(&home).unwrap();
        assert!(text.contains("label:Keep") && text.contains("serial:AB"), "{text}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_uuid_is_never_skipped_in_silence() {
        use super::{listed, Identity, Listed};
        const U: &str = "0F0F0F0F-0000-4000-8000-000000000001";
        let id = Identity { label: "OLD PC".into(), serial: "1A2B3C4D5E6F7081".into(), uuid: None };
        let with_uuid = format!("# mine\nlabel:Other\nserial:00\n{U} # the photos\n");
        assert_eq!(listed(&with_uuid, &id, Some(&U.to_lowercase())), Listed::Yes);
        assert_eq!(listed(&with_uuid, &id, Some("another")), Listed::No);
        assert_eq!(listed(&with_uuid, &id, None), Listed::Unclear(U));
        assert_eq!(listed("# only\nlabel:Other\nserial:00\n", &id, None), Listed::No);
        assert_eq!(listed(&format!("{U}\nlabel: old pc\n"), &id, None), Listed::Yes);
        assert_eq!(listed(&format!("{U}\nserial:1a2b3c4d5e6f7081\n"), &id, None), Listed::Yes);
    }

    #[test]
    fn the_last_look_catches_another_drive_and_a_listed_one() {
        let root = crate::invoker::sys::PretendRoot::new("last");
        let img = root.0.with_extension("img");
        let vol = img.to_str().unwrap();
        std::fs::File::create(&img).unwrap().set_len(16 << 20).unwrap();
        crate::extras_write::format(vol, &["--label".into(), "Keep".into()], false, false, None).unwrap();
        let mut id = super::identity(vol).unwrap();
        let look = |id: &super::Identity, write| super::still_allowed(vol, id, write).map_err(|e| super::ux::error_code(e.as_ref()));
        assert_eq!(look(&id, true), Ok(()));
        let list = root.0.join(".config/ntfs-ai/protected-volumes");
        let protect = |text: &str| root.open(|| {
            std::fs::create_dir_all(list.parent().unwrap()).unwrap();
            std::fs::write(&list, text).unwrap();
        });
        protect("0F0F0F0F-0000-4000-8000-000000000001\n");
        assert_eq!((look(&id, true), look(&id, false)), (Err("protected"), Ok(())));
        // Compared by this same step while macOS showed it.
        id.uuid = Some("0F0F0F0F-0000-4000-8000-000000000002".into());
        assert_eq!(look(&id, true), Ok(()));
        id.uuid = Some("0f0f0f0f-0000-4000-8000-000000000001".into());
        assert_eq!((look(&id, true), look(&id, false)), (Err("protected"), Err("protected")));
        protect("label:keep\n");
        assert_eq!(look(&id, false), Err("protected"));
        id.serial = "1A2B3C4D5E6F7081".into();
        assert_eq!(look(&id, false), Err("serial_mismatch"));
    }

    #[test]
    fn root_reads_the_list_as_the_user_and_refuses_what_it_cannot_read() {
        use std::os::unix::fs::PermissionsExt;
        let root = crate::invoker::sys::PretendRoot::new("prot");
        let list = root.0.join(".config/ntfs-ai/protected-volumes");
        assert_eq!(super::read_protected_lists(&root.0).unwrap().1, "", "no list yet");
        root.open(|| {
            std::fs::create_dir_all(list.parent().unwrap()).unwrap();
            std::fs::write(&list, "label:Keep\n").unwrap();
        });
        let id = super::Identity { label: "keep".into(), ..Default::default() };
        assert!(super::check_not_protected("x.img", &id).unwrap_err().to_string().contains("is on the protected list"));
        let set = |p: &std::path::Path, mode| root.open(|| std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap());
        for (p, was) in [(list.as_path(), 0o600), (list.parent().unwrap(), 0o700)] {
            set(p, 0);
            let e = super::check_not_protected("x.img", &id).unwrap_err().to_string();
            set(p, was);
            assert!(e.contains("ermission denied"), "{e}");
        }
        root.refuse("euid");
        assert!(super::check_not_protected("x.img", &id).unwrap_err().to_string().contains("could not act as"));
    }
}

fn protected_list_path() -> std::path::PathBuf {
    user_home().join(".config/ntfs-ai/protected-volumes")
}

/// The home folder of the person running ntfs-ai: under sudo, the invoking
/// user's, not root's.
pub(crate) fn user_home() -> std::path::PathBuf {
    #[cfg(test)]
    if let Some(home) = invoker::sys::home() {
        return home;
    }
    let home = std::env::var("SUDO_USER")
        .ok()
        .and_then(|u| {
            let c = std::ffi::CString::new(u).ok()?;
            let pw = unsafe { libc::getpwnam(c.as_ptr()) };
            if pw.is_null() {
                return None;
            }
            let dir = unsafe { std::ffi::CStr::from_ptr((*pw).pw_dir) };
            Some(dir.to_string_lossy().into_owned())
        })
        .or_else(|| std::env::var("HOME").ok())
        .unwrap_or_else(|| "/".into());
    std::path::PathBuf::from(home)
}

/// Where a /dev path is mounted, if it is. /dev/rdiskN and /dev/diskN are the same device.
#[cfg(target_os = "linux")]
fn mounted_at(dev: &str) -> BoxResult<Option<String>> {
    let real = std::fs::canonicalize(dev)?;
    for line in std::fs::read_to_string("/proc/self/mounts")?.lines() {
        let mut f = line.split(' ');
        let (Some(src), Some(mp)) = (f.next(), f.next()) else { continue };
        if src.starts_with('/') && std::fs::canonicalize(src).is_ok_and(|p| p == real) {
            return Ok(Some(mp.replace("\\040", " ")));
        }
    }
    Ok(None)
}

#[cfg(not(target_os = "linux"))]
fn mounted_at(dev: &str) -> BoxResult<Option<String>> {
    let block = dev.replacen("/dev/rdisk", "/dev/disk", 1);
    let out = std::process::Command::new("/sbin/mount").output()?;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        if let Some(rest) = line.strip_prefix(&block) {
            if let Some(mp) = rest.strip_prefix(" on ") {
                let mp = mp.rsplit_once(" (").map(|(m, _)| m).unwrap_or(mp);
                return Ok(Some(mp.to_string()));
            }
        }
    }
    Ok(None)
}

pub(crate) fn human(n: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < units.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    format!("{v:.1} {}", units[i])
}
