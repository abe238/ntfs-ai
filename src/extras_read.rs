//! Read-only extras: named streams, extended attributes, owner and
//! permissions, the change journal, and rescue imaging of a failing drive.
//!
//! Thin wrappers over the engine in vendor/rust-fs-ntfs. Nothing here writes
//! to the volume; `rescue` writes only the new image, archive and map files
//! it is asked for.

use crate::invoker::as_invoker;
use fs_ntfs::attr_io::AttrType;
use fs_ntfs::block_io::PathIo;
use fs_ntfs::rescue::{self, ExportOptions, FileSource, ScanOptions, ScanReport};
use fs_ntfs::security_descriptor::{AclState, SecurityDescriptor, Sid};
use fs_ntfs::usn_cursor::{CursorAdmission, UsnCursor};
use fs_ntfs::usn_image::{journal_state_io, read_records_io, JournalReadError, JournalState};
use fs_ntfs::{read, sds, write};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

/// The commands this module runs; main.rs sends them here.
pub fn handles(cmd: &str) -> bool {
    matches!(cmd, "streams" | "stream" | "xattrs" | "owner" | "changes" | "rescue")
}

/// Run one of the commands. `dev` is `args[1]` and `rest` the arguments after
/// it. For `stream get <volume> ...` the volume is `rest[0]`.
pub fn run(cmd: &str, dev: &str, rest: &[String]) -> BoxResult<()> {
    let mut rest = rest.to_vec();
    match cmd {
        "streams" => {
            arity(cmd, &rest, 1)?;
            streams(dev, &nfc(&rest[0]))
        }
        "stream" => {
            if dev != "get" || rest.len() != 4 {
                return Err("usage: stream get <volume> <ntfs-path> <stream-name> <local-file>".into());
            }
            let volume = rest[0].clone();
            check_volume(&volume)?;
            stream_get(&volume, &nfc(&rest[1]), &rest[2], &rest[3])
        }
        "xattrs" => {
            arity(cmd, &rest, 1)?;
            xattrs(dev, &nfc(&rest[0]))
        }
        "owner" => {
            arity(cmd, &rest, 1)?;
            owner(dev, &nfc(&rest[0]))
        }
        "changes" => {
            let since = crate::take_value(&mut rest, "--since")?;
            let limit = crate::take_value(&mut rest, "--limit")?;
            arity(cmd, &rest, 0)?;
            let since = since
                .map(|v| v.parse::<i64>().ok().filter(|n| *n >= 0).ok_or_else(|| format!("--since takes a USN (a whole number from 0), not {v}")))
                .transpose()?;
            let limit = match limit {
                None => 1000,
                Some(v) => v.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| format!("--limit takes a whole number above 0, not {v}"))?,
            };
            changes(dev, since, limit)
        }
        "rescue" => {
            let map = crate::take_value(&mut rest, "--map")?;
            let resume = crate::take_flag(&mut rest, "--resume");
            arity(cmd, &rest, 1)?;
            rescue_drive(dev, &rest[0], map.as_deref(), resume)
        }
        _ => unreachable!(),
    }
}

fn arity(cmd: &str, rest: &[String], n: usize) -> BoxResult<()> {
    if rest.len() != n {
        return Err(format!("{cmd} takes {n} argument(s) after the volume; see --help").into());
    }
    Ok(())
}

fn nfc(s: &str) -> String {
    // NTFS stores composed (NFC) names; macOS may hand us decomposed ones.
    s.nfc().collect()
}

/// The same device checks main.rs makes for the volume in `args[1]`, for a
/// command whose volume comes later (`stream get`).
fn check_volume(dev: &str) -> BoxResult<()> {
    if dev.starts_with("/dev/rdisk") {
        return Err(format!("use the block device {} instead of the raw {dev}", dev.replacen("/dev/rdisk", "/dev/disk", 1)).into());
    }
    if dev.starts_with("/dev/") {
        if let Some(mp) = crate::mounted_at(dev)? {
            return Err(format!("{dev} is mounted at {mp}; unmount it first (diskutil unmount)").into());
        }
    }
    Ok(())
}

