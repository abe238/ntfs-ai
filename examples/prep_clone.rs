//! Make a restored ntfsclone metadata image writable for a rehearsal.
//!
//! `ntfsclone --metadata` does not keep `$LogFile`'s contents, so the restored
//! image's log cannot be read and a careful writer refuses it. This resets the
//! log to empty on the copy. It refuses anything but a regular file, so it
//! cannot touch a disk.
//!
//! Usage: prep_clone <image file>
use std::path::Path;

fn main() {
    let Some(path) = std::env::args().nth(1) else {
        eprintln!("usage: prep_clone <image file>");
        std::process::exit(2);
    };
    let meta = std::fs::metadata(&path).unwrap_or_else(|e| {
        eprintln!("prep_clone: {path}: {e}");
        std::process::exit(1)
    });
    if !meta.file_type().is_file() || path.starts_with("/dev/") {
        eprintln!("prep_clone: {path} is not a regular file; refusing");
        std::process::exit(1);
    }
    match fs_ntfs::fsck::reset_logfile(Path::new(&path)) {
        Ok(n) => println!("prep_clone: $LogFile reset ({n} bytes) on {path}"),
        Err(e) => {
            eprintln!("prep_clone: {path}: {e}");
            std::process::exit(1);
        }
    }
}
