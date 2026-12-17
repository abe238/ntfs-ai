//! Plain-language help for the refusals a first-time user hits: how to fix a
//! volume Windows left unsafe, a BitLocker drive, and macOS blocking the disk.
//!
//! Kept free of `crate::` paths so tests/ux.rs and tests/agent.rs can include it directly.

use std::io::Read;

const HIBERNATED_FIX: &str = "To fix: in Windows, run `powercfg /h off` as administrator, then shut down (not restart).";
const DIRTY_FIX: &str = "To fix: in Windows, run `chkdsk /f X:` (X: is the drive's letter), then eject it safely.";

/// The how-to-fix line for an engine refusal (`rust_engine::check_writable`), matched on the
/// engine's own wording. The pending-journal text itself mentions hibernation and Fast
/// Startup, so the hibernated case is anchored on "Windows is hibernated" and "hiberfil.sys".
pub fn fix_line(refusal: &str) -> Option<&'static str> {
    if refusal.contains("Windows is hibernated") || refusal.contains("hiberfil.sys") {
        Some(HIBERNATED_FIX)
    } else if refusal.contains("dirty NTFS volume") || refusal.contains("$LogFile") {
        Some(DIRTY_FIX)
    } else {
        None
    }
}

/// The how-to-fix line for an error `code` from [`error_code`], when there is one: the same
/// text [`fix_line`] gives.
pub fn fix_for(code: &str) -> Option<&'static str> {
    match code {
        "hibernated" => Some(HIBERNATED_FIX),
        "dirty" | "journal_pending" => Some(DIRTY_FIX),
        _ => None,
    }
}

/// An error that already knows its `--json` code (batch, undo and drive names set these).
#[derive(Debug)]
pub struct Coded {
    pub code: &'static str,
    pub message: String,
}

impl std::fmt::Display for Coded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Coded {}

