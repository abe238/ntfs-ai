//! `mount`: show an NTFS volume in Finder (or any file manager) through a
//! small NFS server that runs inside this process and listens only on this
//! machine. The operating system's own NFS client mounts it, so no kernel
//! extension, driver or signing is involved.
//!
//! Read-only unless `--write` is given. A writable mount is one write
//! session: the volume is marked dirty when the mount starts and unmarked
//! when it ends cleanly, so a drive pulled while mounted asks Windows for a
//! full check.
//!
//! Finder's own bookkeeping files (`._*`, `.DS_Store`, `.Trashes`, ...) are
//! kept in memory and never written to the drive.
//!
//! The server listens on 127.0.0.1 only and answers only calls made as the
//! user who mounted it (or root), with file handles that carry a random
//! per-mount secret. NFS's AUTH_UNIX identity is the client's own claim, so
//! this keeps out other accounts' ordinary programs, not a hostile program
//! that forges its own requests; a later version moves to a private socket.
//!
//! Ceilings, on purpose for a first version: one volume per process, every
//! request served one at a time under one lock (the engine allows a single
//! writer), and directory listings stat every entry.

// On Linux only the kernel-mount path below is used.
#![cfg_attr(target_os = "linux", allow(dead_code, unused_imports))]

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use fs_ntfs::facade::{FileType, Filesystem};
use crate::invoker::as_invoker;
use nfsserve::nfs::{fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3, set_size3, set_mtime, specdata3};
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use unicode_normalization::UnicodeNormalization;

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

/// The root directory's MFT record number.
const ROOT: u64 = 5;
/// Ids at and above this are Finder's in-memory files, never on the drive.
const VIRTUAL: u64 = 1 << 62;

/// Names Finder and Spotlight write for their own use. They stay in memory.
fn is_mac_clutter(name: &str) -> bool {
    name.starts_with("._")
        || matches!(
            name,
            ".DS_Store" | ".Trashes" | ".fseventsd" | ".Spotlight-V100" | ".TemporaryItems" | ".VolumeIcon.icns" | ".apdisk" | ".DocumentRevisions-V100"
        )
}

struct Virtual {
    parent: u64,
    name: String,
    dir: bool,
    data: Vec<u8>,
}

struct State {
    fs: Filesystem,
    dev: String,
    /// MFT record number to path, for every id handed to the client.
    paths: HashMap<u64, String>,
    virt: BTreeMap<u64, Virtual>,
    next_virt: u64,
    /// Files given space ahead of their data, and the size their data has
    /// reached. Growing a file one NFS write (1 MB) at a time would interleave
    /// two files copied at once until one hit the engine's limit on pieces
    /// per file; reserving ahead keeps each in few pieces. The extra is
    /// trimmed when writes pause for two seconds and at eject.
    logical: HashMap<u64, u64>,
    last_write: std::time::Instant,
}

impl State {
    /// Give back the space reserved ahead of each file's data.
    fn trim(&mut self) {
        for (id, size) in std::mem::take(&mut self.logical) {
            let Some(path) = self.paths.get(&id).cloned() else { continue };
            match self.fs.stat(&path) {
                Ok(a) if a.size > size => {
                    if let Err(e) = self.fs.truncate(&path, size) {
                        eprintln!("ntfs-ai mount: trimming {path}: {e}");
                    }
                }
                _ => {}
            }
        }
    }
}

pub struct NtfsNfs {
    st: Arc<Mutex<State>>,
    writable: bool,
    uid: u32,
    gid: u32,
    /// Set by the first request that fails on a device error.
    pub broken: AtomicBool,
    /// Random per mount, inside every file handle, so a handle cannot be
    /// guessed from outside.
    secret: u64,
}

fn join(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") }
}

fn name_of(f: &filename3) -> Result<String, nfsstat3> {
    let s = std::str::from_utf8(f).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
    // Store and look up names in composed form, as Windows does.
    Ok(s.nfc().collect())
}

/// A new name Windows can't use is refused with NFS3ERR_INVAL (and says why here).
fn windows_name(name: &str) -> Result<(), nfsstat3> {
    match crate::names::refusal(name) {
        Some(msg) => {
            eprintln!("ntfs-ai mount: {msg}");
            Err(nfsstat3::NFS3ERR_INVAL)
        }
        None => Ok(()),
    }
}

