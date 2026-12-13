//! ntfsw: read and write NTFS volumes on macOS from the command line.

mod ffi;
mod volume;

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::process::ExitCode;
use volume::Volume;

const USAGE: &str = "\
ntfsw: read and write NTFS volumes on macOS (built on libntfs-3g)

usage: ntfsw [--dry-run] [--allow-device] <command> <volume> [args]

<volume> is an NTFS image file, or an UNMOUNTED raw device such as /dev/rdisk9s1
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

--dry-run       open the volume read-only and report what a write command would do
--allow-device  required for write commands on a /dev path (images need nothing)

The volume is refused if Windows left it hibernated, dirty or with an unclean journal.
";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let dry_run = take_flag(&mut args, "--dry-run");
    let allow_device = take_flag(&mut args, "--allow-device");
    let long = take_flag(&mut args, "-l");
    if args.len() < 2 || args[0] == "-h" || args[0] == "--help" {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    }
    match run(&args, dry_run, allow_device, long) {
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

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

fn run(args: &[String], dry_run: bool, allow_device: bool, long: bool) -> BoxResult<()> {
    let cmd = args[0].as_str();
    let dev = args[1].as_str();
    let rest = &args[2..];
    let writes = matches!(cmd, "put" | "mkdir" | "rm" | "mv");
    let need = |n: usize| -> BoxResult<()> {
        if rest.len() != n {
            return Err(format!("{cmd} takes {n} argument(s) after the volume; see --help").into());
        }
        Ok(())
    };

    if dev.starts_with("/dev/") {
        if let Some(mp) = mounted_at(dev)? {
            return Err(format!("{dev} is mounted at {mp}; unmount it first (diskutil unmount)").into());
        }
        if writes && !dry_run && !allow_device {
            return Err("writing to a device needs --allow-device (try --dry-run first)".into());
        }
    }

    let readonly = !writes || dry_run;
    let vol = Volume::open(dev, readonly)?;
    match cmd {
        "info" => {
            need(0)?;
            let (free, total) = vol.space()?;
            println!("size {total} bytes ({})", human(total));
            println!("free {free} bytes ({})", human(free));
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
