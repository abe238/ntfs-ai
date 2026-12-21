//! Write commands beyond put/mkdir/rm/mv: fix-permissions, label, attrib, touch, ln, stream
//! and format. Each is a thin wrapper over an engine function.
//!
//! main.rs makes the same safety checks for these as for put (mount, device
//! identity and serial, protected list, Windows state, the one-writer lock)
//! before anything here runs, and every change is made inside a write
//! session, as `rust_engine::run` does. `format` is the exception: there is
//! no volume yet, so it makes its own checks (see [`format`]).

use crate::invoker::as_invoker;
use crate::rust_engine::{begin_write_session, end_write_session, probe_device_flush, split};
use fs_ntfs::block_io::{BlockIo, PathIo};
use fs_ntfs::facade::Filesystem;
use fs_ntfs::write::{self, file_attr, FileAttributesChange, FileTimes};
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

/// The commands this module runs, `format` included.
pub fn handles(cmd: &str) -> bool {
    matches!(cmd, "fix-permissions" | "label" | "attrib" | "touch" | "ln" | "stream" | "format")
}

/// Whether `cmd` (other than `format`) changes the volume. `attrib` with no
/// flags only prints the attributes.
pub fn writes(cmd: &str, rest: &[String]) -> bool {
    match cmd {
        "fix-permissions" | "label" | "touch" | "ln" => true,
        // `stream get` (a read) keeps "get" in args[1]; put/rm were moved after the volume.
        "stream" => rest.first().is_some_and(|a| a == "put" || a == "rm"),
        "attrib" => rest.len() > 1,
        _ => false,
    }
}

/// Put the volume in second place, where main.rs looks for it:
/// `ln -s <vol> ..` becomes `ln <vol> -s ..`, `stream put <vol> ..` becomes
/// `stream <vol> put ..`, and `format`'s options move after its target.
pub fn normalize(args: &mut Vec<String>) {
    match args.first().map(String::as_str) {
        Some("ln") if args.len() > 2 && args[1] == "-s" => args.swap(1, 2),
        Some("stream") if args.len() > 2 && matches!(args[1].as_str(), "put" | "rm") => args.swap(1, 2),
        Some("format") => {
            let (mut pos, mut opts) = (Vec::new(), Vec::new());
            let mut it = args.drain(1..);
            while let Some(a) = it.next() {
                if matches!(a.as_str(), "--label" | "--cluster" | "--erase") {
                    opts.push(a);
                    opts.extend(it.next());
                } else if a == "--force" {
                    opts.push(a);
                } else {
                    pos.push(a);
                }
            }
            drop(it);
            args.extend(pos);
            args.extend(opts);
        }
        _ => {}
    }
}

/// One parsed command, its NTFS paths and names in composed form (NFC).
pub(crate) enum Op {
    FixPermissions,
    Label(String),
    ShowAttrib(String),
    Attrib { path: String, add: u32, remove: u32 },
    Touch { path: String, mtime: Option<u64>, created: Option<u64> },
    Link { existing: String, new: String },
    Symlink { target: String, new: String },
    StreamPut { path: String, name: String, local: String },
    StreamRm { path: String, name: String },
}

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

fn arity(cmd: &str, args: &[String], n: usize, shape: &str) -> BoxResult<()> {
    if args.len() != n {
        return Err(format!("usage: ntfs-ai {cmd} <volume> {shape}; see --help").into());
    }
    Ok(())
}

/// Unix seconds as an NTFS time (100 ns intervals since 1601).
fn nt_time(flag: &str, v: &str) -> BoxResult<u64> {
    let secs: i64 = v.parse().map_err(|_| format!("{flag} takes whole Unix seconds, not {v}"))?;
    secs.checked_add(11_644_473_600)
        .and_then(|s| u64::try_from(s).ok())
        .and_then(|s| s.checked_mul(10_000_000))
        .ok_or_else(|| format!("{flag} {v}: out of the range NTFS can hold").into())
}