fn err(e: impl std::fmt::Display) -> nfsstat3 {
    let m = e.to_string();
    let l = m.to_lowercase();
    if l.contains("not found") || l.contains("no such") {
        nfsstat3::NFS3ERR_NOENT
    } else if l.contains("exists") {
        nfsstat3::NFS3ERR_EXIST
    } else if l.contains("not empty") {
        nfsstat3::NFS3ERR_NOTEMPTY
    } else if l.contains("no space") || l.contains("no contiguous free") || l.contains("volume has") {
        nfsstat3::NFS3ERR_NOSPC
    } else if l.contains("not a directory") {
        nfsstat3::NFS3ERR_NOTDIR
    } else if l.contains("invalid") || l.contains("reserved") || l.contains("cannot address") {
        nfsstat3::NFS3ERR_INVAL
    } else {
        eprintln!("ntfs-ai mount: {m}");
        nfsstat3::NFS3ERR_IO
    }
}

fn time(sec: i64, nsec: u32) -> nfstime3 {
    nfstime3 { seconds: sec.max(0) as u32, nseconds: nsec }
}

impl NtfsNfs {
    fn attr_of(&self, id: u64, a: &fs_ntfs::facade::Attr) -> fattr3 {
        let dir = a.file_type == FileType::Directory;
        let mode = if dir { 0o755 } else if self.writable { 0o644 } else { 0o444 };
        fattr3 {
            ftype: if dir { ftype3::NF3DIR } else { ftype3::NF3REG },
            mode: if dir && !self.writable { 0o555 } else { mode },
            nlink: u32::from(a.link_count.max(1)),
            uid: self.uid,
            gid: self.gid,
            size: if dir { 4096 } else { a.size },
            used: a.size,
            rdev: specdata3::default(),
            fsid: 0,
            fileid: id,
            atime: time(a.atime_sec, a.atime_nsec),
            mtime: time(a.mtime_sec, a.mtime_nsec),
            ctime: time(a.ctime_sec, a.ctime_nsec),
        }
    }

    fn virt_attr(&self, id: u64, v: &Virtual) -> fattr3 {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let t = nfstime3 { seconds: now.as_secs() as u32, nseconds: 0 };
        fattr3 {
            ftype: if v.dir { ftype3::NF3DIR } else { ftype3::NF3REG },
            mode: if v.dir { 0o755 } else { 0o644 },
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            size: v.data.len() as u64,
            used: v.data.len() as u64,
            rdev: specdata3::default(),
            fsid: 0,
            fileid: id,
            atime: t,
            mtime: t,
            ctime: t,
        }
    }

