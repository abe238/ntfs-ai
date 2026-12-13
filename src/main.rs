//! ntfsw: read and write NTFS volumes on macOS from the command line.

mod rust_engine;

use std::fs::File;
use std::io::Read;
use std::process::ExitCode;

const USAGE: &str = "\
ntfsw: read and write NTFS volumes on macOS (pure Rust)

usage: ntfsw [--dry-run] [--allow-device --expect-serial <serial>] <command> <volume> [args]

<volume> is an NTFS image file, or an UNMOUNTED partition such as /dev/disk9s1
(unmount with `diskutil unmount /dev/disk9s1`; device access needs sudo).

read-only commands:
  info  <volume>                       volume size and free space
  ls    <volume> [path] [-l]           list a directory (default /)
  get   <volume> <ntfs-path> <local>   copy a file out (refuses to overwrite <local>)

write commands:
  put   <volume> <local> <ntfs-path>   copy a file in (refuses to overwrite), then verify it
  mkdir <volume> <ntfs-path>           make one directory
  rm    <volume> <ntfs-path>           remove a file or an empty directory
  mv    <volume> <old> <new>           rename or move (refuses to overwrite)

repair commands:
  check      <volume>                  read-only check of the volume's structures
  replay-log <volume> --undo <file>    redo what the Windows journal holds, as Windows does at
                                       mount, and leave the journal clean (the dirty flag stays);
                                       saves what it overwrites to <file>, a new file
  undo-replay <volume> <file>          put back what that replay overwrote

--dry-run       open the volume read-only and report what a write command would do,
                including whether Windows left the volume unsafe to write
--allow-device  required for write commands on a /dev path (images need nothing)
--min-free <pct> before a copy, warn when it would leave less than this percentage
                of the volume free (and, for an image file, of the disk holding it);
                a terminal asks whether to go on, a script stops. Default 5; 0 turns it off
--expect-serial required with --allow-device: the NTFS serial number that `ntfsw info` shows
                for the drive you mean. Disk numbers change when drives are replugged.

The volume is refused if Windows left it hibernated, dirty or with an unclean journal.
A device listed in ~/.config/ntfsw/protected-volumes is never written. One entry per line:
label:<volume label>, serial:<NTFS serial>, or a volume UUID as `diskutil info` shows it.
";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--version" | "-V")) {
        println!("ntfsw {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let dry_run = take_flag(&mut args, "--dry-run");
    let allow_device = take_flag(&mut args, "--allow-device");
    let long = take_flag(&mut args, "-l");
    let expect_serial = match take_value(&mut args, "--expect-serial") {
        Ok(v) => v,
        Err(e) => {
            eprintln!("ntfsw: {e}");
            return ExitCode::from(2);
        }
    };
    let min_free = match take_value(&mut args, "--min-free").and_then(|v| match v {
        None => Ok(5),
        Some(v) => v.parse::<u8>().ok().filter(|p| *p <= 100)
            .ok_or_else(|| format!("--min-free takes a whole percentage from 0 to 100, not {v}")),
    }) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("ntfsw: {e}");
            return ExitCode::from(2);
        }
    };
    rust_engine::MIN_FREE_PCT.store(min_free, std::sync::atomic::Ordering::Relaxed);
    let undo = match take_value(&mut args, "--undo") {
        Ok(v) => v,
        Err(e) => {
            eprintln!("ntfsw: {e}");
            return ExitCode::from(2);
        }
    };
    if args.len() < 2 || args[0] == "-h" || args[0] == "--help" {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    }
    match run(&args, dry_run, allow_device, long, expect_serial.as_deref(), undo.as_deref()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ntfsw: {e}");
            ExitCode::FAILURE
        }
    }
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

fn run(args: &[String], dry_run: bool, allow_device: bool, long: bool, expect_serial: Option<&str>, undo: Option<&str>) -> BoxResult<()> {
    let cmd = args[0].as_str();
    let dev = args[1].as_str();
    let rest = &args[2..];
    let writes = matches!(cmd, "put" | "mkdir" | "rm" | "mv" | "replay-log" | "undo-replay");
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
    if dev.starts_with("/dev/") {
        if let Some(mp) = mounted_at(dev)? {
            return Err(format!("{dev} is mounted at {mp}; unmount it first (diskutil unmount)").into());
        }
        if writes {
            let id = identity(dev)?;
            check_not_protected(dev, &id)?;
            if dry_run {
                println!("volume: label \"{}\", serial {}", id.label, id.serial);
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
        }
    }
    // Refused with nothing written: a dirty volume, Windows hibernated or
    // Fast Startup, a $LogFile that may hold work. Checked read-only.
    if writes && !matches!(cmd, "replay-log" | "undo-replay") {
        if let Err(e) = rust_engine::check_writable(dev) {
            let verb = if dry_run { "would be" } else { "is" };
            return Err(format!("{cmd} {verb} refused: {e}").into());
        }
    }
    match cmd {
        "info" | "check" | "replay-log" => need(0)?,
        "ls" if rest.len() > 1 => need(1)?,
        "get" | "put" | "mv" => need(2)?,
        "mkdir" | "rm" | "undo-replay" => need(1)?,
        "ls" => {}
        other => return Err(format!("unknown command {other}; see --help").into()),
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



struct Identity {
    label: String,
    serial: String,
}

/// The NTFS volume serial number, from the boot sector (offset 0x48), as 16 hex digits.
fn boot_serial(dev: &str) -> BoxResult<String> {
    let mut boot = [0u8; 512];
    File::open(dev)?.read_exact(&mut boot)?;
    if &boot[3..11] != b"NTFS    " {
        return Err(format!("{dev}: no NTFS boot sector").into());
    }
    Ok(format!("{:016X}", u64::from_le_bytes(boot[0x48..0x50].try_into().unwrap())))
}

fn identity(dev: &str) -> BoxResult<Identity> {
    let serial = boot_serial(dev)?;
    let label = rust_engine::label(dev)?;
    Ok(Identity { label, serial })
}

/// Refuse to write to a device listed in ~/.config/ntfsw/protected-volumes.
/// Entries: `label:<label>` (case-insensitive), `serial:<NTFS serial>`, or a
/// volume UUID as `diskutil info` shows it (only visible while macOS has the
/// volume mounted). `#` starts a comment. The list lives outside the
/// repository so it can name real drives.
fn check_not_protected(dev: &str, id: &Identity) -> BoxResult<()> {
    let list = protected_list_path();
    let text = match std::fs::read_to_string(&list) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", list.display()).into()),
    };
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
    };
    for entry in text.lines().map(|l| l.split('#').next().unwrap_or("").trim()).filter(|l| !l.is_empty()) {
        let hit = if let Some(l) = entry.strip_prefix("label:") {
            l.trim().to_lowercase() == id.label.to_lowercase()
        } else if let Some(s) = entry.strip_prefix("serial:") {
            s.trim().eq_ignore_ascii_case(&id.serial)
        } else {
            uuid.as_deref().is_some_and(|u| u.eq_ignore_ascii_case(entry))
        };
        if hit {
            return Err(format!("{dev} (label \"{}\") is on the protected list {}; refusing to write", id.label, list.display()).into());
        }
    }
    Ok(())
}

fn protected_list_path() -> std::path::PathBuf {
    // under sudo, use the invoking user's list, not root's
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
    std::path::Path::new(&home).join(".config/ntfsw/protected-volumes")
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
