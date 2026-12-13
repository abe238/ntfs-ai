//! Plain-language help for the refusals a first-time user hits: how to fix a
//! volume Windows left unsafe, a BitLocker drive, and macOS blocking the disk.
//!
//! Kept free of crate dependencies so tests/ux.rs can include it directly.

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
    format!("{dev} is locked with BitLocker. Unlock it in Windows (or turn BitLocker off for this drive), then try again. ntfsw can't read BitLocker drives.")
}

pub fn fda_message(dev: &str) -> String {
    format!("macOS blocked access to {dev}. Give your terminal app Full Disk Access: System Settings > Privacy & Security > Full Disk Access, then run this again.")
}

/// macOS refusing a root process a disk device is the Full Disk Access (TCC) block.
pub fn fda_denied(dev: &str, raw_os_error: Option<i32>, euid: u32, macos: bool) -> bool {
    macos && euid == 0 && dev.starts_with("/dev/disk") && matches!(raw_os_error, Some(libc::EPERM | libc::EACCES))
}

/// Looked at once, before any command touches `dev`: a BitLocker boot sector, or macOS
/// blocking the device. Anything else (a missing file, a short image) is left for the
/// command's own error.
pub fn preflight(dev: &str) -> Result<(), String> {
    let mut f = match std::fs::File::open(dev) {
        Ok(f) => f,
        Err(e) => {
            if fda_denied(dev, e.raw_os_error(), unsafe { libc::geteuid() }, cfg!(target_os = "macos")) {
                use std::io::IsTerminal;
                if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
                    let _ = std::process::Command::new("open")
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