    fn path(st: &State, id: u64) -> Result<String, nfsstat3> {
        st.paths.get(&id).cloned().ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn stat(&self, st: &mut State, path: &str) -> Result<(u64, fattr3), nfsstat3> {
        let mut a = st.fs.stat(path).map_err(err)?;
        let id = a.file_record_number;
        st.paths.insert(id, path.to_string());
        if let Some(&n) = st.logical.get(&id) {
            a.size = n;
        }
        Ok((id, self.attr_of(id, &a)))
    }

    fn rw(&self) -> Result<(), nfsstat3> {
        if self.writable { Ok(()) } else { Err(nfsstat3::NFS3ERR_ROFS) }
    }

    fn find_virtual(st: &State, dir: u64, name: &str) -> Option<u64> {
        st.virt.iter().find(|(_, v)| v.parent == dir && v.name == name).map(|(id, _)| *id)
    }

    fn new_virtual(st: &mut State, parent: u64, name: String, dir: bool) -> u64 {
        let id = VIRTUAL + st.next_virt;
        st.next_virt += 1;
        st.virt.insert(id, Virtual { parent, name, dir, data: Vec::new() });
        id
    }

    /// Grow `path` to `to` bytes, in as few pieces as free space allows.
    fn grow(st: &State, path: &str, to: u64) -> Result<(), nfsstat3> {
        let vol = Path::new(&st.dev);
        let cluster = u64::from(st.fs.volume_info().map_err(err)?.cluster_size).max(1);
        let mut size = st.fs.stat(path).map_err(err)?.size;
        let mut step = to.saturating_sub(size);
        while size < to {
            let next = to.min(size + step);
            match fs_ntfs::write::grow_nonresident(vol, path, next) {
                Ok(_) => {
                    size = next;
                    step = step.saturating_mul(2);
                }
                Err(e) if e.kind() == fs_ntfs::error::Kind::NoSpace && step > cluster => step = (step / 2).max(cluster),
                Err(e) => return Err(err(e)),
            }
        }
        Ok(())
    }

    /// Small files are rewritten whole, so the engine can keep them inside
    /// their MFT record; this is the size below which that happens.
    const WHOLE: u64 = 64 << 10;

    fn write_data(&self, st: &mut State, id: u64, path: &str, offset: u64, data: &[u8]) -> Result<(), nfsstat3> {
        st.last_write = std::time::Instant::now();
        let real = st.fs.stat(path).map_err(err)?.size;
        let size = st.logical.get(&id).copied().unwrap_or(real);
        let end = offset + data.len() as u64;
        if end <= Self::WHOLE.max(size) && size <= Self::WHOLE || size == 0 {
            // Rewrite the whole (small) file: existing bytes, then the new ones.
            let mut whole = vec![0u8; size.max(end) as usize];
            let mut off = 0usize;
            while (off as u64) < size {
                let n = st.fs.read_file(path, off as u64, &mut whole[off..size as usize]).map_err(err)?;
                if n == 0 {
                    break;
                }
                off += n;
            }
            whole[offset as usize..end as usize].copy_from_slice(data);
            if size > 0 {
                st.fs.truncate(path, 0).map_err(err)?;
            }
            st.fs.write_file_contents(path, &whole).map_err(err)?;
            return Ok(());
        }
        if end > real {
            // Reserve ahead: double the file, at least 64 MB more. If free
            // space cannot hold that, take just what this write needs.
            let ahead = end.saturating_add(size.max(64 << 20));
            if Self::grow(st, path, ahead).is_err() {
                Self::grow(st, path, end)?;
            }
        }
        if end > real || st.logical.contains_key(&id) {
            st.logical.insert(id, size.max(end));
        }
        fs_ntfs::write::write_at(Path::new(&st.dev), path, offset, data).map_err(err)?;
        Ok(())
    }
}

#[async_trait]
impl NFSFileSystem for NtfsNfs {
    fn capabilities(&self) -> VFSCapabilities {
        if self.writable { VFSCapabilities::ReadWrite } else { VFSCapabilities::ReadOnly }
    }

    fn root_dir(&self) -> fileid3 {
        ROOT
    }

    fn id_to_fh(&self, id: fileid3) -> nfsserve::nfs::nfs_fh3 {
        let mut data = self.secret.to_le_bytes().to_vec();
        data.extend_from_slice(&id.to_le_bytes());
        nfsserve::nfs::nfs_fh3 { data }
    }

