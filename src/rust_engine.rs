//! The NTFS engine: rust-fs-ntfs, kept in engine/ with our fixes (engine/PATCHES.md).
//!
//! The safety checks in main.rs (mount, device identity, protected list,
//! Windows state) run before anything here writes.

use crate::invoker::as_invoker;
use fs_ntfs::block_io::{BlockIo, Pin};
use fs_ntfs::facade::{FileType, Filesystem};
use fs_ntfs::read::nonresident_contiguous_disk_range;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use unicode_normalization::UnicodeNormalization;

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

pub(crate) fn split(path: &str) -> BoxResult<(&str, &str)> {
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

pub(crate) fn probe_device_flush(dev: &str) -> BoxResult<()> {
    if dev.starts_with("/dev/") {
        let f = std::fs::OpenOptions::new().read(true).write(true).open(dev)?;
        fs_ntfs::block_io::sync_file_or_device(&f)
            .map_err(|e| format!("{dev}: the disk refused a flush ({e}); nothing written"))?;
    }
    Ok(())
}

/// Hold on to the volume `dev` leads to, for as long as the pin lives: each
/// later open of `dev` must find the same serial number. Refused if it is not
/// the volume `--expect-serial` names, or not `serial`, read earlier.
pub(crate) fn pin(dev: &str, serial: Option<&str>) -> BoxResult<Pin> {
    let args: Vec<String> = std::env::args().collect();
    let named = args.iter().position(|a| a == "--expect-serial").and_then(|i| args.get(i + 1));
    let pin = Pin::new(std::path::Path::new(dev))?;
    let now = format!("{:016X}", pin.serial());
    if named.map(String::as_str).into_iter().chain(serial).any(|s| !s.eq_ignore_ascii_case(&now)) {
        return Err(Box::new(crate::ux::Coded { code: "serial_mismatch", message: format!("{dev} changed to another drive; nothing done") }));
    }
    Ok(pin)
}

/// The engine keeps one write session a process, so tests take turns.
#[cfg(test)]
pub(crate) static ONE_SESSION: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Start a write session: the volume is pinned, and marked dirty before the
/// first write, so a write cut off part way (a pulled cable, a crash, Ctrl-C)
/// leaves it asking Windows for a full check instead of passing as clean.
pub(crate) fn begin_write_session(dev: &str, serial: Option<&str>) -> BoxResult<Pin> {
    let pin = pin(dev, serial)?;
    probe_device_flush(dev)?;
    let mut io = fs_ntfs::fsck::PathIo::open(std::path::Path::new(dev))?;
    fs_ntfs::fsck::begin_write_session_io(&mut io)?;
    Ok(pin)
}

fn nfc_args(cmd: &str, rest: &[String]) -> Vec<String> {
    // Store and look up names in composed form (NFC), as Windows does: macOS
    // may hand us decomposed (NFD) names.
    let nfc = |s: &String| -> String { s.nfc().collect() };
    match cmd {
        "put" => vec![rest[0].clone(), nfc(&rest[1])],
        "get" => vec![nfc(&rest[0]), rest[1].clone()],
        _ => rest.iter().map(nfc).collect(),
    }
}

/// The volume label, read-only.
pub fn label(dev: &str) -> BoxResult<String> {
    Ok(Filesystem::mount(dev)?.volume_info()?.volume_name)
}

/// Label, serial, size, free space, and whether a write would be refused.
pub fn info(dev: &str, serial: String) -> BoxResult<()> {
    let fs = Filesystem::mount(dev)?;
    let vi = fs.volume_info()?;
    let st = fs.volume_stats()?;
    let total = vi.total_clusters * u64::from(vi.cluster_size);
    let free = st.free_clusters * u64::from(vi.cluster_size);
    out!("label \"{}\"", vi.volume_name);
    out!("serial {serial}");
    out!("size {total} bytes ({})", crate::human(total));
    out!("free {free} bytes ({})", crate::human(free));
    match check_writable(dev) {
        Ok(()) => out!("writable: yes"),
        Err(e) => out!("writable: no, {e}"),
    }
    Ok(())
}

/// What a write command would do, on a read-only mount.
pub fn dry_run(cmd: &str, dev: &str, rest: &[String]) -> BoxResult<()> {
    let rest = nfc_args(cmd, rest);
    let fs = Filesystem::mount(dev)?;
    let absent = |p: &str| -> BoxResult<()> {
        if exists(&fs, p) {
            return Err(format!("{p}: already exists").into());
        }
        let (parent, _) = split(p)?;
        if fs.stat(parent).map_err(not_found)?.file_type != FileType::Directory {
            return Err(format!("{parent}: not a directory").into());
        }
        Ok(())
    };
    match cmd {
        "put" => {
            let meta = as_invoker(rest[0].as_ref(), || std::fs::metadata(&rest[0]))?.map_err(|e| format!("{}: {e}", rest[0]))?;
            absent(&rest[1])?;
            check_space(&fs, dev, meta.len(), &rest[1])?;
            out!("would copy {} ({} bytes) to {}", rest[0], meta.len(), rest[1]);
        }
        "mkdir" => {
            absent(&rest[0])?;
            out!("would create directory {}", rest[0]);
        }
        "rm" => {
            let st = fs.stat(&rest[0]).map_err(not_found)?;
            if st.file_type == FileType::Directory {
                if dir_len(&fs, &rest[0])? > 0 {
                    return Err(format!("{}: directory not empty", rest[0]).into());
                }
                out!("would remove {} (empty directory)", rest[0]);
            } else {
                out!("would remove {} (file of {} bytes)", rest[0], st.size);
            }
        }
        "mv" => {
            fs.stat(&rest[0]).map_err(not_found)?;
            absent(&rest[1])?;
            out!("would move {} to {}", rest[0], rest[1]);
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn not_found(e: fs_ntfs::facade::Error) -> Box<dyn std::error::Error> {
    let m = e.to_string();
    if m.contains("not found") && !m.contains("No such file") {
        format!("{m}: No such file or directory").into()
    } else {
        m.into()
    }
}

/// A directory listing as the Finder mount and `find` show it: no "." and
/// "..", no NTFS system files in the root, and one entry per file record (a
/// long name and its DOS 8.3 partner), sorted by record number.
pub(crate) fn visible_entries(mut list: Vec<fs_ntfs::facade::DirEntry>, dir: &str) -> Vec<fs_ntfs::facade::DirEntry> {
    list.retain(|e| e.name != "." && e.name != ".." && !(dir == "/" && e.file_record_number < 24));
    list.sort_by_key(|e| e.file_record_number);
    list.dedup_by_key(|e| e.file_record_number); // a long name and its DOS 8.3 partner
    list
}

pub(crate) fn dir_len(fs: &Filesystem, path: &str) -> BoxResult<usize> {
    Ok(fs.read_dir(path)?.iter().filter(|e| e.name != "." && e.name != "..").count())
}

/// `--min-free`: the percentage of free space a copy should leave behind.
/// A process-wide setting, read once per copy, so it is a plain atomic rather
/// than a parameter threaded through every command.
pub static MIN_FREE_PCT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(5);

pub(crate) fn check_space(fs: &Filesystem, dev: &str, len: u64, target: &str) -> BoxResult<()> {
    let vi = fs.volume_info()?;
    let total = vi.total_clusters * u64::from(vi.cluster_size);
    let free = fs.volume_stats()?.free_clusters * u64::from(vi.cluster_size);
    if len > free {
        return Err(format!("{target}: needs {} but the volume has {} free", crate::human(len), crate::human(free)).into());
    }
    let pct = u64::from(MIN_FREE_PCT.load(std::sync::atomic::Ordering::Relaxed));
    if pct == 0 {
        return Ok(());
    }
    let mut low = Vec::new();
    if (free - len) as u128 * 100 < total as u128 * pct as u128 {
        low.push(format!("the volume would have {} of {} free", crate::human(free - len), crate::human(total)));
    }
    // An image file may be sparse, so the copy can grow it on the disk that
    // holds it by up to its own size.
    if !dev.starts_with("/dev/") {
        if let Some((hfree, htotal)) = host_space(dev) {
            if hfree.saturating_sub(len) as u128 * 100 < htotal as u128 * pct as u128 {
                low.push(format!("the disk holding {dev} would have {} of {} free", crate::human(hfree.saturating_sub(len)), crate::human(htotal)));
            }
        }
    }
    if low.is_empty() {
        return Ok(());
    }
    let msg = format!("{target}: after this copy {}, under {pct}%; the copy may fail or slow down", low.join(" and "));
    if !crate::json_mode() && std::io::IsTerminal::is_terminal(&std::io::stdin()) && std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        eprint!("ntfs-ai: {msg}. Go on anyway? [y/N] ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if matches!(answer.trim(), "y" | "Y" | "yes") {
            return Ok(());
        }
        return Err(format!("{target}: not copied").into());
    }
    Err(format!("{msg}. Not copied; pass --min-free 0 (or a lower percentage) to copy anyway").into())
}

/// Free and total bytes of the file system holding `path`.
pub(crate) fn host_space(path: &str) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(path).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let f = st.f_frsize as u64;
    Some((st.f_bavail as u64 * f, st.f_blocks as u64 * f))
}

/// `put` copies and verifies this much at a time, so memory use does not grow
/// with the file.
const PUT_CHUNK: usize = 8 << 20;

/// Fill `buf` from `r` unless the end comes first; returns the bytes read.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> BoxResult<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// Write `len` bytes of `src` into the new, empty file `target`. The first
/// chunk goes through the engine's whole-file write, which keeps a small file
/// inside its MFT record and places a fragmented one. A larger file then gets
/// the rest of its space before any more data is written: one run if a free
/// run is big enough, else the largest pieces free space offers (the request
/// halves on a refusal, down to one cluster, and doubles again after each
/// success), so it lands in few fragments. The data is then written into that
/// space a chunk at a time.
fn put_streamed(fs: &Filesystem, dev: &str, mut src: &File, len: u64, target: &str) -> BoxResult<()> {
    let vol = std::path::Path::new(dev);
    let cluster = u64::from(fs.volume_info()?.cluster_size).max(1);
    let mut buf = vec![0u8; PUT_CHUNK];
    let first = (len as usize).min(PUT_CHUNK);
    let n = read_full(&mut src, &mut buf[..first])?;
    fs.write_file_contents(target, &buf[..n])?;
    let mut off = n as u64;
    if off < len.min(PUT_CHUNK as u64) {
        return Ok(()); // the source shrank; the size check after the copy reports it
    }
    let (mut size, mut step) = (off, len - off);
    while size < len {
        let to = len.min(size + step);
        match fs_ntfs::write::grow_nonresident(vol, target, to) {
            Ok(_) => {
                size = to;
                step = step.saturating_mul(2);
            }
            Err(e) if e.kind() == fs_ntfs::error::Kind::NoSpace && step > cluster => step = (step / 2).max(cluster),
            Err(e) => return Err(e.into()),
        }
    }
    while off < len {
        let n = read_full(&mut src, &mut buf)?;
        if n == 0 {
            break; // the source shrank; the size check after the copy reports it
        }
        let n = n.min((len - off) as usize);
        fs_ntfs::write::write_at(vol, target, off, &buf[..n])?;
        off += n as u64;
    }
    Ok(())
}

/// Copy `local` into `part` (an empty file already on the volume), keep the
/// source's modification time, and read the copy back against the source.
/// On failure, says whether the partial copy is worth keeping: only a copy
/// that was fully written but reads back different is kept, to look at.
fn put_copy(fs: &Filesystem, dev: &str, local: &str, mut src: &File, len: u64, part: &str) -> Result<(), (bool, Box<dyn std::error::Error>)> {
    let lose = |e: Box<dyn std::error::Error>| (false, e);
    put_streamed(fs, dev, src, len, part).map_err(lose)?;
    // keep the source's modification time
    let mtime = src.metadata().and_then(|m| m.modified()).map_err(|e| lose(e.into()))?;
    if let Ok(d) = mtime.duration_since(std::time::UNIX_EPOCH) {
        let nt = (d.as_secs() + 11_644_473_600) * 10_000_000 + u64::from(d.subsec_nanos() / 100);
        let times = fs_ntfs::write::FileTimes { modification: Some(nt), ..Default::default() };
        fs_ntfs::write::set_times(std::path::Path::new(dev), part, times).map_err(|e| lose(e.into()))?;
    }
    // read back and compare, a chunk at a time against the source
    src.seek(SeekFrom::Start(0)).map_err(|e| lose(format!("{local}: {e}").into()))?;
    let (mut want, mut got) = (vec![0u8; PUT_CHUNK], vec![0u8; PUT_CHUNK]);
    let mut off = 0u64;
    loop {
        let n = read_full(&mut src, &mut want).map_err(lose)?;
        let mut m = 0;
        while m < n {
            let k = fs.read_file(part, off + m as u64, &mut got[m..n]).map_err(|e| lose(e.into()))?;
            if k == 0 {
                break;
            }
            m += k;
        }
        if off + (n as u64) > len || fs.stat(part).map_err(|e| lose(e.into()))?.size != len {
            return Err(lose(format!("{local} changed size while it was copied; nothing kept").into()));
        }
        if m != n || got[..n] != want[..n] {
            return Err((true, format!("VERIFY FAILED: the copy on the volume ({part}) differs from {local}; kept for inspection").into()));
        }
        off += n as u64;
        if n < PUT_CHUNK {
            break;
        }
    }
    if off != len {
        return Err(lose(format!("{local} changed size while it was copied; nothing kept").into()));
    }
    Ok(())
}

pub fn run(cmd: &str, dev: &str, rest: &[String], long: bool) -> BoxResult<()> {
    let writes = matches!(cmd, "put" | "mkdir" | "rm" | "mv");
    let _pin = if writes { Some(begin_write_session(dev, None)?) } else { None };
    // "No such file or directory" for a missing name, as elsewhere on macOS.
    let result = run_inner(cmd, dev, rest, long).map_err(|e| {
        let m = e.to_string();
        if m.contains("not found") && !m.contains("No such file") {
            format!("{m}: No such file or directory").into()
        } else {
            e
        }
    });
    if writes {
        if let Err(e) = end_write_session(dev, result.is_ok()) {
            // Keep the command's own error; report the mark's alongside it.
            if result.is_ok() {
                return Err(e);
            }
            eprintln!("ntfs-ai: {e}");
        }
    }
    result
}

/// Clear the dirty mark a write session set. After a failed command the
/// volume is checked first (reading only), and the mark is cleared only if
/// the check finds nothing wrong; otherwise it stays, so Windows runs a full
/// check. The check reads every record: on a large drive a refused command
/// costs that read, the price of never clearing the mark blind.
pub(crate) fn end_write_session(dev: &str, succeeded: bool) -> BoxResult<()> {
    let path = std::path::Path::new(dev);
    if !succeeded {
        let mut ro = fs_ntfs::block_io::PathIo::open_ro(path)?;
        let clean = fs_ntfs::fsck::check_io(&mut ro).map(|r| r.findings.is_empty()).unwrap_or(false);
        if !clean {
            eprintln!("ntfs-ai: the volume stays marked for a full check: run chkdsk on Windows before writing to it again");
            return Ok(());
        }
    }
    let mut io = fs_ntfs::fsck::PathIo::open(path)?;
    fs_ntfs::fsck::end_write_session_io(&mut io)
        .map_err(|e| format!("{dev}: could not clear the in-progress mark ({e}); run chkdsk on Windows before writing to it again").into())
}

fn run_inner(cmd: &str, dev: &str, rest: &[String], long: bool) -> BoxResult<()> {
    let writes = matches!(cmd, "put" | "mkdir" | "rm" | "mv");
    let fs = if writes { Filesystem::mount_rw(dev)? } else { Filesystem::mount(dev)? };
    exec(&fs, cmd, dev, rest, long)
}

/// Run one `ls`, `get`, `put`, `mkdir`, `rm` or `mv` on a volume already
/// mounted (read-write for the four that write, inside a write session).
/// `batch` runs many of these on one mount.
pub(crate) fn exec(fs: &Filesystem, cmd: &str, dev: &str, rest: &[String], long: bool) -> BoxResult<()> {
    let rest = nfc_args(cmd, rest);
    let rest = &rest[..];
    match cmd {
        "ls" => {
            let path = rest.first().map(String::as_str).unwrap_or("/");
            let mut entries = fs.read_dir(path)?;
            entries.retain(|e| e.name != "." && e.name != ".." && !(path == "/" && e.file_record_number < 24));
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            for e in entries {
                let dir = e.file_type == FileType::Directory;
                let st = if long {
                    let full = if path.ends_with('/') { format!("{path}{}", e.name) } else { format!("{path}/{}", e.name) };
                    Some(fs.stat(&full)?)
                } else {
                    None
                };
                let size = st.as_ref().filter(|_| !dir).map(|a| a.size);
                if crate::json_mode() {
                    let size = size.map(|n| format!(",\"size\":{n}")).unwrap_or_default();
                    let mtime = st.as_ref().map(|a| format!(",\"mtime\":{}", a.mtime_sec)).unwrap_or_default();
                    crate::emit_entry(format!("{{\"name\":{},\"dir\":{dir}{size}{mtime}}}", crate::json_str(&e.name)));
                } else if long {
                    let when = st.as_ref().map(|a| utc_minute(a.mtime_sec)).unwrap_or_default();
                    out!("{} {:>14} {when} {}", if dir { 'd' } else { '-' }, size.unwrap_or(0), e.name);
                } else {
                    out!("{}{}", e.name, if dir { "/" } else { "" });
                }
            }
        }
        "get" => {
            // Look the file up first: a missing one leaves no empty local file behind.
            let size = fs.stat(&rest[0])?.size;
            let local = std::path::Path::new(&rest[1]);
            let mut out = as_invoker(local, || File::options().write(true).create_new(true).open(local))?
                .map_err(|e| format!("{}: {e}", rest[1]))?;
            let copied = (|| -> BoxResult<()> {
                // 8 MB a read: each read looks the path up again.
                let mut buf = vec![0u8; 8 << 20];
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
                Ok(())
            })();
            if let Err(e) = copied {
                // This command made the file; a partial copy must not pass for the file.
                let _ = as_invoker(local, || std::fs::remove_file(local));
                return Err(e);
            }
        }
        "put" => {
            let (local, target) = (&rest[0], &rest[1]);
            if exists(&fs, target) {
                return Err(format!("{target}: already exists").into());
            }
            let src = as_invoker(local.as_ref(), || File::open(local))?.map_err(|e| format!("{local}: {e}"))?;
            if !src.metadata()?.is_file() {
                return Err(format!("{local}: not a regular file").into());
            }
            let len = src.metadata()?.len();
            check_space(&fs, dev, len, target)?;
            // The copy is made under a temporary name and gets its real name
            // only once it reads back identical, so a copy cut off part way
            // (Ctrl-C, a pulled cable) is plainly marked as partial. The file
            // is created under its real name first, so a name the volume
            // cannot hold is refused before anything is copied.
            let (parent, base) = split(target)?;
            let part_base = format!(".ntfs-ai-partial-{}", std::process::id());
            let part = if parent == "/" { format!("/{part_base}") } else { format!("{parent}/{part_base}") };
            if exists(&fs, &part) {
                return Err(format!("{part} already exists; remove it first").into());
            }
            fs.create_file(parent, base)?;
            if let Err(e) = fs.rename(target, &part_base) {
                let _ = fs.unlink(target);
                return Err(e.into());
            }
            if let Err((keep, e)) = put_copy(&fs, dev, local, &src, len, &part) {
                if !keep {
                    let _ = fs.unlink(&part); // do not leave a partial file
                }
                return Err(format!("{target}: {e}").into());
            }
            if let Err(e) = fs.rename(&part, base) {
                let _ = fs.unlink(&part);
                return Err(format!("{target}: copied and verified, but naming it failed ({e}); nothing kept").into());
            }
            out!("copied and verified {len} bytes to {target}");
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
                if dir_len(&fs, &rest[0])? > 0 {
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

/// `check`: the library's read-only volume check. Writes nothing.
pub fn check(dev: &str) -> BoxResult<bool> {
    let mut io = fs_ntfs::block_io::PathIo::open_ro(std::path::Path::new(dev))?;
    let r = fs_ntfs::fsck::check_io(&mut io)?;
    out!("dirty flag: {}", if r.dirty { "set" } else { "clear" });
    out!("journal: {}", r.logfile.describe());
    out!("records checked: {}", r.records_scanned);
    if r.clusters_scanned == 0 {
        out!("cluster bitmap: not compared (the journal holds work; compared after a replay)");
    } else {
        out!("clusters checked: {}", r.clusters_scanned);
    }
    out!("problems found: {}", r.findings.len());
    for f in r.findings.iter().take(20) {
        out!("  {f:?}");
    }
    Ok(r.findings.is_empty())
}

/// `replay-log`: redo what the journal ($LogFile) holds, as Windows does when
/// it mounts the volume, then leave the journal clean. The dirty flag is not
/// touched. With `dry_run`, plan the replay and write nothing.
///
/// A real replay first plans every write (reading only), saves the bytes each
/// write will replace to `undo` (`undo-replay` puts them back), then replays
/// and checks that the volume holds exactly what the plan said.
pub fn replay_log(dev: &str, dry_run: bool, serial: &str, undo: Option<&str>) -> BoxResult<()> {
    let path = std::path::Path::new(dev);
    let _pin = pin(dev, Some(serial))?;
    let mut io = fs_ntfs::block_io::PathIo::open_ro(path)?;
    let state = fs_ntfs::fsck::logfile_state_io(&mut io)?;
    out!("journal now: {}", state.describe());
    if !state.needs_replay() {
        // Windows leaves a clean journal in a format the replayer may not
        // take (LFS 1.x after a clean eject); there is nothing in it to redo.
        out!("nothing to replay: the journal holds no work; nothing written");
        return Ok(());
    }
    let plan = fs_ntfs::repair_plan::plan_fsck_io(&mut io, Default::default())?;
    let writes: Vec<&fs_ntfs::repair_plan::PlannedWrite> = plan.units.iter().flat_map(|u| &u.writes).collect();
    let bytes: usize = writes.iter().map(|w| w.after.len()).sum();
    out!("replay {} {} writes ({bytes} bytes) in {} flush steps", if dry_run { "would make" } else { "makes" }, writes.len(), plan.units.len());
    if dry_run {
        out!("journal after: {}", plan.report.logfile.describe());
        out!("dirty flag after: {} (never changed by replay-log)", if plan.report.dirty { "set" } else { "clear" });
        return Ok(());
    }
    drop(io);
    let undo = undo.ok_or("replay-log needs --undo <new file> to save what it overwrites; nothing written")?;
    save_undo(undo, serial, &writes)?;
    out!("undo saved: {undo} (restore with: ntfs-ai undo-replay <volume> {undo})");

    probe_device_flush(dev)?;
    let r = fs_ntfs::fsck::replay_logfile(path)?;
    out!(
        "replayed: {} journal records read, {} changes applied, {} blocks written",
        r.records, r.applied, r.blocks_written
    );
    let mut io = fs_ntfs::block_io::PathIo::open_ro(path)?;
    let last = left_by(writes.iter().map(|w| (w.offset, &w.after[..])));
    for (off, want) in &last {
        let mut got = vec![0u8; want.len()];
        fs_ntfs::block_io::BlockIo::read_exact_at(&mut io, *off, &mut got)?;
        if got != *want {
            return Err(format!("after the replay, offset {off} does not hold what the plan wrote; restore with undo-replay").into());
        }
    }
    out!("verified: the volume holds every planned write ({} ranges)", last.len());
    out!("journal now: {}", fs_ntfs::fsck::logfile_state_io(&mut io)?.describe());
    Ok(())
}

/// What writes made in this order leave on the disk: for every byte, the last
/// write that covers it, as ranges that do not overlap. Two writes can cover
/// the same bytes from different offsets, such as a cluster of `$MFTMirr` and
/// one record in it.
fn left_by<'a>(writes: impl DoubleEndedIterator<Item = (u64, &'a [u8])>) -> std::collections::BTreeMap<u64, &'a [u8]> {
    let mut left = std::collections::BTreeMap::<u64, &[u8]>::new();
    for (off, bytes) in writes.rev() {
        let end = off + bytes.len() as u64;
        let mut at = off;
        while at < end {
            // Skip what a later write covers, then take up to the next such range.
            if let Some((&o, b)) = left.range(..=at).next_back().filter(|(&o, b)| o + b.len() as u64 > at) {
                at = o + b.len() as u64;
                continue;
            }
            let stop = left.range(at..).next().map_or(end, |(&o, _)| o.min(end));
            left.insert(at, &bytes[(at - off) as usize..(stop - off) as usize]);
            at = stop;
        }
    }
    left
}

const UNDO_MAGIC: &[u8] = b"NTFSW-UNDO-1\n";

/// Undo file: magic, the volume serial (16 hex digits), the write count (u64
/// LE), then each planned write in order: offset (u64 LE), length (u32 LE),
/// the bytes it replaces, the bytes it leaves.
fn save_undo(file: &str, serial: &str, writes: &[&fs_ntfs::repair_plan::PlannedWrite]) -> BoxResult<()> {
    let path = std::path::Path::new(file);
    let mut f = crate::invoker::as_invoker(path, || std::fs::OpenOptions::new().write(true).create_new(true).open(path))?
        .map_err(|e| format!("undo file {file}: {e} (it must not exist yet); nothing written"))?;
    let mut buf = Vec::new();
    buf.extend_from_slice(UNDO_MAGIC);
    buf.extend_from_slice(serial.to_ascii_uppercase().as_bytes());
    buf.extend_from_slice(&(writes.len() as u64).to_le_bytes());
    for w in writes {
        buf.extend_from_slice(&w.offset.to_le_bytes());
        buf.extend_from_slice(&(w.before.len() as u32).to_le_bytes());
        buf.extend_from_slice(&w.before);
        buf.extend_from_slice(&w.after);
    }
    f.write_all(&buf)?;
    f.sync_all()?;
    Ok(())
}

/// `undo-replay`: put back what a replay-log overwrote. Refused unless every
/// range still holds what the replay left there (so nothing written since is
/// clobbered) and the serial matches.
pub fn undo_replay(dev: &str, serial: &str, file: &str) -> BoxResult<()> {
    let data = crate::invoker::as_invoker(std::path::Path::new(file), || std::fs::read(file))??;
    let bad = || -> Box<dyn std::error::Error> { format!("{file} is not an ntfs-ai undo file").into() };
    let mut p = data.strip_prefix(UNDO_MAGIC).ok_or_else(bad)?;
    let mut take = |n: usize| -> BoxResult<&[u8]> {
        if p.len() < n { return Err(bad()); }
        let (a, b) = p.split_at(n);
        p = b;
        Ok(a)
    };
    let s = String::from_utf8_lossy(take(16)?).to_string();
    if !s.eq_ignore_ascii_case(serial) {
        return Err(format!("{file} was saved from volume {s}, not this one ({serial}); nothing written").into());
    }
    let n = u64::from_le_bytes(take(8)?.try_into()?);
    let mut writes = Vec::new();
    for _ in 0..n {
        let off = u64::from_le_bytes(take(8)?.try_into()?);
        let len = u32::from_le_bytes(take(4)?.try_into()?) as usize;
        off.checked_add(len as u64).ok_or_else(bad)?;
        let before = take(len)?.to_vec();
        let after = take(len)?.to_vec();
        writes.push((off, before, after));
    }
    let path = std::path::Path::new(dev);
    let _pin = pin(dev, Some(serial))?;
    let mut io = fs_ntfs::block_io::PathIo::open_rw(path)?;
    put_back(&mut io, &writes, || probe_device_flush(dev))?;
    out!("restored {} writes; the volume is as it was before the replay", writes.len());
    Ok(())
}

/// The writes of [`undo_replay`], inside a write session: a volume that was
/// clean is marked dirty before the first one, and the mark goes with the last,
/// so an undo cut off part way leaves the volume asking Windows for a full
/// check. A volume already marked (a replay leaves that alone) stays marked.
/// `$Volume`'s record and its mirror copy hold the mark, so they are put back
/// last, and everything ends byte for byte as it was before the replay.
fn put_back<T: BlockIo>(io: &mut T, writes: &[(u64, Vec<u8>, Vec<u8>)], probe: impl FnOnce() -> BoxResult<()>) -> BoxResult<()> {
    for (off, want) in left_by(writes.iter().map(|(off, _, after)| (*off, &after[..]))) {
        let mut got = vec![0u8; want.len()];
        io.read_exact_at(off, &mut got)?;
        if got != want {
            return Err(format!("offset {off} changed since the replay; nothing written").into());
        }
    }
    probe()?;
    // Where $Volume's record is: in $MFTMirr first, then in $MFT.
    let params = fs_ntfs::mft_io::read_boot_params_io(io)?;
    let size = params.file_record_size;
    let mut held = Vec::new();
    if let Ok((mirror, len)) = nonresident_contiguous_disk_range(io, 1, fs_ntfs::attr_io::AttrType::Data, None) {
        if len >= 4 * size {
            held.push(mirror + VOLUME_RECORD * size);
        }
    }
    held.push(fs_ntfs::mft_io::mft_record_offset_io(io, &params, VOLUME_RECORD)?);
    let mut last = Vec::new();
    for at in held {
        let mut bytes = vec![0u8; size as usize];
        io.read_exact_at(at, &mut bytes)?;
        // Newest first, so the oldest bytes win: the ones from before the replay.
        for (off, before, _) in writes.iter().rev() {
            copy_shared(&mut bytes, at, before, *off);
        }
        last.push((at, bytes));
    }
    if !fs_ntfs::fsck::is_dirty_io(io)? {
        fs_ntfs::fsck::begin_write_session_io(io)?;
    }
    let mut write = || -> Result<(), String> {
        let mut marked = Vec::new();
        for (at, bytes) in &last {
            let mut now = vec![0u8; bytes.len()];
            io.read_exact_at(*at, &mut now)?;
            marked.push((*at, now));
        }
        for (off, before, _) in writes.iter().rev() {
            let mut bytes = before.clone();
            for (at, now) in &marked {
                copy_shared(&mut bytes, *off, now, *at);
            }
            io.write_all_at(*off, &bytes)?;
        }
        io.sync()?;
        for (at, bytes) in &last {
            io.write_all_at(*at, bytes)?;
            io.sync()?;
        }
        Ok(())
    };
    write().map_err(|e| format!("{e}; the undo stopped part way and the volume is marked for a full check: run chkdsk on Windows before writing to it again"))?;
    if !fs_ntfs::fsck::is_dirty_io(io)? {
        // The mark is off the disk already; this forgets it in this process.
        let _ = fs_ntfs::fsck::end_write_session_io(io);
    }
    Ok(())
}

/// `$Volume`'s MFT record number.
const VOLUME_RECORD: u64 = 3;

/// Copy the bytes `from` (at disk offset `from_at`) shares with `to` into it.
fn copy_shared(to: &mut [u8], to_at: u64, from: &[u8], from_at: u64) {
    let start = to_at.max(from_at);
    let end = (to_at + to.len() as u64).min(from_at + from.len() as u64);
    if start < end {
        to[(start - to_at) as usize..(end - to_at) as usize]
            .copy_from_slice(&from[(start - from_at) as usize..(end - from_at) as usize]);
    }
}

/// Unix seconds as "YYYY-MM-DD HH:MM" in UTC (civil-from-days, no time zone data).
pub(crate) fn utc_minute(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", rem / 3600, rem % 3600 / 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `put`, its dry run and `get` touch the local files as the user.
    #[test]
    fn root_copies_to_and_from_the_home_folder_as_the_user() {
        let root = crate::invoker::sys::PretendRoot::new("copy");
        let img = root.0.with_extension("img");
        let vol = img.to_str().unwrap();
        File::create(&img).unwrap().set_len(16 << 20).unwrap();
        crate::extras_write::format(vol, &[], false, false, None).unwrap();
        let fs = Filesystem::mount_rw(vol).unwrap();
        let (a, b) = (root.0.join("a"), root.0.join("b"));
        let data: Vec<u8> = (0..300_000u32).map(|i| (i / 7) as u8).collect();
        root.open(|| std::fs::write(&a, &data)).unwrap();
        let s = |p: &std::path::Path| p.to_str().unwrap().to_string();
        MIN_FREE_PCT.store(0, std::sync::atomic::Ordering::Relaxed);
        dry_run("put", vol, &[s(&a), "/a".into()]).unwrap();
        exec(&fs, "put", vol, &[s(&a), "/a".into()], false).unwrap();
        assert!(root.calls().len() > 6, "the local file was not read as the user");
        exec(&fs, "get", vol, &["/a".into(), s(&b)], false).unwrap();
        assert_eq!(root.open(|| std::fs::read(&b)).unwrap(), data);
        // An existing file is not replaced, and a link is not followed.
        root.open(|| std::os::unix::fs::symlink("nothing-there", root.0.join("link"))).unwrap();
        for p in [&b, &root.0.join("link")] {
            assert!(exec(&fs, "get", vol, &["/a".into(), s(p)], false).is_err());
        }
        std::fs::remove_file(&img).unwrap();
    }

    /// The name of a volume passes to another one: refused before and during a
    /// session, and nothing is written to the other.
    #[test]
    fn a_session_stays_on_the_volume_it_started_on() {
        let _one = ONE_SESSION.lock().unwrap_or_else(|p| p.into_inner());
        let dir = std::env::temp_dir().join(format!("ntfs-ai-pin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str| {
            let p = dir.join(name);
            File::create(&p).unwrap().set_len(16 << 20).unwrap();
            crate::extras_write::format(p.to_str().unwrap(), &[], false, false, None).unwrap();
            p
        };
        let (a, b) = (make("a.img"), make("b.img"));
        let (dev, other) = (a.to_str().unwrap(), std::fs::read(&b).unwrap());
        let serial = crate::boot_serial(dev).unwrap();
        let wrong = crate::boot_serial(b.to_str().unwrap()).unwrap();
        let e = begin_write_session(dev, Some(&wrong)).err().unwrap();
        assert_eq!(crate::ux::error_code(e.as_ref()), "serial_mismatch");

        let pin = begin_write_session(dev, Some(&serial)).unwrap();
        let fs = Filesystem::mount_rw(dev).unwrap();
        fs.mkdir("/", "before").unwrap();
        assert!(!pin.failed());
        std::fs::rename(&b, &a).unwrap();
        for cmd in [["mkdir", "/x"], ["rm", "/before"]] {
            assert!(exec(&fs, cmd[0], dev, &[cmd[1].into()], false).is_err());
        }
        let e = fs.mkdir("/", "x").unwrap_err().to_string();
        assert!(e.contains("it is now another drive") && pin.failed(), "{e}");
        assert!(end_write_session(dev, true).is_err() && end_write_session(dev, false).is_err());
        assert_eq!(std::fs::read(&a).unwrap(), other);
        // Let go, the name is free again.
        drop(pin);
        drop(begin_write_session(dev, Some(&wrong)).unwrap());
        end_write_session(dev, true).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A disk in memory that stops taking writes after `left` of them.
    struct Cut(Vec<u8>, usize);

    impl BlockIo for Cut {
        fn read_exact_at(&mut self, at: u64, buf: &mut [u8]) -> Result<(), String> {
            let from = self.0.get(at as usize..at as usize + buf.len()).ok_or("past the end")?;
            buf.copy_from_slice(from);
            Ok(())
        }
        fn write_all_at(&mut self, at: u64, buf: &[u8]) -> Result<(), String> {
            self.1 = self.1.checked_sub(1).ok_or("pulled")?;
            self.0[at as usize..at as usize + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
    }

    /// An undo cut off at any write leaves the volume marked for a full check,
    /// and a whole one leaves every byte as it was before the replay. The
    /// writes overlap, and some cover the record that holds the mark.
    #[test]
    fn an_undo_cut_off_part_way_stays_marked() {
        let _one = ONE_SESSION.lock().unwrap_or_else(|p| p.into_inner());
        let file = std::env::temp_dir().join(format!("ntfs-ai-undo-{}.img", std::process::id()));
        let dev = file.to_str().unwrap();
        File::create(&file).unwrap().set_len(16 << 20).unwrap();
        crate::extras_write::format(dev, &[], false, false, None).unwrap();
        let after = std::fs::read(&file).unwrap();
        let mut io = Cut(after.clone(), 0);
        let params = fs_ntfs::mft_io::read_boot_params_io(&mut io).unwrap();
        let record = |io: &mut Cut, n| fs_ntfs::mft_io::mft_record_offset_io(io, &params, n).unwrap();
        let (volume, root) = (record(&mut io, VOLUME_RECORD), record(&mut io, 5));
        let free = 12 << 20;
        // The bytes before the replay, then its writes: a cluster, one record in
        // it, bytes across the end of the cluster, and $Volume's record.
        let mut before = after.clone();
        before[free..free + 5000].fill(0xAB);
        before[volume as usize + 900] ^= 0xFF;
        before[root as usize + 900] ^= 0xFF;
        let (mut now, mut writes) = (before.clone(), Vec::new());
        let mut write = |at: usize, bytes: &[u8]| {
            let old = now[at..at + bytes.len()].to_vec();
            now[at..at + bytes.len()].copy_from_slice(bytes);
            writes.push((at as u64, old, bytes.to_vec()));
        };
        write(volume as usize, &after[volume as usize..][..1024]);
        write(root as usize, &after[root as usize..][..1024]);
        write(free, &[7; 4096]);
        write(free + 1024, &[9; 1024]); // gone again under the last write
        write(free + 4000, &after[free + 4000..][..1000]);
        write(free, &after[free..][..4096]);
        assert!(now == after);

        // A mark that was there before the replay is kept, and nothing refused.
        let mut dirty = Cut(after.clone(), usize::MAX);
        fs_ntfs::fsck::set_dirty_io(&mut dirty).unwrap();
        for (disk, was_dirty) in [(after.clone(), false), (dirty.0, true)] {
            let mut want = disk.clone();
            let mut writes = writes.clone();
            if was_dirty {
                writes.remove(0);
            }
            for (at, old, _) in writes.iter().rev() {
                want[*at as usize..*at as usize + old.len()].copy_from_slice(old);
            }
            for cut in 0.. {
                let mut io = Cut(disk.clone(), cut);
                let done = put_back(&mut io, &writes, || Ok(()));
                if done.is_ok() {
                    assert!(io.0 == want, "the undo did not put every byte back");
                    assert_eq!(fs_ntfs::fsck::is_dirty_io(&mut io).unwrap(), was_dirty);
                    break;
                }
                let marked = fs_ntfs::fsck::is_dirty_io(&mut io).unwrap();
                assert!(marked || io.0 == disk, "cut after {cut} writes: {:?}", done.err());
            }
        }
        // Bytes the replay did not leave: refused, and nothing written.
        let mut io = Cut(after.clone(), usize::MAX);
        io.0[free + 4500] ^= 1;
        let held = io.0.clone();
        let e = put_back(&mut io, &writes, || Ok(())).unwrap_err().to_string();
        assert!(e.contains("changed since the replay; nothing written") && io.0 == held, "{e}");
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn root_saves_and_reads_a_replay_undo_file_as_the_user() {
        let root = crate::invoker::sys::PretendRoot::new("replay");
        let file = root.0.join("x.undo");
        let f = file.to_str().unwrap();
        save_undo(f, "00000000000000ab", &[]).unwrap();
        assert!(root.open(|| std::fs::read(&file)).unwrap().starts_with(UNDO_MAGIC));
        assert!(save_undo(f, "00000000000000ab", &[]).unwrap_err().to_string().contains("it must not exist yet"));
        // A link is not followed, even to a place that is free.
        root.open(|| std::os::unix::fs::symlink("nothing-there", root.0.join("link"))).unwrap();
        assert!(save_undo(root.0.join("link").to_str().unwrap(), "00000000000000ab", &[]).is_err());
        // Read far enough to see whose it is.
        assert!(undo_replay("no.img", "CD", f).unwrap_err().to_string().contains("was saved from volume 00000000000000AB"));
    }
}