/// Engine errors for a missing name read like the rest of ntfs-ai.
fn nf(e: impl std::fmt::Display) -> Box<dyn std::error::Error> {
    let m = e.to_string();
    if m.contains("not found") && !m.contains("No such file") {
        format!("{m}: No such file or directory").into()
    } else {
        m.into()
    }
}

fn open_ro(dev: &str) -> BoxResult<PathIo> {
    Ok(PathIo::open_ro(Path::new(dev))?)
}

// ---------------------------------------------------------------- streams

fn streams(dev: &str, path: &str) -> BoxResult<()> {
    let names = write::list_named_streams(Path::new(dev), path).map_err(nf)?;
    let mut io = open_ro(dev)?;
    let rec = read::resolve_path(&mut io, path).map_err(nf)?;
    if names.is_empty() {
        out!("{path}: no named data streams");
    }
    for name in names {
        let size = read::attribute_allocation_io(&mut io, rec, AttrType::Data, Some(&name))?
            .map(|a| a.data_size)
            .ok_or_else(|| format!("{path}: stream {name} is listed but could not be read"))?;
        if crate::json_mode() {
            crate::emit_entry(format!("{{\"name\":{},\"size\":{size}}}", crate::json_str(&name)));
        } else {
            out!("{name}  {size} bytes");
        }
    }
    Ok(())
}

