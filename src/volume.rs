//! Safe wrapper around one open NTFS volume.

use crate::ffi;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fmt;
use std::os::fd::AsRawFd;

#[derive(Debug)]
pub struct Error {
    pub code: i32,
    pub context: String,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let why = match self.code {
            c if c > ffi::NW_REFUSED_BASE && c < ffi::NW_REFUSED_BASE + 16 => {
                format!("refusing to write: {}", describe_blockers(c - ffi::NW_REFUSED_BASE))
            }
            libc::EOPNOTSUPP => "the volume's journal is unclean; boot Windows and shut it down fully (not Fast Startup), or run chkdsk".to_string(),
            libc::EPERM => "operation not permitted (a hibernated Windows volume, or an NTFS metadata file)".to_string(),
            libc::EBUSY => "the device is busy or mounted; unmount it first".to_string(),
            c => std::io::Error::from_raw_os_error(c).to_string(),
        };
        write!(f, "{}: {}", self.context, why)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Plain-words list of what blocks writing, from nw_preflight flags.
pub fn describe_blockers(flags: c_int) -> String {
    let mut out = Vec::new();
    if flags & ffi::NW_DIRTY != 0 {
        out.push("the volume is marked dirty (run chkdsk on it in Windows)");
    }
    if flags & ffi::NW_HIBERNATED != 0 {
        out.push("Windows is hibernated on it (resume Windows and shut down fully)");
    }
    if flags & ffi::NW_WIN_CACHE != 0 {
        out.push("Windows Fast Startup or an unplug left cached metadata (boot Windows, then shut down fully or run chkdsk)");
    } else if flags & ffi::NW_JOURNAL != 0 {
        out.push("the journal is unclean (boot Windows and shut down fully, or run chkdsk)");
    }
    out.join("; ")
}

/// Read-only check of what would block a write. Ok(0) means writable.
pub fn preflight(device: &str) -> Result<c_int> {
    unsafe { ffi::nw_init(std::env::var_os("NTFSW_VERBOSE").is_some() as c_int) };
    let dev = CString::new(device).map_err(|_| Error { code: libc::EINVAL, context: device.into() })?;
    check(unsafe { ffi::nw_preflight(dev.as_ptr()) }, format!("check {device}"))
}

fn check(rc: c_int, context: impl Into<String>) -> Result<c_int> {
    if rc < 0 {
        Err(Error { code: -rc, context: context.into() })
    } else {
        Ok(rc)
    }
}

fn cpath(p: &str) -> Result<CString> {
    if !p.starts_with('/') {
        return Err(Error { code: libc::EINVAL, context: format!("{p}: NTFS paths start with /") });
    }
    CString::new(p).map_err(|_| Error { code: libc::EINVAL, context: format!("{p}: contains NUL") })
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
}

pub struct Volume {
    raw: *mut ffi::Volume,
}

impl Volume {
    pub fn open(device: &str, readonly: bool) -> Result<Volume> {
        unsafe { ffi::nw_init(std::env::var_os("NTFSW_VERBOSE").is_some() as c_int) };
        let dev = CString::new(device).map_err(|_| Error { code: libc::EINVAL, context: device.into() })?;
        let mut err: c_int = 0;
        let raw = unsafe { ffi::nw_open(dev.as_ptr(), readonly as c_int, &mut err) };
        if raw.is_null() {
            return Err(Error { code: -err, context: format!("open {device}") });
        }
        Ok(Volume { raw })
    }

    /// Flush and release the volume. Errors here mean data may not be on disk.
    pub fn close(mut self) -> Result<()> {
        let raw = std::mem::replace(&mut self.raw, std::ptr::null_mut());
        check(unsafe { ffi::nw_close(raw) }, "close volume").map(|_| ())
    }

    pub fn label(&self) -> String {
        unsafe { CStr::from_ptr(ffi::nw_label(self.raw)) }.to_string_lossy().into_owned()
    }

    pub fn stat(&self, path: &str) -> Result<ffi::Stat> {
        let c = cpath(path)?;
        let mut st = ffi::Stat::default();
        check(unsafe { ffi::nw_stat(self.raw, c.as_ptr(), &mut st) }, path)?;
        Ok(st)
    }

    pub fn exists(&self, path: &str) -> Result<bool> {
        match self.stat(path) {
            Ok(_) => Ok(true),
            Err(e) if e.code == libc::ENOENT => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub fn list(&self, path: &str) -> Result<Vec<Entry>> {
        extern "C" fn cb(ctx: *mut c_void, name: *const c_char, is_dir: c_int, _mft: u64) -> c_int {
            let out = unsafe { &mut *(ctx as *mut Vec<Entry>) };
            let name = unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned();
            out.push(Entry { name, is_dir: is_dir != 0 });
            0
        }
        let c = cpath(path)?;
        let mut out: Vec<Entry> = Vec::new();
        check(
            unsafe { ffi::nw_list(self.raw, c.as_ptr(), cb, &mut out as *mut _ as *mut c_void) },
            path,
        )?;
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    pub fn get(&self, path: &str, out: &std::fs::File) -> Result<()> {
        let c = cpath(path)?;
        check(unsafe { ffi::nw_get(self.raw, c.as_ptr(), out.as_raw_fd()) }, path).map(|_| ())
    }

    pub fn put(&self, src: &std::fs::File, size: u64, mtime: i64, path: &str) -> Result<()> {
        let c = cpath(path)?;
        check(unsafe { ffi::nw_put(self.raw, src.as_raw_fd(), size as i64, mtime, c.as_ptr()) }, path)
            .map(|_| ())
    }

    pub fn mkdir(&self, path: &str) -> Result<()> {
        let c = cpath(path)?;
        check(unsafe { ffi::nw_mkdir(self.raw, c.as_ptr()) }, path).map(|_| ())
    }

    pub fn rm(&self, path: &str) -> Result<()> {
        let c = cpath(path)?;
        check(unsafe { ffi::nw_rm(self.raw, c.as_ptr()) }, path).map(|_| ())
    }

    pub fn rename(&self, old: &str, new: &str) -> Result<()> {
        let (o, n) = (cpath(old)?, cpath(new)?);
        check(unsafe { ffi::nw_rename(self.raw, o.as_ptr(), n.as_ptr()) }, format!("{old} -> {new}"))
            .map(|_| ())
    }

    pub fn set_dos_name(&self, path: &str, dos: &str) -> Result<()> {
        let (c, d) = (cpath(path)?, CString::new(dos).map_err(|_| Error { code: libc::EINVAL, context: dos.into() })?);
        check(unsafe { ffi::nw_set_dos_name(self.raw, c.as_ptr(), d.as_ptr()) }, path).map(|_| ())
    }

    /// (free bytes, total bytes)
    pub fn space(&self) -> Result<(u64, u64)> {
        let (mut f, mut t) = (0i64, 0i64);
        check(unsafe { ffi::nw_free_clusters(self.raw, &mut f, &mut t) }, "free space")?;
        Ok((f as u64, t as u64))
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ffi::nw_close(self.raw) };
        }
    }
}