pub(crate) fn parse(cmd: &str, rest: &[String]) -> BoxResult<Op> {
    match cmd {
        "fix-permissions" => {
            arity(cmd, rest, 0, "")?;
            Ok(Op::FixPermissions)
        }
        "label" => {
            arity(cmd, rest, 1, "<new-label>")?;
            let label = nfc(&rest[0]);
            let units = label.encode_utf16().count();
            if units > write::VOLUME_LABEL_MAX_UTF16 {
                return Err(format!("the label is {units} UTF-16 units long; NTFS holds {}", write::VOLUME_LABEL_MAX_UTF16).into());
            }
            Ok(Op::Label(label))
        }
        "attrib" => {
            if rest.is_empty() {
                return Err("usage: ntfs-ai attrib <volume> <path> [+h|-h] [+r|-r] [+s|-s]; see --help".into());
            }
            let path = nfc(&rest[0]);
            if rest.len() == 1 {
                return Ok(Op::ShowAttrib(path));
            }
            let (mut add, mut remove) = (0u32, 0u32);
            for f in &rest[1..] {
                let bit = match f.get(1..) {
                    Some("h") => file_attr::HIDDEN,
                    Some("r") => file_attr::READONLY,
                    Some("s") => file_attr::SYSTEM,
                    _ => 0,
                };
                match f.chars().next() {
                    Some('+') if bit != 0 => add |= bit,
                    Some('-') if bit != 0 => remove |= bit,
                    _ => return Err(format!("attrib: {f} is not one of +h -h +r -r +s -s").into()),
                }
            }
            if add & remove != 0 {
                return Err("attrib: a flag is both set and cleared".into());
            }
            Ok(Op::Attrib { path, add, remove })
        }
        "touch" => {
            let (mut path, mut mtime, mut created) = (None, None, None);
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    // --created is a shorter spelling of --ctime-created
                    "--mtime" | "--ctime-created" | "--created" => {
                        let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
                        let t = Some(nt_time(a, v)?);
                        if a == "--mtime" { mtime = t } else { created = t }
                    }
                    _ if path.is_none() => path = Some(nfc(a)),
                    _ => return Err(format!("touch: unexpected argument {a}").into()),
                }
            }
            let path = path.ok_or("usage: ntfs-ai touch <volume> <path> --mtime <unix-seconds> [--ctime-created <unix-seconds>]")?;
            if mtime.is_none() && created.is_none() {
                return Err("touch needs --mtime and/or --ctime-created".into());
            }
            Ok(Op::Touch { path, mtime, created })
        }
        "ln" if rest.first().map(String::as_str) == Some("-s") => {
            arity("ln -s", &rest[1..], 2, "<target> <new>")?;
            Ok(Op::Symlink { target: nfc(&rest[1]), new: nfc(&rest[2]) })
        }
        "ln" => {
            arity(cmd, rest, 2, "<existing> <new>")?;
            Ok(Op::Link { existing: nfc(&rest[0]), new: nfc(&rest[1]) })
        }
        "stream" => match rest.first().map(String::as_str) {
            Some("put") => {
                arity("stream put", &rest[1..], 3, "<path> <stream-name> <local-file>")?;
                Ok(Op::StreamPut { path: nfc(&rest[1]), name: nfc(&rest[2]), local: rest[3].clone() })
            }
            Some("rm") => {
                arity("stream rm", &rest[1..], 2, "<path> <stream-name>")?;
                Ok(Op::StreamRm { path: nfc(&rest[1]), name: nfc(&rest[2]) })
            }
            _ => Err("usage: ntfs-ai stream put|rm <volume> ...; see --help".into()),
        },
        _ => unreachable!(),
    }
}

/// "No such file or directory" for a missing name, as rust_engine::run says it.
pub(crate) fn no_such(e: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
    let m = e.to_string();
    if m.contains("not found") && !m.contains("No such file") {
        format!("{m}: No such file or directory").into()
    } else {
        e
    }
}

/// Run `label`, `attrib`, `touch`, `ln` or `stream` on `dev`.
pub fn run(cmd: &str, dev: &str, rest: &[String], dry_run: bool) -> BoxResult<()> {
    let op = parse(cmd, rest)?;
    if let Op::ShowAttrib(path) = &op {
        let fs = Filesystem::mount(dev)?;
        return show_attributes(&fs, path).map_err(no_such);
    }
    if dry_run {
        return dry(dev, &op).map_err(no_such);
    }
    // The same write session rust_engine::run opens: the volume is marked
    // dirty before the first write and cleared only after a clean finish.
    let _pin = begin_write_session(dev, None)?;
    let result = Filesystem::mount_rw(dev).map_err(Into::into).and_then(|fs| apply(&fs, dev, &op)).map_err(no_such);
    if let Err(e) = end_write_session(dev, result.is_ok()) {
        if result.is_ok() {
            return Err(e);
        }
        eprintln!("ntfs-ai: {e}");
    }
    result
}