fn stream_get(dev: &str, path: &str, name: &str, local: &str) -> BoxResult<()> {
    if name.is_empty() {
        return Err("name the stream; the file's main data is copied with `get`".into());
    }
    let mut io = open_ro(dev)?;
    let rec = read::resolve_path(&mut io, path).map_err(nf)?;
    let size = read::attribute_allocation_io(&mut io, rec, AttrType::Data, Some(name))?
        .ok_or_else(|| format!("{path}: no stream named {name}; `streams` lists them"))?
        .data_size;
    let mut file = as_invoker(Path::new(local), || File::options().write(true).create_new(true).open(local))?.map_err(|e| format!("{local}: {e}"))?;
    let copied = (|| -> BoxResult<()> {
        let mut off = 0u64;
        while off < size {
            let chunk = read::read_attribute_range(&mut io, rec, AttrType::Data, Some(name), off, 1 << 20)?;
            if chunk.is_empty() {
                return Err(format!("{path}:{name}: short read at {off} of {size}").into());
            }
            file.write_all(&chunk)?;
            off += chunk.len() as u64;
        }
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = copied {
        drop(file);
        let _ = as_invoker(Path::new(local), || std::fs::remove_file(local)); // a file this command created, cut short
        return Err(e);
    }
    out!("copied {path}:{name} ({size} bytes) to {local}");
    Ok(())
}

// ----------------------------------------------------------------- xattrs

fn xattrs(dev: &str, path: &str) -> BoxResult<()> {
    let eas = write::list_eas(Path::new(dev), path).map_err(nf)?;
    if eas.is_empty() {
        out!("{path}: no extended attributes");
    }
    for ea in eas {
        let name = String::from_utf8_lossy(&ea.name).into_owned();
        if crate::json_mode() {
            crate::emit_entry(format!("{{\"name\":{},\"size\":{},\"flags\":{}}}", crate::json_str(&name), ea.value.len(), ea.flags));
        } else {
            out!("{name}  {} bytes", ea.value.len());
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ owner

fn sid_string(sid: Sid<'_>) -> String {
    let mut s = format!("S-{}-{}", sid.revision(), sid.identifier_authority());
    for sub in sid.subauthorities() {
        s.push_str(&format!("-{sub}"));
    }
    s
}

/// A readable name for the SIDs Windows volumes carry, or None for an
/// account only the owning machine or domain can name.
fn sid_name(sid: Sid<'_>) -> Option<String> {
    let auth = sid.identifier_authority();
    let sub: Vec<u32> = sid.subauthorities().collect();
    let name = match (auth, sub.as_slice()) {
        (1, [0]) => "Everyone".to_string(),
        (3, [0]) => "CREATOR OWNER".to_string(),
        (3, [1]) => "CREATOR GROUP".to_string(),
        (5, [4]) => "NT AUTHORITY\\INTERACTIVE".to_string(),
        (5, [6]) => "NT AUTHORITY\\SERVICE".to_string(),
        (5, [7]) => "NT AUTHORITY\\ANONYMOUS LOGON".to_string(),
        (5, [11]) => "NT AUTHORITY\\Authenticated Users".to_string(),
        (5, [18]) => "NT AUTHORITY\\SYSTEM".to_string(),
        (5, [19]) => "NT AUTHORITY\\LOCAL SERVICE".to_string(),
        (5, [20]) => "NT AUTHORITY\\NETWORK SERVICE".to_string(),
        (5, [32, 544]) => "BUILTIN\\Administrators".to_string(),
        (5, [32, 545]) => "BUILTIN\\Users".to_string(),
        (5, [32, 546]) => "BUILTIN\\Guests".to_string(),
        (5, [32, 547]) => "BUILTIN\\Power Users".to_string(),
        (5, [32, 551]) => "BUILTIN\\Backup Operators".to_string(),
        (5, [80, ..]) => "a Windows service account".to_string(),
        (5, [21, a, b, c, rid]) => {
            let kind = match rid {
                500 => "Administrator",
                501 => "Guest",
                512 => "Domain Admins",
                513 => "Domain Users",
                514 => "Domain Guests",
                r if *r >= 1000 => "user or group",
                _ => "built-in account",
            };
            format!("{kind} (RID {rid}) of machine or domain {a}-{b}-{c}")
        }
        _ => return None,
    };
    Some(name)
}

fn access_text(mask: u32) -> String {
    match mask {
        0x1F01FF => return "Full control".into(),
        0x1301BF => return "Modify".into(),
        0x1200A9 => return "Read and execute".into(),
        0x120089 => return "Read".into(),
        0x100116 => return "Write".into(),
        _ => {}
    }
    const BITS: [(u32, &str); 18] = [
        (0x1, "read data"),
        (0x2, "write data"),
        (0x4, "append"),
        (0x8, "read extended attributes"),
        (0x10, "write extended attributes"),
        (0x20, "execute"),
        (0x40, "delete children"),
        (0x80, "read attributes"),
        (0x100, "write attributes"),
        (0x10000, "delete"),
        (0x20000, "read permissions"),
        (0x40000, "change permissions"),
        (0x80000, "take ownership"),
        (0x100000, "synchronize"),
        (0x1000_0000, "generic all"),
        (0x2000_0000, "generic execute"),
        (0x4000_0000, "generic write"),
        (0x8000_0000, "generic read"),
    ];
    let parts: Vec<&str> = BITS.iter().filter(|(b, _)| mask & b != 0).map(|(_, n)| *n).collect();
    format!("custom: {}", if parts.is_empty() { "nothing".to_string() } else { parts.join(", ") })
}

fn flag_tags(flags: u8) -> Vec<&'static str> {
    [(0x10, "inherited"), (0x1, "object-inherit"), (0x2, "container-inherit"), (0x4, "no-propagate"), (0x8, "inherit-only")]
        .iter()
        .filter(|(b, _)| flags & b != 0)
        .map(|(_, n)| *n)
        .collect()
}

fn owner(dev: &str, path: &str) -> BoxResult<()> {
    let bytes = sds::file_descriptor(Path::new(dev), path).map_err(|e| {
        let m = e.to_string();
        if m.contains("no security id") {
            format!("{path}: the file has no security descriptor stored (Windows treats that as its default permissions)").into()
        } else {
            nf(m)
        }
    })?;
    let sd = SecurityDescriptor::parse(&bytes).map_err(|e| format!("{path}: the stored security descriptor does not decode: {e}"))?;
    let who = |sid: Option<Sid<'_>>| -> (String, Option<String>) {
        match sid {
            Some(s) => (sid_string(s), sid_name(s)),
            None => ("(none)".to_string(), None),
        }
    };
    let (owner_sid, owner_name) = who(sd.owner);
    let (group_sid, group_name) = who(sd.group);
    let label = |sid: &str, name: &Option<String>| match name {
        Some(n) => format!("{sid} ({n})"),
        None => sid.to_string(),
    };
    out!("{path}");
    out!("owner: {}", label(&owner_sid, &owner_name));
    out!("group: {}", label(&group_sid, &group_name));
    let protected = sd.header.control & 0x1000 != 0;
    let (state, state_text) = match sd.dacl_state() {
        AclState::Absent => ("absent", "no permission list: everyone has full access".to_string()),
        AclState::Null => ("null", "empty-offset permission list: everyone has full access".to_string()),
        AclState::Empty(_) => ("empty", "permission list holds no entries: nobody has access".to_string()),
        AclState::NonEmpty(a) => ("present", format!("permissions ({} entries):", a.ace_count())),
    };
    out!("{state_text}");
    let mut aces = Vec::new();
    if let Some(acl) = sd.dacl_state().acl() {
        for ace in acl.aces() {
            let kind = match ace.ace_type {
                0 | 5 | 9 | 11 => "allow",
                1 | 6 | 10 => "deny",
                2 | 13 => "audit",
                _ => "other",
            };
            match ace.fields() {
                Ok(Some(f)) => {
                    let sid = sid_string(f.sid);
                    let name = sid_name(f.sid);
                    let access = access_text(f.mask);
                    let tags = flag_tags(ace.flags);
                    let tag_text = if tags.is_empty() { String::new() } else { format!(" [{}]", tags.join(", ")) };
                    out!("  {kind:<5} {}: {access}{tag_text}", label(&sid, &name));
                    aces.push(format!(
                        "{{\"type\":{},\"sid\":{},\"name\":{},\"mask\":{},\"access\":{},\"flags\":{},\"inherited\":{}}}",
                        crate::json_str(kind),
                        crate::json_str(&sid),
                        opt(&name),
                        f.mask,
                        crate::json_str(&access),
                        ace.flags,
                        ace.flags & 0x10 != 0
                    ));
                }
                _ => {
                    out!("  entry of type {} that ntfs-ai does not decode", ace.ace_type);
                    aces.push(format!("{{\"type\":{},\"ace_type\":{}}}", crate::json_str(kind), ace.ace_type));
                }
            }
        }
    }
    if protected {
        out!("inheritance from the parent folder is blocked");
    }
    crate::emit_entry(format!(
        "{{\"path\":{},\"owner\":{{\"sid\":{},\"name\":{}}},\"group\":{{\"sid\":{},\"name\":{}}},\"dacl\":{},\"inheritance_blocked\":{protected},\"aces\":[{}]}}",
        crate::json_str(path),
        crate::json_str(&owner_sid),
        opt(&owner_name),
        crate::json_str(&group_sid),
        opt(&group_name),
        crate::json_str(state),
        aces.join(",")
    ));
    Ok(())
}

fn opt(s: &Option<String>) -> String {
    s.as_deref().map(crate::json_str).unwrap_or_else(|| "null".into())
}

// ---------------------------------------------------------------- changes

const REASONS: [(u32, &str); 22] = [
    (0x1, "DATA_OVERWRITE"),
    (0x2, "DATA_EXTEND"),
    (0x4, "DATA_TRUNCATION"),
    (0x10, "NAMED_DATA_OVERWRITE"),
    (0x20, "NAMED_DATA_EXTEND"),
    (0x40, "NAMED_DATA_TRUNCATION"),
    (0x100, "FILE_CREATE"),
    (0x200, "FILE_DELETE"),
    (0x400, "EA_CHANGE"),
    (0x800, "SECURITY_CHANGE"),
    (0x1000, "RENAME_OLD_NAME"),
    (0x2000, "RENAME_NEW_NAME"),
    (0x4000, "INDEXABLE_CHANGE"),
    (0x8000, "BASIC_INFO_CHANGE"),
    (0x10000, "HARD_LINK_CHANGE"),
    (0x20000, "COMPRESSION_CHANGE"),
    (0x40000, "ENCRYPTION_CHANGE"),
    (0x80000, "OBJECT_ID_CHANGE"),
    (0x100000, "REPARSE_POINT_CHANGE"),
    (0x200000, "STREAM_CHANGE"),
    (0x400000, "TRANSACTED_CHANGE"),
    (0x80000000, "CLOSE"),
];

fn reason_names(reason: u32) -> Vec<String> {
    let mut v: Vec<String> = REASONS.iter().filter(|(b, _)| reason & b != 0).map(|(_, n)| n.to_string()).collect();
    let known: u32 = REASONS.iter().fold(0, |a, (b, _)| a | b);
    if reason & !known != 0 {
        v.push(format!("OTHER({:#x})", reason & !known));
    }
    v
}

/// A Windows FILETIME (100 ns since 1601) as `YYYY-MM-DD HH:MM:SSZ`.
fn filetime_text(ft: i64) -> String {
    let secs = ft.div_euclid(10_000_000) - 11_644_473_600;
    let (days, tod) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil-from-days (proleptic Gregorian), after H. Hinnant
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}Z", tod / 3600, tod % 3600 / 60, tod % 60)
}

fn journal_error(e: JournalReadError, since: Option<i64>) -> Box<dyn std::error::Error> {
    let at = since.map(|s| s.to_string()).unwrap_or_default();
    match e {
        JournalReadError::NotAdmitted(CursorAdmission::Wrapped { first_usn, .. }) => {
            format!("USN {at} is older than the oldest change the journal still holds ({first_usn}); use --since {first_usn} or leave --since off").into()
        }
        JournalReadError::NotAdmitted(CursorAdmission::BeforeLowestValid { lowest_valid_usn, .. }) => {
            format!("USN {at} comes before this journal began ({lowest_valid_usn})").into()
        }
        JournalReadError::NotAdmitted(CursorAdmission::Future { next_usn, .. }) => {
            format!("USN {at} is past the end of the journal ({next_usn}); nothing newer has been recorded").into()
        }
        JournalReadError::Misplaced { .. } | JournalReadError::Record { .. } | JournalReadError::ZeroGap { .. } if since.is_some() => {
            format!("USN {at} does not start a journal record; use a USN printed by an earlier `changes` run").into()
        }
        other => other.to_string().into(),
    }
}

fn changes(dev: &str, since: Option<i64>, limit: usize) -> BoxResult<()> {
    let mut io = open_ro(dev)?;
    let journal = match journal_state_io(&mut io)? {
        JournalState::Absent => {
            out!("this volume has no change journal: Windows never turned one on here, or it was deleted");
            return Ok(());
        }
        JournalState::Deleting => {
            out!("the change journal is being deleted (Windows finishes that at its next mount); its records are not reliable, so none are shown");
            return Ok(());
        }
        JournalState::Active(j) => j,
    };
    out!("change journal holds USN {} to {}", journal.first_usn, journal.next_usn);
    let mut cursor = match since {
        Some(n) => UsnCursor { journal_id: journal.journal_id, next_usn: n },
        None => journal.first_cursor(),
    };
    let (mut shown, mut truncated) = (0usize, false);
    let mut next;
    'outer: loop {
        let batch = read_records_io(&mut io, &journal, cursor, 1 << 20).map_err(|e| journal_error(e, since))?;
        for r in &batch.records {
            if shown == limit {
                next = r.usn;
                truncated = true;
                break 'outer;
            }
            let (time, name, reasons) = (filetime_text(r.timestamp), r.file_name_lossy(), reason_names(r.reason));
            if crate::json_mode() {
                let reason_json: Vec<String> = reasons.iter().map(|s| crate::json_str(s)).collect();
                crate::emit_entry(format!(
                    "{{\"usn\":{},\"time\":{},\"name\":{},\"reasons\":[{}],\"reason_flags\":{},\"file_record\":{},\"parent_record\":{}}}",
                    r.usn,
                    crate::json_str(&time),
                    crate::json_str(&name),
                    reason_json.join(","),
                    r.reason,
                    r.file_segment(),
                    r.parent_file_reference & 0xFFFF_FFFF_FFFF
                ));
            } else {
                out!("{time}  usn {}  {name}  {}", r.usn, reasons.join("|"));
            }
            shown += 1;
        }
        next = batch.next.next_usn;
        if batch.finished {
            break;
        }
        cursor = batch.next;
    }
    out!("{shown} change record(s) shown");
    if truncated {
        out!("MORE records follow (limit {limit} reached): continue with --since {next}");
    }
    Ok(())
}

// ----------------------------------------------------------------- rescue

fn file_size(path: &str) -> BoxResult<u64> {
    let mut f = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    Ok(f.seek(SeekFrom::End(0))?)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn describe(r: &ScanReport) -> String {
    format!(
        "{} readable, {} unreadable in {} span(s), {} bulk read(s) retried sector by sector",
        crate::human(r.readable_bytes),
        crate::human(r.unreadable_bytes),
        r.unreadable_spans,
        r.failed_bulk_reads
    )
}

/// Is there anything at `p`, a link included?
fn taken(p: &Path) -> BoxResult<bool> {
    as_invoker(p, || p.symlink_metadata().is_ok())
}

/// Copy everything readable from `source` into `output`, a raw image the
/// size of the source, with unreadable ranges as zeros and listed in a map.
///
/// The engine scans into an append-only archive first (`<output>.rescue`),
/// which can be resumed, and the image is exported from it. Ceiling: that
/// needs about twice the source size free until the archive is removed, and
/// the scan has no progress output. The source is only ever opened read-only.
fn rescue_drive(source: &str, output: &str, map: Option<&str>, resume: bool) -> BoxResult<()> {
    let (src_path, out_path) = (Path::new(source), Path::new(output));
    let archive = format!("{output}.rescue");
    let arch_path = Path::new(&archive);
    let size = file_size(source)?;
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(src_path), as_invoker(out_path, || std::fs::canonicalize(out_path))?) {
        if a == b {
            return Err("the output is the source".into());
        }
    }
    if taken(out_path)? {
        return Err(if resume {
            format!("{output} exists; --resume rebuilds the image from {archive}, so remove the earlier incomplete image (and {output}.missing.txt) first")
        } else {
            format!("{output} already exists; rescue never overwrites a file")
        }
        .into());
    }
    if let Some(m) = map {
        if taken(Path::new(m))? {
            return Err(format!("{m} already exists; rescue never overwrites a file").into());
        }
    }
    let exists = taken(arch_path)?;
    if resume && !exists {
        return Err(format!("--resume needs the archive {archive} an earlier rescue left; none found").into());
    }
    if !resume && exists {
        return Err(format!("{archive} exists from an earlier rescue; continue it with --resume, or remove it to start over").into());
    }
    // The archive and the image can both be near the source's size.
    let dir = out_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if let Some((free, _)) = crate::rust_engine::host_space(&dir.to_string_lossy()) {
        let need = if resume { size } else { size.saturating_mul(2) };
        if free < need {
            return Err(format!(
                "rescue needs about {} free beside {output} (the archive plus the image) and the disk has {}",
                crate::human(need),
                crate::human(free)
            )
            .into());
        }
    }
    out!("rescuing {source} ({}) to {output}; reading only, this can take a long time", crate::human(size));
    let opts = ScanOptions::default();
    // Opened before root lets go of its rights: only root may open a device.
    let mut input = FileSource::open(src_path)?;
    let report = if resume {
        let mut arch = as_invoker(arch_path, || File::options().read(true).write(true).open(arch_path))?.map_err(|e| format!("{archive}: {e}"))?;
        rescue::resume(&mut input, &mut arch, opts)?
    } else {
        as_invoker(arch_path, || rescue::scan_to_new_archive(&mut input, arch_path, opts))??
    };
    out!("scan: {}", describe(&report));
    let exported = as_invoker(out_path, || rescue::export_with(arch_path, out_path, ExportOptions { allow_incomplete: true }))??;
    out!("image {output}: {} bytes, sha256 {}", exported.bytes, hex(&exported.sha256));
    let spans = &exported.missing;
    if let Some(m) = map {
        let mut text = format!("# ntfs-ai rescue map: source {source}, {} bytes; offset length, in bytes, of each range that could not be read\n", exported.bytes);
        for (o, l) in spans {
            text.push_str(&format!("{o} {l}\n"));
        }
        let mut f = as_invoker(Path::new(m), || File::options().write(true).create_new(true).open(m))?.map_err(|e| format!("{m}: {e}"))?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        out!("map: {m}");
    }
    for (o, l) in spans {
        crate::emit_entry(format!("{{\"offset\":{o},\"length\":{l}}}"));
    }
    if spans.is_empty() {
        // The image was read back against every record; the archive has done its job.
        let _ = as_invoker(arch_path, || std::fs::remove_file(arch_path));
        out!("complete: every byte of the source was read; {archive} removed");
        return Ok(());
    }
    let lost: u64 = spans.iter().map(|(_, l)| l).sum();
    out!("INCOMPLETE: {} range(s), {} written as zeros; listed in {}", spans.len(), crate::human(lost), rescue::export_manifest_path(out_path).display());
    out!("kept {archive}: after a retry of the drive, `rescue --resume` reads the missing ranges again");
    Err(format!("rescue finished with {} unreadable range(s) ({lost} bytes); the image is incomplete", spans.len()).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Root's own calls fail in the pretend home folder, so each step here passes only if its
    /// local files are touched as the user.
    #[test]
    fn root_reads_and_makes_local_files_as_the_user() {
        let root = crate::invoker::sys::PretendRoot::new("local");
        let img = root.0.with_extension("img");
        let vol = img.to_str().unwrap();
        let home = |n: &str| root.0.join(n).to_string_lossy().into_owned();
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        std::fs::File::create(&img).unwrap().set_len(16 << 20).unwrap();
        root.open(|| std::fs::write(home("zone"), "ZoneId=3")).unwrap();
        crate::extras_write::format(vol, &[], false, false, None).unwrap();
        // No write session here: the engine knows one per process, and the batch test has it.
        let fs = fs_ntfs::facade::Filesystem::mount_rw(vol).unwrap();
        fs.create_file("/", "f").unwrap();
        fs.create_file("/", ".DS_Store").unwrap();

        let put = words(&["put", "/f", "Zone", &home("zone")]);
        crate::extras_write::run("stream", vol, &put, true).unwrap();
        crate::extras_write::apply(&fs, vol, &crate::extras_write::parse("stream", &put).unwrap()).unwrap();
        drop(fs);
        let get = || run("stream", "get", &words(&[vol, "/f", "Zone", &home("out")]));
        get().unwrap();
        assert_eq!(root.open(|| std::fs::read(home("out"))).unwrap(), b"ZoneId=3");
        assert!(get().unwrap_err().to_string().ends_with("File exists (os error 17)"));

        crate::winready::run(vol, &words(&["--plan", &home("plan")])).unwrap();
        assert!(root.open(|| std::fs::read_to_string(home("plan"))).unwrap().contains("rm '/.DS_Store'"));

        run("rescue", vol, &words(&[&home("a.img"), "--map", &home("a.map")])).unwrap();
        assert!(run("rescue", vol, &words(&[&home("a.img")])).unwrap_err().to_string().contains("already exists"));
        assert!(run("rescue", vol, &words(&[&home("c.img"), "--map", &home("a.map")])).unwrap_err().to_string().contains("already exists"));
        root.open(|| rescue::scan_to_path(&img, Path::new(&home("b.img.rescue")), ScanOptions::default())).unwrap();
        assert!(run("rescue", vol, &words(&[&home("b.img")])).unwrap_err().to_string().contains("continue it with --resume"));
        run("rescue", vol, &words(&[&home("b.img"), "--resume"])).unwrap();
        root.open(|| {
            let source = std::fs::read(&img).unwrap();
            assert!(std::fs::read(home("a.img")).unwrap() == source && std::fs::read(home("b.img")).unwrap() == source);
            assert!(Path::new(&home("a.map")).exists() && !Path::new(&home("a.img.rescue")).exists() && !Path::new(&home("b.img.rescue")).exists());
        });
    }
}