    fn fh_to_id(&self, fh: &nfsserve::nfs::nfs_fh3) -> Result<fileid3, nfsstat3> {
        if fh.data.len() != 16 {
            return Err(nfsstat3::NFS3ERR_BADHANDLE);
        }
        if fh.data[..8] != self.secret.to_le_bytes() {
            return Err(nfsstat3::NFS3ERR_STALE);
        }
        Ok(u64::from_le_bytes(fh.data[8..16].try_into().unwrap()))
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = name_of(filename)?;
        let mut st = self.st.lock().unwrap();
        if is_mac_clutter(&name) {
            return Self::find_virtual(&st, dirid, &name).ok_or(nfsstat3::NFS3ERR_NOENT);
        }
        if dirid >= VIRTUAL {
            return Err(nfsstat3::NFS3ERR_NOENT);
        }
        if name == "." {
            return Ok(dirid);
        }
        let dir = Self::path(&st, dirid)?;
        if name == ".." {
            let parent = dir.rsplit_once('/').map(|(p, _)| if p.is_empty() { "/" } else { p }).unwrap_or("/").to_string();
            return Ok(self.stat(&mut st, &parent)?.0);
        }
        Ok(self.stat(&mut st, &join(&dir, &name))?.0)
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        let mut st = self.st.lock().unwrap();
        if let Some(v) = st.virt.get(&id) {
            return Ok(self.virt_attr(id, v));
        }
        let path = Self::path(&st, id)?;
        Ok(self.stat(&mut st, &path)?.1)
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        let mut st = self.st.lock().unwrap();
        if let Some(v) = st.virt.get_mut(&id) {
            if let set_size3::size(n) = setattr.size {
                v.data.resize(n as usize, 0);
            }
            let v = st.virt.get(&id).unwrap();
            return Ok(self.virt_attr(id, v));
        }
        let path = Self::path(&st, id)?;
        let size_change = matches!(setattr.size, set_size3::size(_));
        let mtime_change = matches!(setattr.mtime, set_mtime::SET_TO_CLIENT_TIME(_));
        if size_change || mtime_change {
            self.rw()?;
        }
        if let set_size3::size(n) = setattr.size {
            // Give back any space reserved ahead first, so sizes are exact.
            if let Some(l) = st.logical.remove(&id) {
                st.fs.truncate(&path, l).map_err(err)?;
            }
            let size = st.fs.stat(&path).map_err(err)?.size;
            if n < size {
                st.fs.truncate(&path, n).map_err(err)?;
            } else if n > size {
                if n <= Self::WHOLE {
                    self.write_data(&mut st, id, &path, size, &vec![0u8; (n - size) as usize])?;
                } else {
                    Self::grow(&st, &path, n)?;
                }
            }
        }
        if let set_mtime::SET_TO_CLIENT_TIME(t) = setattr.mtime {
            let nt = (i64::from(t.seconds) + 11_644_473_600) as u64 * 10_000_000 + u64::from(t.nseconds) / 100;
            let times = fs_ntfs::write::FileTimes { modification: Some(nt), ..Default::default() };
            fs_ntfs::write::set_times(Path::new(&st.dev), &path, times).map_err(err)?;
        }
        Ok(self.stat(&mut st, &path)?.1)
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        let mut st = self.st.lock().unwrap();
        if let Some(v) = st.virt.get(&id) {
            let s = (offset as usize).min(v.data.len());
            let e = (s + count as usize).min(v.data.len());
            return Ok((v.data[s..e].to_vec(), e == v.data.len()));
        }
        let path = Self::path(&st, id)?;
        let real = st.fs.stat(&path).map_err(err)?.size;
        let size = st.logical.get(&id).copied().unwrap_or(real);
        if offset >= size {
            return Ok((Vec::new(), true));
        }
        let want = (size - offset).min(u64::from(count)) as usize;
        let mut buf = vec![0u8; want];
        let mut got = 0;
        while got < want {
            match st.fs.read_file(&path, offset + got as u64, &mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) => {
                    self.broken.store(true, Ordering::Relaxed);
                    return Err(err(e));
                }
            }
        }
        buf.truncate(got);
        let _ = &mut st;
        Ok((buf, offset + got as u64 >= size))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        let mut st = self.st.lock().unwrap();
        if let Some(v) = st.virt.get_mut(&id) {
            let end = offset as usize + data.len();
            if v.data.len() < end {
                v.data.resize(end, 0);
            }
            v.data[offset as usize..end].copy_from_slice(data);
            let v = st.virt.get(&id).unwrap();
            return Ok(self.virt_attr(id, v));
        }
        self.rw()?;
        let path = Self::path(&st, id)?;
        if let Err(e) = self.write_data(&mut st, id, &path, offset, data) {
            if matches!(e, nfsstat3::NFS3ERR_IO) {
                self.broken.store(true, Ordering::Relaxed);
            }
            return Err(e);
        }
        Ok(self.stat(&mut st, &path)?.1)
    }

    async fn create(&self, dirid: fileid3, filename: &filename3, _attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = name_of(filename)?;
        let mut st = self.st.lock().unwrap();
        if is_mac_clutter(&name) || dirid >= VIRTUAL {
            let id = match Self::find_virtual(&st, dirid, &name) {
                Some(id) => {
                    st.virt.get_mut(&id).unwrap().data.clear();
                    id
                }
                None => Self::new_virtual(&mut st, dirid, name, false),
            };
            let v = st.virt.get(&id).unwrap();
            return Ok((id, self.virt_attr(id, v)));
        }
        self.rw()?;
        let dir = Self::path(&st, dirid)?;
        let path = join(&dir, &name);
        match st.fs.stat(&path) {
            // NFS CREATE (unchecked) on an existing file truncates it.
            Ok(a) if a.file_type != FileType::Directory => {
                st.logical.remove(&a.file_record_number);
                st.fs.truncate(&path, 0).map_err(err)?;
            }
            Ok(_) => return Err(nfsstat3::NFS3ERR_ISDIR),
            Err(_) => {
                windows_name(&name)?;
                st.fs.create_file(&dir, &name).map_err(err)?;
            }
        }
        self.stat(&mut st, &path)
    }

