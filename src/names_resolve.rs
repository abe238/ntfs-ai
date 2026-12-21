//! A drive's name in place of its /dev path: which argument of a command is the volume,
//! and which attached drive a name means.
//!
//! This decides where a write lands, so anything unclear is refused: no match, two
//! matches, an empty name. The system side (listing drives, printing) is in main.rs and
//! drives.rs. Kept free of `crate::` paths so tests/names.rs can include it directly.

use std::path::Path;
use unicode_normalization::UnicodeNormalization;

/// An attached NTFS partition. `label` is empty when it has none or it is not known.
#[derive(Debug, Clone, PartialEq)]
pub struct Named {
    pub device: String,
    pub label: String,
    pub size_text: String,
}

/// Where the volume is in `args` (after `extras_write::normalize`), for the commands that
/// take one by name. `format` is left out on purpose: it erases its target, so it takes a
/// device or file path only. A command missing here never looks a name up.
pub fn volume_index(args: &[String]) -> Option<usize> {
    let word = |i: usize| args.get(i).map(String::as_str);
    let i = match word(0)? {
        // `stream get <volume> ...`, but `stream <volume> put|rm ...`: normalize moved it.
        "stream" if word(1) == Some("get") => (args.len() == 6).then_some(2)?,
        "stream" => matches!(word(2), Some("put" | "rm")).then_some(1)?,
        // `open disk4s1` has always meant /dev/disk4s1.
        "open" => (args.len() == 2 && !is_partition_id(&args[1])).then_some(1)?,
        "info" | "ls" | "find" | "windows-ready" | "get" | "streams" | "xattrs" | "owner" | "changes" | "rescue" | "put" | "mkdir" | "rm"
        | "mv" | "fix-permissions" | "label" | "attrib" | "touch" | "ln" | "batch" | "undo" | "mount" | "check" | "replay-log" | "undo-replay" => 1,
        _ => return None,
    };
    (i < args.len()).then_some(i)
}

/// Whether `arg` may be a drive's name. Anything starting with /, or that exists (a broken
/// link, or a path we may not look at, counts), is a path. An empty argument is never a
/// name: it would match a drive that has no label.
pub fn may_be_name(arg: &str) -> bool {
    !arg.trim().is_empty()
        && !arg.starts_with(['/', '-'])
        && matches!(Path::new(arg).symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// `disk4s1` or `rdisk4s1`.
fn is_partition_id(s: &str) -> bool {
    let s = s.strip_prefix('r').unwrap_or(s);
    let digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
    s.strip_prefix("disk").and_then(|r| r.split_once('s')).is_some_and(|(n, m)| digits(n) && digits(m))
}

/// Names compare whole, ignoring case and how accents are composed.
fn key(s: &str) -> String {
    s.nfc().collect::<String>().to_lowercase()
}

/// The one drive called `name`, or the `--json` code and message of the refusal.
/// `unread` are the devices whose name could not be found out.
pub fn pick<'a>(name: &str, drives: &'a [Named], unread: &[String], root: bool) -> Result<&'a Named, (&'static str, String)> {
    if is_partition_id(&name.to_lowercase()) {
        // Never a label, even if a drive has it: it reads as another drive's device.
        let id = name.to_lowercase();
        return Err(("not_found", format!("{name}: No such file or directory; for the device, write /dev/{}", id.trim_start_matches('r'))));
    }
    let hits: Vec<&Named> = drives.iter().filter(|d| !d.label.is_empty() && key(&d.label) == key(name)).collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => {
            let list: Vec<String> = drives
                .iter()
                .filter(|d| !unread.contains(&d.device))
                .map(|d| if d.label.is_empty() { format!("{} (no name)", d.device) } else { format!("\"{}\" ({}, {})", d.label, d.device, d.size_text) })
                .collect();
            let list = if list.is_empty() { "none".to_string() } else { list.join(", ") };
            let mut msg = format!("{name}: no such file, and no attached NTFS drive has that name. Attached: {list}");
            if let Some(note) = unread_note(unread, root) {
                msg.push_str(&format!(". {note}"));
            }
            Err(("not_found", msg))
        }
        many => {
            let list: Vec<String> = many.iter().map(|d| format!("{} ({})", d.device, d.size_text)).collect();
            Err(("ambiguous_name", format!("{} attached drives are named \"{name}\": {}; use the /dev path of the one you mean", many.len(), list.join(", "))))
        }
    }
}

/// What to say about drives whose name is unknown: one of them may have the name asked for.
pub fn unread_note(unread: &[String], root: bool) -> Option<String> {
    let hint = if root { "" } else { "; try again with sudo" };
    (!unread.is_empty()).then(|| format!("Could not read the name of {}{hint}", unread.join(", ")))
}