fn attribute_names(a: u32) -> String {
    let names: Vec<&str> = [
        (file_attr::READONLY, "read-only"),
        (file_attr::HIDDEN, "hidden"),
        (file_attr::SYSTEM, "system"),
        (file_attr::ARCHIVE, "archive"),
    ]
    .iter()
    .filter(|(bit, _)| a & bit != 0)
    .map(|(_, n)| *n)
    .collect();
    if names.is_empty() { "none".into() } else { names.join(" ") }
}

fn show_attributes(fs: &Filesystem, path: &str) -> BoxResult<()> {
    let a = fs.stat(path)?.attributes;
    out!("{path}: {} (0x{a:x})", attribute_names(a));
    Ok(())
}

/// Refuse `new` if it exists or its parent is not a directory.
fn absent(fs: &Filesystem, new: &str) -> BoxResult<(String, String)> {
    let (parent, base) = split(new)?;
    if fs.stat(new).is_ok() {
        return Err(format!("{new}: File exists").into());
    }
    if fs.stat(parent)?.file_type != fs_ntfs::facade::FileType::Directory {
        return Err(format!("{parent}: not a directory").into());
    }
    Ok((parent.to_string(), base.to_string()))
}

fn dry(dev: &str, op: &Op) -> BoxResult<()> {
    let fs = Filesystem::mount(dev)?;
    match op {
        Op::FixPermissions => {
            let locked = crate::winready::scan(dev)?.locked;
            for p in &locked {
                out!("would give {p} the usual permissions");
            }
            out!("{} files and folders have permissions to change", locked.len());
        }
        Op::Label(l) => out!("would set the label to \"{l}\" (now \"{}\")", fs.volume_info()?.volume_name),
        Op::Attrib { path, add, remove } => {
            let a = fs.stat(path)?.attributes;
            out!("would change {path} from {} to {}", attribute_names(a), attribute_names((a | add) & !remove));
        }
        Op::Touch { path, .. } => {
            fs.stat(path)?;
            out!("would set the times of {path}");
        }
        Op::Link { existing, new } => {
            fs.stat(existing)?;
            absent(&fs, new)?;
            out!("would link {new} to {existing}");
        }
        Op::Symlink { target, new } => {
            absent(&fs, new)?;
            out!("would create symlink {new} -> {target}");
        }
        Op::StreamPut { path, name, local } => {
            fs.stat(path)?;
            let len = as_invoker(Path::new(local), || std::fs::metadata(local))?.map_err(|e| format!("{local}: {e}"))?.len();
            out!("would write {local} ({len} bytes) to stream {path}:{name}");
        }
        Op::StreamRm { path, name } => {
            if stored_stream_name(dev, path, name)?.is_none() {
                return Err(format!("{path}:{name}: no such stream").into());
            }
            out!("would remove stream {path}:{name}");
        }
        Op::ShowAttrib(_) => unreachable!(),
    }
    Ok(())
}

/// The name a stream is stored under, matched as the engine matches it
/// (ignoring case), if `path` has it.
pub(crate) fn stored_stream_name(dev: &str, path: &str, name: &str) -> BoxResult<Option<String>> {
    let names = write::list_named_streams(Path::new(dev), path)?;
    Ok(names.into_iter().find(|n| n == name || n.to_lowercase() == name.to_lowercase()))
}

