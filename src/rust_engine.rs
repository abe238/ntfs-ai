//! The pure-Rust engine (rust-fs-ntfs), selected with NTFSW_ENGINE=rust.
//!
//! Work in progress: it runs the same commands as the libntfs-3g engine so the
//! test suite can compare the two. The safety checks in main.rs (mount, device
//! identity, protected list, Windows state) run before either engine.

use fs_ntfs::facade::{FileType, Filesystem};
use std::fs::File;
use std::io::{Read, Write};
use unicode_normalization::UnicodeNormalization;

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

fn split(path: &str) -> BoxResult<(&str, &str)> {
    match path.rfind('/') {
        Some(0) if path.len() > 1 => Ok(("/", &path[1..])),
        Some(i) if i + 1 < path.len() => Ok((&path[..i], &path[i + 1..])),
        _ => Err(format!("{path}: NTFS paths start with / and name a file").into()),
    }
}

fn exists(fs: &Filesystem, path: &str) -> bool {
    fs.stat(path).is_ok()
}

/// The Rust engine's read-write mount checks, on a read-only handle. On a
/// device, also flush it once before anything is written, so a disk that
/// refuses the flush is refused here instead of after a write.
pub fn check_writable(dev: &str) -> BoxResult<()> {
    fs_ntfs::check_rw_mount_readonly(std::path::Path::new(dev))?;
    Ok(())
}

fn probe_device_flush(dev: &str) -> BoxResult<()> {
    if dev.starts_with("/dev/") {
        let f = std::fs::OpenOptions::new().read(true).write(true).open(dev)?;
        fs_ntfs::block_io::sync_file_or_device(&f)
            .map_err(|e| format!("{dev}: the disk refused a flush ({e}); nothing written"))?;
    }
    Ok(())
}

pub fn run(cmd: &str, dev: &str, rest: &[String], long: bool) -> BoxResult<()> {
    if matches!(cmd, "put" | "mkdir" | "rm" | "mv") {
        probe_device_flush(dev)?;
    }
    // Same wording as the libntfs-3g engine for the common errors.
    run_inner(cmd, dev, rest, long).map_err(|e| {
        let m = e.to_string();
        if m.contains("not found") && !m.contains("No such file") {
            format!("{m}: No such file or directory").into()
        } else {
            e
        }
    })
}

fn run_inner(cmd: &str, dev: &str, rest: &[String], long: bool) -> BoxResult<()> {
    // Store and look up names in composed form (NFC), as Windows and ntfs-3g
    // do: macOS may hand us decomposed (NFD) names.
    let nfc = |s: &String| -> String { s.nfc().collect() };
    let rest: Vec<String> = match cmd {
        "put" => vec![rest[0].clone(), nfc(&rest[1])],
        "get" => vec![nfc(&rest[0]), rest[1].clone()],
        _ => rest.iter().map(nfc).collect(),
    };
    let rest = &rest[..];
    let writes = matches!(cmd, "put" | "mkdir" | "rm" | "mv");
    let fs = if writes { Filesystem::mount_rw(dev)? } else { Filesystem::mount(dev)? };
    match cmd {
        "ls" => {
            let path = rest.first().map(String::as_str).unwrap_or("/");
            let mut entries = fs.read_dir(path)?;
            entries.retain(|e| e.name != "." && e.name != ".." && !(path == "/" && e.file_record_number < 24));
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            for e in entries {
                let dir = e.file_type == FileType::Directory;
                if long {
                    let full = if path.ends_with('/') { format!("{path}{}", e.name) } else { format!("{path}/{}", e.name) };
                    let st = fs.stat(&full)?;
                    println!("{} {:>14} {}", if dir { 'd' } else { '-' }, if dir { 0 } else { st.size }, e.name);
                } else {
                    println!("{}{}", e.name, if dir { "/" } else { "" });
                }
            }
        }
        "get" => {
            let mut out = File::options().write(true).create_new(true).open(&rest[1])?;
            let size = fs.stat(&rest[0])?.size;
            let mut buf = vec![0u8; 1 << 20];
            let mut off = 0u64;
            while off < size {
                let n = fs.read_file(&rest[0], off, &mut buf)?;
                if n == 0 {
                    return Err(format!("{}: short read at {off} of {size}", rest[0]).into());
                }
                out.write_all(&buf[..n])?;
                off += n as u64;
            }
            out.sync_all()?;
        }
        "put" => {
            let (local, target) = (&rest[0], &rest[1]);
            if exists(&fs, target) {
                return Err(format!("{target}: already exists").into());
            }
            let mut data = Vec::new();
            File::open(local)?.read_to_end(&mut data)?;
            let (parent, base) = split(target)?;
            fs.create_file(parent, base)?;
            if let Err(e) = fs.write_file_contents(target, &data) {
                let _ = fs.unlink(target); // do not leave a partial file
                return Err(e.into());
            }
            // keep the source's modification time, as the libntfs-3g engine does
            let mtime = std::fs::metadata(local)?.modified()?;
            if let Ok(d) = mtime.duration_since(std::time::UNIX_EPOCH) {
                let nt = (d.as_secs() + 11_644_473_600) * 10_000_000 + u64::from(d.subsec_nanos() / 100);
                let times = fs_ntfs::write::FileTimes { modification: Some(nt), ..Default::default() };
                fs_ntfs::write::set_times(std::path::Path::new(dev), target, times)?;
            }
            // read back and compare
            let mut back = vec![0u8; data.len()];
            let mut off = 0usize;
            while off < data.len() {
                let n = fs.read_file(target, off as u64, &mut back[off..])?;
                if n == 0 {
                    break;
                }
                off += n;
            }
            if off != data.len() || back != data {
                return Err(format!("{target}: VERIFY FAILED, the copy on the volume differs from {local}").into());
            }
            println!("copied and verified {} bytes to {target}", data.len());
        }
        "mkdir" => {
            if exists(&fs, &rest[0]) {
                return Err(format!("{}: File exists", rest[0]).into());
            }
            let (parent, base) = split(&rest[0])?;
            fs.mkdir(parent, base)?;
        }
        "rm" => {
            let st = fs.stat(&rest[0])?;
            if st.file_type == FileType::Directory {
                let n = fs.read_dir(&rest[0])?.iter().filter(|e| e.name != "." && e.name != "..").count();
                if n > 0 {
                    return Err(format!("{}: directory not empty", rest[0]).into());
                }
                fs.rmdir(&rest[0])?;
            } else {
                fs.unlink(&rest[0])?;
            }
        }
        "mv" => {
            if rest[1].starts_with(&format!("{}/", rest[0])) {
                return Err(format!("{} -> {}: Invalid argument (a directory cannot move into itself)", rest[0], rest[1]).into());
            }
            if exists(&fs, &rest[1]) {
                return Err(format!("{}: File exists", rest[1]).into());
            }
            let (parent, base) = split(&rest[1])?;
            let (old_parent, _) = split(&rest[0])?;
            if parent == old_parent {
                fs.rename(&rest[0], base)?;
            } else {
                fs.move_to(&rest[0], parent, base)?;
            }
        }
        other => return Err(format!("the rust engine does not do {other} yet").into()),
    }
    Ok(())
}
