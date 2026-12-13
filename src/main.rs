//! ntfsw: read and write NTFS volumes on macOS from the command line.

mod ffi;
mod rust_engine;
mod volume;

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::process::ExitCode;
use volume::Volume;

const USAGE: &str = "\
ntfsw: read and write NTFS volumes on macOS (built on libntfs-3g)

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

--dry-run       open the volume read-only and report what a write command would do,
                including whether Windows left the volume unsafe to write
--allow-device  required for write commands on a /dev path (images need nothing)
--expect-serial required with --allow-device: the NTFS serial number that `ntfsw info` shows
                for the drive you mean. Disk numbers change when drives are replugged.

The volume is refused if Windows left it hibernated, dirty or with an unclean journal.
A device listed in ~/.config/ntfsw/protected-volumes is never written. One entry per line:
label:<volume label>, serial:<NTFS serial>, or a volume UUID as `diskutil info` shows it.
";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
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
    if args.len() < 2 || args[0] == "-h" || args[0] == "--help" {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    }
    match run(&args, dry_run, allow_device, long, expect_serial.as_deref()) {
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

fn run(args: &[String], dry_run: bool, allow_device: bool, long: bool, expect_serial: Option<&str>) -> BoxResult<()> {
    let cmd = args[0].as_str();
    let dev = args[1].as_str();
    let rest = &args[2..];
    let writes = matches!(cmd, "put" | "mkdir" | "rm" | "mv" | "set-dos-name");
    let need = |n: usize| -> BoxResult<()> {
        if rest.len() != n {
            return Err(format!("{cmd} takes {n} argument(s) after the volume; see --help").into());
        }
        Ok(())
    };

    if dev.starts_with("/dev/rdisk") {
        // The raw node needs sector-aligned I/O, which libntfs-3g does not do:
        // every operation fails with EINVAL. The buffered block node works.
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
    // Both engines refuse these on their own too; checked here once more,
    // read-only, before any write (and reported by --dry-run).
    if writes && std::env::var("NTFSW_ENGINE").as_deref() != Ok("ntfs-3g") {
        // the Rust engine's own mount checks, read-only
        if let Err(e) = rust_engine::check_writable(dev) {
            let verb = if dry_run { "would be" } else { "is" };
            return Err(format!("{cmd} {verb} refused by the Rust engine: {e}").into());
        }
    }
    if writes {
        let blockers = volume::preflight(dev)?;
        if blockers != 0 {
            let verb = if dry_run { "would be" } else { "is" };
            return Err(format!("{cmd} {verb} refused: {}", volume::describe_blockers(blockers)).into());
        }
    }

    // The pure-Rust engine (vendored rust-fs-ntfs) does the writes; the
    // libntfs-3g engine stays available with NTFSW_ENGINE=ntfs-3g.
    if std::env::var("NTFSW_ENGINE").as_deref() != Ok("ntfs-3g") && cmd != "info" && cmd != "set-dos-name" && !dry_run {
        match cmd {
            "get" | "put" | "mv" => need(2)?,
            "mkdir" | "rm" => need(1)?,
            _ => {}
        }
        return rust_engine::run(cmd, dev, rest, long);
    }

    let readonly = !writes || dry_run;
    let vol = Volume::open(dev, readonly)?;
    match cmd {
        "info" => {
            need(0)?;
            let (free, total) = vol.space()?;
            println!("label \"{}\"", vol.label());
            println!("serial {}", boot_serial(dev)?);
            println!("size {total} bytes ({})", human(total));
            println!("free {free} bytes ({})", human(free));
            match volume::preflight(dev)? {
                0 => println!("writable: yes"),
                b => println!("writable: no, {}", volume::describe_blockers(b)),
            }
        }
        "ls" => {
            let path = rest.first().map(String::as_str).unwrap_or("/");
            for e in vol.list(path)? {
                let full = join(path, &e.name);
                if long {
                    let st = vol.stat(&full)?;
                    let kind = if e.is_dir { 'd' } else { '-' };
                    println!("{kind} {:>14} {}", st.size, e.name);
                } else {
                    println!("{}{}", e.name, if e.is_dir { "/" } else { "" });
                }
            }
        }
        "get" => {
            need(2)?;
            let out = File::options().write(true).create_new(true).open(&rest[1])
                .map_err(|e| format!("{}: {e}", rest[1]))?;
            vol.get(&rest[0], &out)?;
            out.sync_all()?;
        }
        "put" => {
            need(2)?;
            let (local, target) = (&rest[0], &rest[1]);
            let src = File::open(local).map_err(|e| format!("{local}: {e}"))?;
            let meta = src.metadata()?;
            if !meta.is_file() {
                return Err(format!("{local}: not a regular file").into());
            }
            if vol.exists(target)? {
                return Err(format!("{target}: already exists").into());
            }
            let (free, _) = vol.space()?;
            if meta.len() > free {
                return Err(format!("{target}: needs {} but the volume has {} free", human(meta.len()), human(free)).into());
            }
            if dry_run {
                println!("would copy {} ({} bytes) to {target}", local, meta.len());
                return Ok(vol.close()?);
            }
            vol.put(&src, meta.len(), meta.mtime(), target)?;
            vol.close()?;
            verify_put(dev, local, target)?;
            println!("copied and verified {} bytes to {target}", meta.len());
            return Ok(());
        }
        "mkdir" => {
            need(1)?;
            if dry_run {
                check_absent(&vol, &rest[0])?;
                check_parent_dir(&vol, &rest[0])?;
                println!("would create directory {}", rest[0]);
            } else {
                vol.mkdir(&rest[0])?;
            }
        }
        "rm" => {
            need(1)?;
            let st = vol.stat(&rest[0])?;
            if st.is_dir != 0 && !vol.list(&rest[0])?.is_empty() {
                return Err(format!("{}: directory not empty", rest[0]).into());
            }
            if dry_run {
                let what = if st.is_dir != 0 { "empty directory".to_string() } else { format!("file of {} bytes", st.size) };
                println!("would remove {} ({what})", rest[0]);
            } else {
                vol.rm(&rest[0])?;
            }
        }
        "mv" => {
            need(2)?;
            if dry_run {
                vol.stat(&rest[0])?;
                check_absent(&vol, &rest[1])?;
                check_parent_dir(&vol, &rest[1])?;
                println!("would move {} to {}", rest[0], rest[1]);
            } else {
                vol.rename(&rest[0], &rest[1])?;
            }
        }
        // Undocumented, for building test images: give a name a DOS 8.3 alias.
        "set-dos-name" => {
            need(2)?;
            if !dry_run {
                vol.set_dos_name(&rest[0], &rest[1])?;
            }
        }
        other => return Err(format!("unknown command {other}; see --help").into()),
    }
    vol.close()?;
    Ok(())
}

fn check_absent(vol: &Volume, path: &str) -> BoxResult<()> {
    if vol.exists(path)? {
        return Err(format!("{path}: already exists").into());
    }
    Ok(())
}

fn check_parent_dir(vol: &Volume, path: &str) -> BoxResult<()> {
    let parent = match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => return Err(format!("{path}: NTFS paths start with /").into()),
    };
    if vol.stat(parent)?.is_dir == 0 {
        return Err(format!("{parent}: not a directory").into());
    }
    Ok(())
}

/// Reopen the volume read-only and compare the new file with the source, byte for byte.
fn verify_put(dev: &str, local: &str, target: &str) -> BoxResult<()> {
    let vol = Volume::open(dev, true)?;
    let tmp = std::env::temp_dir().join(format!("ntfsw-verify-{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let out = File::options().read(true).write(true).create_new(true).open(&tmp)?;
    let res = vol.get(target, &out);
    vol.close()?;
    res?;
    let same = files_equal(local, tmp.to_str().unwrap_or_default());
    let _ = std::fs::remove_file(&tmp);
    if !same? {
        return Err(format!("{target}: VERIFY FAILED, the copy on the volume differs from {local}").into());
    }
    Ok(())
}

fn files_equal(a: &str, b: &str) -> BoxResult<bool> {
    let (mut fa, mut fb) = (File::open(a)?, File::open(b)?);
    if fa.metadata()?.len() != fb.metadata()?.len() {
        return Ok(false);
    }
    let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
    loop {
        let n = read_full(&mut fa, &mut ba)?;
        let m = read_full(&mut fb, &mut bb)?;
        if n != m || ba[..n] != bb[..m] {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

fn read_full(f: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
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
    let vol = Volume::open(dev, true)?;
    let label = vol.label();
    vol.close()?;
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
    let out = std::process::Command::new("/usr/sbin/diskutil").args(["info", &block]).output()?;
    let uuid = String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.trim().strip_prefix("Volume UUID:").map(|u| u.trim().to_uppercase()));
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

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

fn human(n: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1000.0 && i < units.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    format!("{v:.1} {}", units[i])
}