/// The stable snake_case code `--json` reports for a failure, so an agent can branch on it:
/// the code a [`Coded`] error carries, else the engine's own kind when the error still has it,
/// else the wording of our own messages. Messages quote the user's names, so the checks
/// anchor on the fixed text around them (mostly the end) where they can.
pub fn error_code(e: &(dyn std::error::Error + 'static)) -> &'static str {
    if let Some(c) = e.downcast_ref::<Coded>() {
        return c.code;
    }
    if let Some(engine) = e.downcast_ref::<fs_ntfs::error::Error>() {
        use fs_ntfs::error::Kind;
        match engine.kind() {
            Kind::NotFound => return "not_found",
            Kind::Exists => return "exists",
            Kind::NoSpace => return "no_space",
            Kind::NotEmpty => return "not_empty",
            _ => {}
        }
    }
    let m = e.to_string();
    let first = m.lines().next().unwrap_or("");
    if first.contains(" attached drives are named \"") && first.ends_with("; use the /dev path of the one you mean") {
        "ambiguous_name"
    } else if m.contains(" is locked with BitLocker.") {
        "bitlocker"
    } else if m.starts_with("macOS blocked access to ") {
        "full_disk_access"
    } else if first.contains("refused: Windows is hibernated") || first.contains("refused: hiberfil.sys") {
        "hibernated"
    } else if first.contains("refused: $LogFile") {
        "journal_pending"
    } else if first.contains("dirty NTFS volume") {
        "dirty"
    } else if first.contains(" is on the protected list ") && first.ends_with("; refusing to write") {
        "protected"
    } else if (first.contains(" has serial ") && first.ends_with("; refusing to write")) || first.contains(" was saved from volume ") {
        "serial_mismatch"
    } else if first.contains(" is mounted at ") && first.ends_with("; unmount it first (diskutil unmount)") {
        "mounted"
    } else if first.contains(" is already open in ntfs-ai (mounted, or another command is writing)") {
        "busy"
    } else if first.contains(" can't be used on Windows (") && first.ends_with("; pick another name") {
        "windows_name"
    } else if first.ends_with("to copy anyway") || (first.contains(": needs ") && first.contains(" but the volume has ") && first.ends_with(" free")) {
        "no_space"
    } else if first.ends_with("directory not empty") {
        "not_empty"
    } else if first.ends_with(": File exists") || first.ends_with(": already exists") {
        "exists"
    } else if first.ends_with("No such file or directory") || first.ends_with(": no such stream") {
        "not_found"
    } else if first.ends_with("; see --help")
        || first.starts_with("usage: ")
        || first.ends_with(" needs a value")
        || first.starts_with("writing to a device needs --")
        || first.ends_with("NTFS paths start with /")
    {
        "invalid_args"
    } else {
        "other"
    }
}

/// `refusal` with its how-to-fix line appended, when there is one.
pub fn with_fix(refusal: &str) -> String {
    match fix_line(refusal) {
        Some(fix) => format!("{refusal}\n{fix}"),
        None => refusal.to_string(),
    }
}

/// A BitLocker volume's boot sector carries "-FVE-FS-" where NTFS has its OEM id (offset 3).
pub fn is_bitlocker(boot: &[u8]) -> bool {
    boot.get(3..11) == Some(b"-FVE-FS-")
}

pub fn bitlocker_message(dev: &str) -> String {
    format!("{dev} is locked with BitLocker. Unlock it in Windows (or turn BitLocker off for this drive), then try again. ntfs-ai can't read BitLocker drives.")
}

pub fn fda_message(dev: &str) -> String {
    format!("macOS blocked access to {dev}. Give ntfs-ai, or the terminal app you run it in, Full Disk Access: System Settings > Privacy & Security > Full Disk Access, then run this again.")
}

/// macOS refusing a root process a disk device is the Full Disk Access (TCC) block.
pub fn fda_denied(dev: &str, raw_os_error: Option<i32>, euid: u32, macos: bool) -> bool {
    macos && euid == 0 && dev.starts_with("/dev/disk") && matches!(raw_os_error, Some(libc::EPERM | libc::EACCES))
}

/// Opens `dev` for reading, unless its permissions already say no. Trying anyway gets the same
/// answer, but first macOS stops everything to ask the person about "removable volumes".
pub fn open_to_read(dev: &str) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::MetadataExt;
    if cfg!(target_os = "macos") && dev.starts_with("/dev/") {
        let m = std::fs::metadata(dev)?;
        let mut groups = [0 as libc::gid_t; 64];
        // SAFETY: the count passed is the array's length; getgroups writes at most that many.
        let n = unsafe { libc::getgroups(groups.len() as libc::c_int, groups.as_mut_ptr()) };
        // A failed or overfull lookup says nothing, so it does not refuse.
        if n >= 0 && !may_read(m.mode(), m.uid(), m.gid(), unsafe { libc::geteuid() }, &groups[..n as usize]) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
    }
    std::fs::File::open(dev)
}

fn may_read(mode: u32, owner: u32, group: u32, euid: u32, groups: &[u32]) -> bool {
    let bit = if euid == owner { 0o400 } else if groups.contains(&group) { 0o040 } else { 0o004 };
    euid == 0 || mode & bit != 0
}

/// Looked at once, before any command touches `dev`: a BitLocker boot sector, or macOS
/// blocking the device. Anything else (a missing file, a short image) is left for the
/// command's own error.
pub fn preflight(dev: &str) -> Result<(), String> {
    let mut f = match open_to_read(dev) {
        Ok(f) => f,
        Err(e) => {
            if fda_denied(dev, e.raw_os_error(), unsafe { libc::geteuid() }, cfg!(target_os = "macos")) {
                use std::io::IsTerminal;
                if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
                    let _ = std::process::Command::new("/usr/bin/open")
                        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles")
                        .status();
                }
                return Err(fda_message(dev));
            }
            return Ok(());
        }
    };
    let mut boot = [0u8; 11];
    if f.read_exact(&mut boot).is_ok() && is_bitlocker(&boot) {
        return Err(bitlocker_message(dev));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_only_root_may_read_is_not_even_tried() {
        let disk = 0o060640; // brw-r-----, root, operator (group 5)
        assert!(!may_read(disk, 0, 5, 501, &[20, 80]));
        assert!(may_read(disk, 0, 5, 501, &[20, 5]), "member of the group");
        assert!(may_read(disk, 501, 20, 501, &[20]), "a disk image its owner attached");
        assert!(may_read(0o060000, 0, 5, 0, &[]), "root");
    }
}