    async fn create_exclusive(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = name_of(filename)?;
        let mut st = self.st.lock().unwrap();
        if is_mac_clutter(&name) || dirid >= VIRTUAL {
            if Self::find_virtual(&st, dirid, &name).is_some() {
                return Err(nfsstat3::NFS3ERR_EXIST);
            }
            return Ok(Self::new_virtual(&mut st, dirid, name, false));
        }
        self.rw()?;
        let dir = Self::path(&st, dirid)?;
        let path = join(&dir, &name);
        if st.fs.stat(&path).is_ok() {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }
        windows_name(&name)?;
        st.fs.create_file(&dir, &name).map_err(err)?;
        Ok(self.stat(&mut st, &path)?.0)
    }

    async fn mkdir(&self, dirid: fileid3, dirname: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = name_of(dirname)?;
        let mut st = self.st.lock().unwrap();
        if is_mac_clutter(&name) || dirid >= VIRTUAL {
            if Self::find_virtual(&st, dirid, &name).is_some() {
                return Err(nfsstat3::NFS3ERR_EXIST);
            }
            let id = Self::new_virtual(&mut st, dirid, name, true);
            let v = st.virt.get(&id).unwrap();
            return Ok((id, self.virt_attr(id, v)));
        }
        self.rw()?;
        let dir = Self::path(&st, dirid)?;
        if st.fs.stat(&join(&dir, &name)).is_err() {
            windows_name(&name)?;
        }
        st.fs.mkdir(&dir, &name).map_err(err)?;
        self.stat(&mut st, &join(&dir, &name))
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let name = name_of(filename)?;
        let mut st = self.st.lock().unwrap();
        if is_mac_clutter(&name) || dirid >= VIRTUAL {
            let id = Self::find_virtual(&st, dirid, &name).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            st.virt.retain(|k, v| *k != id && v.parent != id);
            return Ok(());
        }
        self.rw()?;
        let dir = Self::path(&st, dirid)?;
        let path = join(&dir, &name);
        let a = st.fs.stat(&path).map_err(err)?;
        if a.file_type == FileType::Directory {
            st.fs.rmdir(&path).map_err(err)?;
        } else {
            st.fs.unlink(&path).map_err(err)?;
        }
        st.paths.remove(&a.file_record_number);
        st.logical.remove(&a.file_record_number);
        Ok(())
    }