/// Make the change `op` names on a volume already mounted read-write, inside
/// a write session. `batch` runs many of these on one mount.
pub(crate) fn apply(fs: &Filesystem, dev: &str, op: &Op) -> BoxResult<()> {
    let vol = Path::new(dev);
    match op {
        Op::FixPermissions => {
            let fixed = fs_ntfs::secure::replace_system_security_ids(vol, &crate::winready::scan(dev)?.locked)?;
            let after = crate::winready::scan(dev)?;
            if after.unreadable > 0 {
                return Err(format!("{fixed} files and folders changed, but {} could not be read, so some may still have the old permissions (run ntfs-ai check)", after.unreadable).into());
            }
            let left = after.locked.len();
            if left > 0 {
                return Err(format!("{fixed} files and folders changed, but {left} still have the old permissions").into());
            }
            out!("{fixed} files and folders now have the usual permissions");
        }
        Op::Label(l) => {
            write::set_volume_label(vol, l)?;
            let now = fs.volume_info()?.volume_name;
            if &now != l {
                return Err(format!("the label reads back as \"{now}\", not \"{l}\"").into());
            }
            out!("label set to \"{l}\"");
        }
        Op::Attrib { path, add, remove } => {
            fs.stat(path)?;
            write::set_file_attributes(vol, path, FileAttributesChange { add: *add, remove: *remove })?;
            show_attributes(fs, path)?;
        }
        Op::Touch { path, mtime, created } => {
            fs.stat(path)?;
            write::set_times(vol, path, FileTimes { modification: *mtime, creation: *created, ..Default::default() })?;
            let st = fs.stat(path)?;
            out!("{path}: modified {} created {} (Unix seconds)", st.mtime_sec, st.crtime_sec);
        }
        Op::Link { existing, new } => {
            fs.stat(existing)?;
            let (parent, base) = absent(fs, new)?;
            fs.link(existing, &parent, &base)?;
            out!("linked {new} to {existing} ({} names)", fs.stat(existing)?.link_count);
        }
        Op::Symlink { target, new } => {
            let (parent, base) = absent(fs, new)?;
            fs.create_symlink(&parent, &base, target, false)?;
            out!("created symlink {new} -> {target}");
        }
        Op::StreamPut { path, name, local } => {
            fs.stat(path)?;
            // The engine takes a stream's whole contents at once, so the
            // file is read into memory: fine for the small streams Windows
            // keeps (Zone.Identifier, thumbnails), a ceiling for huge ones.
            let data = as_invoker(Path::new(local), || std::fs::read(local))?.map_err(|e| format!("{local}: {e}"))?;
            fs.write_named_stream(path, name, &data)?;
            let stored = stored_stream_name(dev, path, name)?.ok_or_else(|| format!("{path}:{name}: not found after the write"))?;
            let mut io = PathIo::open_ro(vol)?;
            let rec = fs_ntfs::read::resolve_path(&mut io, path)?;
            let back = fs_ntfs::read::read_attribute_value(&mut io, rec, fs_ntfs::attr_io::AttrType::Data, Some(&stored))?;
            if back != data {
                return Err(format!("VERIFY FAILED: stream {path}:{name} differs from {local}").into());
            }
            out!("wrote and verified {} bytes to stream {path}:{name}", data.len());
        }
        Op::StreamRm { path, name } => {
            fs.delete_named_stream(path, name)?;
            out!("removed stream {path}:{name}");
        }
        Op::ShowAttrib(_) => unreachable!(),
    }
    Ok(())
}

/// The cluster size used when `--cluster` is not given, as the engine's own
/// formatter defaults.
const DEFAULT_CLUSTER: u32 = 4096;
/// MFT record size: the engine's formatter default. Its help says 1024 cannot
/// hold the populated root metadata.
const MFT_RECORD: u32 = 4096;

/// `format <image-or-device> [--label L] [--cluster N] [--erase <device>] [--force]`.
///
/// There is no volume to identify yet, so this does not use main.rs's
/// write gate or a write session: a device must be unmounted and needs `--allow-device` and `--erase` naming the
/// same device path again (no `--expect-serial`); an image must already
/// exist at its size and is refused if it holds an NTFS volume, unless
/// `--force`. A device on the protected list is refused. Every refusal is
/// made before the target is opened for writing.
pub fn format(dev: &str, rest: &[String], dry_run: bool, allow_device: bool, expect_serial: Option<&str>) -> BoxResult<()> {
    let (mut label, mut cluster, mut erase, mut force) = (None, None, None, false);
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--label" | "--cluster" | "--erase" => {
                let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
                match a.as_str() {
                    "--label" => label = Some(nfc(v)),
                    "--cluster" => cluster = Some(v.parse::<u32>().map_err(|_| format!("--cluster takes a size in bytes, not {v}"))?),
                    _ => erase = Some(v.clone()),
                }
            }
            "--force" => force = true,
            _ => return Err(format!("format: unexpected argument {a}; see --help").into()),
        }
    }
    if expect_serial.is_some() {
        return Err("format does not take --expect-serial (there is no volume to match yet); name the device again with --erase".into());
    }
    let is_device = dev.starts_with("/dev/") || {
        use std::os::unix::fs::FileTypeExt;
        std::fs::metadata(dev).is_ok_and(|m| m.file_type().is_block_device() || m.file_type().is_char_device())
    };
    if is_device && !dev.starts_with("/dev/") {
        return Err(format!("{dev} is a device; give its /dev path").into());
    }
    if is_device && !dry_run {
        if !allow_device {
            return Err("formatting a device needs --allow-device (try --dry-run first)".into());
        }
        if erase.as_deref() != Some(dev) {
            return Err(format!("formatting {dev} erases everything on it; confirm with --erase {dev}").into());
        }
    }
    if !is_device && erase.is_some() {
        return Err("--erase is for devices; an image needs --force only if it holds a volume".into());
    }
    if is_device {
        if let Some(mp) = crate::mounted_at(dev)? {
            return Err(format!("{dev} is mounted at {mp}; unmount it first (diskutil unmount)").into());
        }
    }
    let meta = std::fs::metadata(dev).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound if !is_device => format!("{dev}: {e}; create it first at the size you want (truncate -s 64M {dev})"),
        _ => format!("{dev}: {e}"),
    })?;
    if !is_device && !meta.is_file() {
        return Err(format!("{dev}: not a regular file or a device").into());
    }
    let changed = || -> Box<dyn std::error::Error> { Box::new(crate::ux::Coded { code: "serial_mismatch", message: format!("{dev} changed to another drive; nothing done") }) };
    // What is on the target now, or why it must not be erased.
    let look = || -> BoxResult<(Option<String>, u64)> {
        let holds_ntfs = crate::ntfs_serial(dev)?;
        if is_device {
            // A device holding NTFS is matched on its label and serial, and one
            // whose label cannot be read is refused rather than let through. A
            // device without NTFS can match only a volume UUID entry (macOS).
            let id = match &holds_ntfs {
                Some(serial) => {
                    let label = crate::rust_engine::label(dev)
                        .map_err(|e| format!("{dev}: holds NTFS (serial {serial}) but its label cannot be read ({e}); refusing to format it"))?;
                    crate::Identity { label, serial: serial.clone(), uuid: None }
                }
                None => crate::Identity::default(),
            };
            crate::check_protected(dev, &id, true)?;
        } else if let (Some(serial), false) = (&holds_ntfs, force) {
            let l = crate::rust_engine::label(dev).unwrap_or_default();
            return Err(format!("{dev} already holds an NTFS volume (label \"{l}\", serial {serial}); pass --force to erase it").into());
        }
        let size = PathIo::open_ro(Path::new(dev))?.size();
        // Last: going through the list takes time.
        if crate::ntfs_serial(dev)? != holds_ntfs {
            return Err(changed());
        }
        Ok((holds_ntfs, size))
    };
    let target = look()?;
    let size = target.1;
    let plan = fs_ntfs::mkfs::plan_format(size, cluster.unwrap_or(DEFAULT_CLUSTER), MFT_RECORD, label.as_deref(), None)
        .map_err(|e| format!("cannot format {dev}: {e}"))?;
    let what = format!(
        "{} bytes, cluster {}, label \"{}\", serial {:016X}",
        plan.clusters * u64::from(plan.cluster_size), plan.cluster_size, plan.label, plan.serial
    );
    if dry_run {
        out!("would format {dev}: {what}");
        return Ok(());
    }
    let _owner = crate::own_volume(dev, "format")?;
    // Again, now that no other ntfs-ai can be at it: the name can have passed to another drive.
    if look()? != target {
        return Err(changed());
    }
    probe_device_flush(dev)?;
    let mut io = PathIo::open_rw(Path::new(dev))?;
    // Once more through what is written to: from here on the name does not matter.
    let mut boot = [0u8; 4096];
    io.read_exact_at(0, &mut boot)?;
    if (crate::serial_in(&boot), io.size()) != target {
        return Err(changed());
    }
    fs_ntfs::mkfs::format_with_plan(&mut io, &plan)?;
    io.sync()?;
    drop(io);
    // Read the new volume back: the engine's own check, then the label and serial.
    let mut ro = PathIo::open_ro(Path::new(dev))?;
    let report = fs_ntfs::fsck::check_io(&mut ro)?;
    if !report.findings.is_empty() {
        return Err(format!("the new volume on {dev} fails its check: {:?}", report.findings).into());
    }
    let vi = Filesystem::mount(dev)?.volume_info()?;
    if vi.volume_name != plan.label || vi.serial_number != plan.serial {
        return Err(format!("the new volume on {dev} reads back with label \"{}\" serial {:016X}", vi.volume_name, vi.serial_number).into());
    }
    out!("formatted {dev}: {what}");
    Ok(())
}