    async fn rename(&self, from_dirid: fileid3, from_filename: &filename3, to_dirid: fileid3, to_filename: &filename3) -> Result<(), nfsstat3> {
        let (from, to) = (name_of(from_filename)?, name_of(to_filename)?);
        let mut st = self.st.lock().unwrap();
        if is_mac_clutter(&from) || from_dirid >= VIRTUAL {
            let id = Self::find_virtual(&st, from_dirid, &from).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            if is_mac_clutter(&to) || to_dirid >= VIRTUAL {
                if let Some(old) = Self::find_virtual(&st, to_dirid, &to) {
                    st.virt.remove(&old);
                }
                let v = st.virt.get_mut(&id).unwrap();
                v.parent = to_dirid;
                v.name = to;
                return Ok(());
            }
            // An in-memory file given a real name: write it to the drive.
            self.rw()?;
            windows_name(&to)?;
            let data = st.virt.remove(&id).map(|v| v.data).unwrap_or_default();
            let dir = Self::path(&st, to_dirid)?;
            let path = join(&dir, &to);
            if st.fs.stat(&path).is_ok() {
                st.fs.unlink(&path).map_err(err)?;
            }
            st.fs.create_file(&dir, &to).map_err(err)?;
            if !data.is_empty() {
                st.fs.write_file_contents(&path, &data).map_err(err)?;
            }
            self.stat(&mut st, &path)?;
            return Ok(());
        }
        self.rw()?;
        if is_mac_clutter(&to) {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        let from_dir = Self::path(&st, from_dirid)?;
        let to_dir = Self::path(&st, to_dirid)?;
        let old = join(&from_dir, &from);
        let new = join(&to_dir, &to);
        if old == new {
            return Ok(());
        }
        windows_name(&to)?;
        // NFS rename replaces an existing target, as POSIX rename does.
        if let Ok(a) = st.fs.stat(&new) {
            if a.file_type == FileType::Directory {
                st.fs.rmdir(&new).map_err(err)?;
            } else {
                st.fs.unlink(&new).map_err(err)?;
            }
            st.paths.remove(&a.file_record_number);
            st.logical.remove(&a.file_record_number);
        }
        if from_dir == to_dir {
            st.fs.rename(&old, &to).map_err(err)?;
        } else {
            st.fs.move_to(&old, &to_dir, &to).map_err(err)?;
        }
        // Keep every id under the old path pointing at its new path.
        let prefix = format!("{old}/");
        for p in st.paths.values_mut() {
            if *p == old {
                *p = new.clone();
            } else if let Some(rest) = p.strip_prefix(&prefix) {
                *p = format!("{new}/{rest}");
            }
        }
        Ok(())
    }

    async fn readdir(&self, dirid: fileid3, start_after: fileid3, max_entries: usize) -> Result<ReadDirResult, nfsstat3> {
        let mut st = self.st.lock().unwrap();
        if dirid >= VIRTUAL {
            return Ok(ReadDirResult { entries: Vec::new(), end: true });
        }
        let dir = Self::path(&st, dirid)?;
        let mut list = crate::rust_engine::visible_entries(st.fs.read_dir(&dir).map_err(err)?, &dir);
        list.retain(|e| !is_mac_clutter(&e.name));
        let mut entries = Vec::new();
        let mut rest = list.iter().filter(|e| e.file_record_number > start_after).peekable();
        while let Some(e) = rest.next() {
            let path = join(&dir, &e.name);
            let Ok((id, attr)) = self.stat(&mut st, &path) else { continue };
            entries.push(DirEntry { fileid: id, name: e.name.as_bytes().into(), attr });
            if entries.len() >= max_entries {
                break;
            }
        }
        let end = rest.peek().is_none();
        Ok(ReadDirResult { entries, end })
    }

    async fn symlink(&self, _dirid: fileid3, _linkname: &filename3, _symlink: &nfspath3, _attr: &sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }

    async fn readlink(&self, _id: fileid3) -> Result<nfspath3, nfsstat3> {
        Err(nfsstat3::NFS3ERR_NOTSUPP)
    }
}

/// The uid and gid files are shown as owned by: the invoking user under sudo.
fn owner() -> (u32, u32) {
    let env = |k: &str| std::env::var(k).ok().and_then(|v| v.parse().ok());
    match (env("SUDO_UID"), env("SUDO_GID")) {
        (Some(u), Some(g)) => (u, g),
        _ => unsafe { (libc::getuid(), libc::getgid()) },
    }
}

/// The system's `mount`. By full path on a Mac, where sudo keeps the user's own PATH.
const MOUNT: &str = if cfg!(target_os = "macos") { "/sbin/mount" } else { "mount" };

/// Make the folder to mount on, if it is not there: whether this made it, and its real path
/// (`mount` lists /tmp as /private/tmp on a Mac). In the user's home it is made as them.
fn make_mount_point(mp: &Path) -> BoxResult<(bool, PathBuf)> {
    Ok(as_invoker(mp, || -> std::io::Result<_> {
        let made = !mp.exists();
        std::fs::create_dir_all(mp)?;
        Ok((made, mp.canonicalize()?))
    })??)
}

/// Give a mount point this process just made to the user, unless a link has taken its place.
fn give_mount_point(mp: &Path, (uid, gid): (u32, u32)) -> BoxResult<()> {
    use std::os::unix::fs::OpenOptionsExt;
    as_invoker(mp, || {
        let dir = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(mp)?;
        std::os::unix::fs::fchown(dir, Some(uid), Some(gid))
    })??;
    Ok(())
}

fn is_mounted(mountpoint: &Path) -> bool {
    let Ok(out) = std::process::Command::new(MOUNT).output() else { return false };
    let mp = mountpoint.to_string_lossy();
    String::from_utf8_lossy(&out.stdout).lines().any(|l| l.contains(&format!(" on {mp} ")) || l.ends_with(&format!(" on {mp}")))
}

fn unmount(mountpoint: &Path, force: bool) -> bool {
    let mut cmd = std::process::Command::new(if cfg!(target_os = "macos") { "/usr/sbin/diskutil" } else { "umount" });
    if cfg!(target_os = "macos") {
        cmd.arg("unmount");
        if force {
            cmd.arg("force");
        }
    } else if force {
        cmd.arg("-l");
    }
    cmd.arg(mountpoint).stdout(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
}

/// Linux has NTFS read-write in the kernel (ntfs3 since 5.15), so there the
/// system mounts the volume itself and ntfs-ai does not serve it.
#[cfg(target_os = "linux")]
pub fn mount(dev: &str, mountpoint: Option<&str>, writable: bool) -> BoxResult<()> {
    let label = Filesystem::mount(dev)?.volume_info()?.volume_name;
    let label = if label.trim().is_empty() { "NTFS".to_string() } else { label.replace('/', "") };
    let mp = mountpoint.map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/mnt").join(&label));
    as_invoker(&mp, || std::fs::create_dir_all(&mp))??;
    let (uid, gid) = owner();
    let mut opts = format!("uid={uid},gid={gid},iocharset=utf8");
    if !writable {
        opts.push_str(",ro");
    }
    let st = std::process::Command::new(MOUNT).args(["-t", "ntfs3", "-o", &opts, dev]).arg(&mp).status()?;
    if !st.success() {
        return Err(format!("the kernel's ntfs3 driver could not mount {dev} (run as root; check `modprobe ntfs3`)").into());
    }
    let how = if writable { "read-write" } else { "read-only" };
    out!("{label} is mounted {how} at {} by the kernel's NTFS driver; unmount with: sudo umount {}", mp.display(), mp.display());
    Ok(())
}

/// Serve `dev` and mount it at `mountpoint` (default: /Volumes/<label> as
/// root, else ~/NTFS/<label>). Returns when the volume is unmounted (Finder's
/// Eject, `umount`, Ctrl-C) or the drive goes away.
#[cfg(not(target_os = "linux"))]
pub fn mount(dev: &str, mountpoint: Option<&str>, writable: bool) -> BoxResult<()> {
    let fs = if writable { Filesystem::mount_rw(dev)? } else { Filesystem::mount(dev)? };
    let label = {
        let l = fs.volume_info()?.volume_name;
        let l: String = l.chars().filter(|c| !matches!(c, '/' | '\0')).collect();
        if l.trim().is_empty() { "NTFS".to_string() } else { l }
    };
    let mountpoint = match mountpoint {
        Some(m) => PathBuf::from(m),
        None if unsafe { libc::geteuid() } == 0 && cfg!(target_os = "macos") => PathBuf::from("/Volumes").join(&label),
        None => PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())).join("NTFS").join(&label),
    };
    let (made_dir, mountpoint) = make_mount_point(&mountpoint)?;
    if is_mounted(&mountpoint) {
        return Err(format!("{} already has something mounted on it", mountpoint.display()).into());
    }
    if made_dir {
        let _ = give_mount_point(&mountpoint, owner());
    }

    if writable {
        let mut io = fs_ntfs::fsck::PathIo::open(Path::new(dev))?;
        fs_ntfs::fsck::begin_write_session_io(&mut io)?;
    }
    let (uid, gid) = owner();
    let mut paths = HashMap::new();
    paths.insert(ROOT, "/".to_string());
    let state = Arc::new(Mutex::new(State {
        fs,
        dev: dev.to_string(),
        paths,
        virt: BTreeMap::new(),
        next_virt: 0,
        logical: HashMap::new(),
        last_write: std::time::Instant::now(),
    }));
    let server = NtfsNfs {
        st: state.clone(),
        writable,
        uid,
        gid,
        broken: AtomicBool::new(false),
        secret: {
            let mut b = [0u8; 8];
            File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b))?;
            u64::from_le_bytes(b)
        },
    };
    nfsserve::ALLOWED_UID.store(uid, Ordering::Relaxed);
    let result = serve(server, state.clone(), &mountpoint, writable, &label, dev);
    state.lock().unwrap().trim();
    if made_dir {
        let _ = as_invoker(&mountpoint, || std::fs::remove_dir(&mountpoint));
    }
    if writable {
        let path = Path::new(dev);
        let clean = fs_ntfs::block_io::PathIo::open_ro(path)
            .ok()
            .and_then(|mut ro| fs_ntfs::fsck::check_io(&mut ro).ok())
            .is_some_and(|r| r.findings.is_empty());
        if clean {
            let mut io = fs_ntfs::fsck::PathIo::open(path)?;
            fs_ntfs::fsck::end_write_session_io(&mut io)?;
            out!("unmounted {label}; the drive checks clean and is safe to unplug");
        } else {
            eprintln!("ntfs-ai: the volume stays marked for a full check: run chkdsk on Windows before writing to it again");
        }
    } else {
        out!("unmounted {label}");
    }
    result
}

fn serve(server: NtfsNfs, state: Arc<Mutex<State>>, mountpoint: &Path, writable: bool, label: &str, dev: &str) -> BoxResult<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let listener = NFSTcpListener::bind("127.0.0.1:0", server).await?;
        let port = listener.get_listen_port();
        let task = tokio::spawn(async move { listener.handle_forever().await });

        // Nothing on the drive runs with someone else's rights or acts as a device, even when
        // root does the mounting. nofollow: nor does a link that took the mount point's place
        // since lead root to mount elsewhere.
        let mut opts = format!("nosuid,nodev,vers=3,tcp,port={port},mountport={port},rsize=1048576,wsize=1048576,soft,intr,timeo=600,retrans=2");
        opts.push_str(if cfg!(target_os = "macos") { ",nolocks,locallocks,nofollow" } else { ",nolock" });
        if !writable {
            opts.push_str(",ro");
        }
        let status = tokio::task::spawn_blocking({
            let mp = mountpoint.to_path_buf();
            move || {
                let (prog, extra): (&str, &[&str]) = if cfg!(target_os = "macos") { ("/sbin/mount_nfs", &[]) } else { (MOUNT, &["-t", "nfs"]) };
                std::process::Command::new(prog).args(extra).args(["-o", &opts, "localhost:/"]).arg(&mp).status()
            }
        })
        .await??;
        if !status.success() {
            task.abort();
            return Err::<(), Box<dyn std::error::Error>>(format!("mounting at {} failed", mountpoint.display()).into());
        }
        let how = if writable { "read-write" } else { "read-only" };
        out!("{label} is mounted {how} at {}", mountpoint.display());
        out!("eject it in Finder, or press Ctrl-C, before unplugging the drive");

        let stop = Arc::new(AtomicU64::new(0));
        let stop2 = stop.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            stop2.store(1, Ordering::Relaxed);
        });
        #[cfg(unix)]
        {
            let stop3 = stop.clone();
            tokio::spawn(async move {
                if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                    s.recv().await;
                    stop3.store(1, Ordering::Relaxed);
                }
            });
        }
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            {
                let mut st = state.lock().unwrap();
                if !st.logical.is_empty() && st.last_write.elapsed() > std::time::Duration::from_secs(2) {
                    st.trim();
                }
            }
            if stop.load(Ordering::Relaxed) == 1 {
                let mp = mountpoint.to_path_buf();
                let ok = tokio::task::spawn_blocking(move || unmount(&mp, false)).await.unwrap_or(false);
                if !ok {
                    eprintln!("ntfs-ai: {} is busy; close what is using it, then eject it", mountpoint.display());
                    stop.store(0, Ordering::Relaxed);
                    continue;
                }
                break;
            }
            if !Path::new(dev).exists() {
                eprintln!("ntfs-ai: {dev} went away; unmounting");
                let mp = mountpoint.to_path_buf();
                let _ = tokio::task::spawn_blocking(move || unmount(&mp, true)).await;
                break;
            }
            let mp = mountpoint.to_path_buf();
            if !tokio::task::spawn_blocking(move || is_mounted(&mp)).await.unwrap_or(true) {
                break; // ejected in Finder or unmounted elsewhere
            }
        }
        task.abort();
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_makes_a_mount_point_in_the_home_folder_as_the_user() {
        let root = crate::invoker::sys::PretendRoot::new("mp");
        let mp = root.0.join("NTFS/OLD PC");
        assert_eq!(make_mount_point(&mp).unwrap(), (true, mp.clone()));
        give_mount_point(&mp, owner()).unwrap();
        assert_eq!(make_mount_point(&mp).unwrap(), (false, mp.clone()));
        // A link in its place is never given away.
        let link = root.0.join("link");
        root.open(|| std::os::unix::fs::symlink(&mp, &link)).unwrap();
        assert!(give_mount_point(&link, owner()).is_err());
        // Elsewhere (/Volumes) root works as itself.
        root.calls();
        let other = root.0.with_extension("mp");
        assert!(make_mount_point(&other).unwrap().0);
        std::fs::remove_dir(&other).unwrap();
        assert!(root.calls().is_empty());
    }
}
