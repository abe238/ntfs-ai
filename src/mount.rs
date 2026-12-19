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
//! On a Mac the server listens on a Unix socket and on no network port. The
//! socket is in a folder of mode 0700 made for this mount alone. A connection
//! is closed before a byte is read unless macOS itself says that root made it,
//! which the system's NFS client runs as (seen on macOS 27.2, mounted by a
//! normal user). So no program of this or another account reaches the server
//! unless it runs as root. Behind that, calls are still answered only for the
//! user who mounted the drive (or root), with file handles that carry a random
//! per-mount secret. Once mounted, the drive is a folder like any other: this
//! account's programs can read and change it there.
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
use fs_ntfs::error::Kind;
use fs_ntfs::facade::{Attr, Error, FileType, Filesystem};
use crate::invoker::as_invoker;
use nfsserve::nfs::{fattr3, fileid3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3, set_size3, set_mtime, specdata3};
#[cfg(any(test, not(target_os = "macos")))]
use nfsserve::tcp::{NFSTcp, NFSTcpListener};
use nfsserve::vfs::{DirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};
use unicode_normalization::UnicodeNormalization;

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

/// The root directory's MFT record number.
const ROOT: u64 = 5;
/// Ids from here to 1 << 48 are Finder's in-memory files, never on the drive:
/// no volume has this many records.
const VIRTUAL: u64 = 1 << 47;
/// The part of an id, and of a file reference on the drive, that is the record number.
const RECORD: u64 = (1 << 48) - 1;
/// The most one in-memory file may hold. Larger is refused as too big.
const VIRTUAL_MAX: u64 = 1 << 30;

/// Names Finder and Spotlight write for their own use. They stay in memory.
fn is_mac_clutter(name: &str) -> bool {
    name.starts_with("._")
        || matches!(
            name,
            ".DS_Store" | ".Trashes" | ".fseventsd" | ".Spotlight-V100" | ".TemporaryItems" | ".VolumeIcon.icns" | ".apdisk" | ".DocumentRevisions-V100"
        )
}

/// The id of the file or folder `a`: its record number, and above it the
/// record's sequence number, which is another for the next file in that record.
fn id_of(a: &Attr) -> u64 {
    id_of_reference(u64::from(a.sequence) << 48 | a.file_record_number)
}

/// The id of what a file reference on the drive names.
fn id_of_reference(r: u64) -> u64 {
    if r & RECORD == ROOT { ROOT } else { r }
}

fn is_virtual(id: u64) -> bool {
    id >> 47 == 1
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
    /// Id (see [`id_of`]) to path, for every id handed to the client.
    paths: HashMap<u64, String>,
    virt: BTreeMap<u64, Virtual>,
    next_virt: u64,
    /// Files given space ahead of their data, and the size their data has
    /// reached. Growing a file one NFS write (1 MB) at a time would interleave
    /// two files copied at once until one hit the engine's limit on pieces
    /// per file; reserving ahead keeps each in few pieces. The extra is
    /// trimmed when writes pause for two seconds and at eject. The size is
    /// here before any space is, and moves only once the data is written, so
    /// what a failed write leaves at the end is trimmed too.
    logical: HashMap<u64, u64>,
    last_write: std::time::Instant,
    /// The size of the volume and what was free of it, when that was counted,
    /// and how long the count took.
    space: Option<((u64, u64), std::time::Instant, std::time::Duration)>,
}

impl State {
    /// Give back the space reserved ahead of each file's data. What fails
    /// stays listed, and is tried again in a minute and at eject.
    fn trim(&mut self) {
        for (id, size) in self.logical.clone() {
            let done = match self.paths.get(&id) {
                Some(path) => self.cut(id, path, size),
                None => Err("its path is not known".to_string().into()),
            };
            match done {
                Ok(()) => {
                    self.logical.remove(&id);
                }
                Err(e) => {
                    eprintln!("ntfs-ai mount: trimming {}: {e}", self.called(id));
                    self.last_write = std::time::Instant::now() + std::time::Duration::from_secs(60);
                }
            }
        }
    }

    /// Cut the file `id` at `path` to `size` bytes if it is longer.
    fn cut(&self, id: u64, path: &str, size: u64) -> Result<(), Error> {
        let a = self.fs.stat(path)?;
        if id_of(&a) != id {
            return Err(format!("{path} is now another file").into());
        }
        if a.size > size {
            self.fs.truncate(path, size)?;
        }
        Ok(())
    }

    /// What to call the file `id` in a message.
    fn called(&self, id: u64) -> String {
        self.paths.get(&id).cloned().unwrap_or_else(|| format!("file number {}", id & RECORD))
    }
}

/// Entries in the order they are listed, each with its place: from its record
/// number and its name, so that it keeps its place whatever comes or goes
/// around it. Two names of one record that come out the same (one chance in
/// 2^30) are told apart by their order.
fn cookies(list: Vec<fs_ntfs::facade::DirEntry>) -> Vec<(u64, fs_ntfs::facade::DirEntry)> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut list: Vec<_> = list
        .into_iter()
        .map(|e| {
            let mut h = DefaultHasher::new();
            e.name.hash(&mut h);
            ((e.file_record_number & 0xFFFF_FFFF) << 31 | h.finish() >> 34, e)
        })
        .collect();
    list.sort_by(|a, b| (a.0, &a.1.name).cmp(&(b.0, &b.1.name)));
    let mut last = 0;
    for (cookie, _) in &mut list {
        *cookie = (*cookie).max(last + 1);
        last = *cookie;
    }
    list
}

pub struct NtfsNfs {
    st: Arc<Mutex<State>>,
    writable: bool,
    uid: u32,
    gid: u32,
    /// A rename left two files where one should be. Errors of the drive itself
    /// are in its [`fs_ntfs::block_io::Pin`].
    broken: Arc<AtomicBool>,
    /// Something may have changed on the drive since its free space was counted.
    changed: AtomicBool,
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

/// The name in `dir` on the drive that `asked` stands for: the spelling that is there, or the
/// composed one for a name that is not. A drive can hold an accented name in letters and accents
/// apart, which the composed spelling does not find, or both as two files. Programs on a Mac use
/// the two spellings as one name, so `change` refuses when there are two: it could take the wrong one.
fn spelled(st: &State, dir: &str, asked: &filename3, change: bool) -> Result<String, nfsstat3> {
    let name = name_of(asked)?;
    if name.is_ascii() {
        return Ok(name);
    }
    let raw = std::str::from_utf8(asked).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
    let mut there: Vec<String> = Vec::new();
    for s in [raw.to_string(), name.clone(), name.nfd().collect()] {
        if !there.contains(&s) && NtfsNfs::look(st, &join(dir, &s))?.is_some() {
            there.push(s);
        }
    }
    if change && there.len() > 1 {
        eprintln!("ntfs-ai mount: {dir} holds two files named {name}, spelled differently inside; nothing was changed. Rename one on a Windows PC");
        return Err(nfsstat3::NFS3ERR_ACCES);
    }
    Ok(there.into_iter().next().unwrap_or(name))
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

fn err(e: impl Into<Error>) -> nfsstat3 {
    let Error(message, kind) = e.into();
    match kind {
        Kind::NotFound => nfsstat3::NFS3ERR_NOENT,
        Kind::Exists => nfsstat3::NFS3ERR_EXIST,
        Kind::NotEmpty => nfsstat3::NFS3ERR_NOTEMPTY,
        Kind::NoSpace => nfsstat3::NFS3ERR_NOSPC,
        Kind::NotDirectory => nfsstat3::NFS3ERR_NOTDIR,
        Kind::IsDirectory => nfsstat3::NFS3ERR_ISDIR,
        Kind::Invalid => nfsstat3::NFS3ERR_INVAL,
        _ => {
            eprintln!("ntfs-ai mount: {message}");
            nfsstat3::NFS3ERR_IO
        }
    }
}

fn is_dir(a: &Attr) -> bool {
    a.mode & 0o170000 == 0o040000 // a junction too, whose file_type is its own
}

fn time(sec: i64, nsec: u32) -> nfstime3 {
    nfstime3 { seconds: sec.max(0) as u32, nseconds: nsec }
}

impl NtfsNfs {
    fn attr_of(&self, a: &Attr) -> fattr3 {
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
            fileid: a.file_record_number,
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

    /// Where the file or folder `id` is and what it is, if it is still there. Another
    /// file can have its path or its record by now: that is NFS3ERR_STALE, as is none.
    fn known(st: &State, id: u64) -> Result<(String, Attr), nfsstat3> {
        let path = st.paths.get(&id).ok_or(nfsstat3::NFS3ERR_STALE)?;
        match st.fs.stat(path).map_err(err) {
            Ok(a) if id_of(&a) == id => Ok((path.clone(), a)),
            Ok(_) | Err(nfsstat3::NFS3ERR_NOENT | nfsstat3::NFS3ERR_NOTDIR) => Err(nfsstat3::NFS3ERR_STALE),
            Err(e) => Err(e),
        }
    }

    fn path(st: &State, id: u64) -> Result<String, nfsstat3> {
        if id == ROOT { Ok("/".into()) } else { Ok(Self::known(st, id)?.0) }
    }

    fn stat(&self, st: &mut State, path: &str) -> Result<(u64, fattr3), nfsstat3> {
        let a = st.fs.stat(path).map_err(err)?;
        Ok(self.told(st, path, a))
    }

    /// The id and attributes to tell the client for `a`, which is at `path`.
    fn told(&self, st: &mut State, path: &str, mut a: Attr) -> (u64, fattr3) {
        let id = id_of(&a);
        st.paths.insert(id, path.to_string());
        if let Some(&n) = st.logical.get(&id) {
            a.size = n;
        }
        (id, self.attr_of(&a))
    }

    /// Every change to the drive asks this first.
    fn rw(&self) -> Result<(), nfsstat3> {
        self.changed.store(true, Ordering::Relaxed);
        if self.writable { Ok(()) } else { Err(nfsstat3::NFS3ERR_ROFS) }
    }

    /// Count the free clusters, which reads the whole bitmap. Space reserved ahead of
    /// a file's data is given back soon, and counts as free.
    fn count_space(st: &State) -> Result<(u64, u64), Error> {
        let info = st.fs.volume_info()?;
        let cluster = u64::from(info.cluster_size);
        let dev = Path::new(&st.dev);
        let free = fs_ntfs::bitmap::count_free(dev, &fs_ntfs::bitmap::locate_bitmap(dev)?)?;
        let ahead: u64 = st.logical.iter().filter_map(|(id, size)| Some(st.fs.stat(st.paths.get(id)?).ok()?.size.saturating_sub(*size))).sum();
        let total = info.total_clusters * cluster;
        Ok((total, (free * cluster + ahead / cluster * cluster).min(total)))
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
        let end = offset.checked_add(data.len() as u64).ok_or(nfsstat3::NFS3ERR_FBIG)?;
        let real = st.fs.stat(path).map_err(err)?.size;
        let size = st.logical.get(&id).copied().unwrap_or(real);
        if size <= Self::WHOLE && end <= Self::WHOLE || size == 0 && offset == 0 {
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
            st.logical.insert(id, size);
            st.fs.write_file_contents(path, &whole).map_err(err)?;
            st.logical.remove(&id);
            return Ok(());
        }
        if end > real {
            st.logical.insert(id, size);
            // Reserve ahead: double the file, at least 64 MB more. If free
            // space cannot hold that, take just what this write needs.
            let ahead = end.saturating_add(size.max(64 << 20));
            if Self::grow(st, path, ahead).is_err() {
                Self::grow(st, path, end)?;
            }
        }
        fs_ntfs::write::write_at(Path::new(&st.dev), path, offset, data).map_err(err)?;
        if let Some(reached) = st.logical.get_mut(&id) {
            *reached = size.max(end);
        }
        Ok(())
    }

    /// Make the file `n` bytes long, with zeros for what it did not have.
    fn set_size(&self, st: &mut State, id: u64, path: &str, n: u64) -> Result<(), nfsstat3> {
        let real = st.fs.stat(path).map_err(err)?.size;
        let size = st.logical.get(&id).copied().unwrap_or(real);
        // Give back any space reserved ahead first, so sizes are exact.
        let keep = n.min(size);
        if keep < real {
            st.fs.truncate(path, keep).map_err(err)?;
        }
        st.logical.remove(&id);
        if n > keep && n <= Self::WHOLE {
            self.write_data(st, id, path, keep, &vec![0u8; (n - keep) as usize])?;
        } else if n > keep {
            st.logical.insert(id, keep);
            Self::grow(st, path, n)?;
            st.logical.remove(&id);
        }
        Ok(())
    }

    /// The file or folder at `path`, or None if nothing has that name.
    fn look(st: &State, path: &str) -> Result<Option<Attr>, nfsstat3> {
        match st.fs.stat(path).map_err(err) {
            Ok(a) => Ok(Some(a)),
            Err(nfsstat3::NFS3ERR_NOENT) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Rename record `id` from `dir`/`from` to `to_dir`/`to`, where nothing is
    /// in the way, and every path known for it and for what is inside it.
    fn move_name(st: &mut State, id: u64, (dir, from): (&str, &str), (to_dir, to): (&str, &str)) -> Result<(), fs_ntfs::error::Error> {
        let (vol, old, new) = (Path::new(&st.dev), join(dir, from), join(to_dir, to));
        #[cfg(test)]
        tests::fail_move(&new)?;
        let res = if dir == to_dir { fs_ntfs::write::rename(vol, &old, to) } else { fs_ntfs::write::move_to(vol, &old, to_dir, to) };
        if let Err(e) = res {
            // The last step, the folder's new time, can fail with the rename done.
            let at = |path: &str| st.fs.stat(path).is_ok_and(|a| id_of(&a) == id);
            if at(&old) || !at(&new) {
                return Err(e);
            }
            eprintln!("ntfs-ai mount: {old} is now {new}, but: {e}");
        }
        st.paths.insert(id, new.clone());
        // Keep every id under the old path pointing at its new path.
        let prefix = format!("{old}/");
        for p in st.paths.values_mut() {
            if let Some(rest) = p.strip_prefix(&prefix) {
                *p = format!("{new}/{rest}");
            }
        }
        Ok(())
    }

    /// A free name in folder `dir` to stand in for `name` there. As long as
    /// `name`, since a small file that fills its record has no room for a longer.
    fn spare_name(st: &State, dir: &str, what: &str, name: &str) -> Result<String, nfsstat3> {
        let len = name.encode_utf16().count();
        for n in 0..1000 {
            let (stem, n) = (format!(".ntfs-ai-{what}-{}-", std::process::id()), n.to_string());
            let spare = match len.checked_sub(n.len()) {
                Some(room) => format!("{stem:-<room$.room$}{n}"),
                None => stem + &n,
            };
            if Self::look(st, &join(dir, &spare))?.is_none() {
                return Ok(spare);
            }
        }
        Err(nfsstat3::NFS3ERR_EXIST)
    }

    /// What a rename to `path` would replace, refused if it may not be.
    fn replaceable(st: &State, path: &str, by_dir: bool) -> Result<Option<Attr>, nfsstat3> {
        let Some(a) = Self::look(st, path)? else { return Ok(None) };
        match (by_dir, is_dir(&a)) {
            (false, true) => Err(nfsstat3::NFS3ERR_ISDIR),
            (true, false) => Err(nfsstat3::NFS3ERR_NOTDIR),
            (true, true) if st.fs.read_dir(path).map_err(err)?.iter().any(|e| e.name != "." && e.name != "..") => Err(nfsstat3::NFS3ERR_NOTEMPTY),
            _ => Ok(Some(a)),
        }
    }

    /// Rename record `id` to `to_dir`/`to`, replacing `target`, what
    /// [`Self::replaceable`] found there. The target is set aside, not removed,
    /// until the new file has its name, and put back if it does not get it.
    fn move_over(&self, st: &mut State, id: u64, from: (&str, &str), (to_dir, to): (&str, &str), target: Option<Attr>) -> Result<(), nfsstat3> {
        let Some(target) = target else {
            return Self::move_name(st, id, from, (to_dir, to)).map_err(err);
        };
        let new = join(to_dir, to);
        let aside = Self::spare_name(st, to_dir, "old", to)?;
        let kept = join(to_dir, &aside);
        Self::move_name(st, id_of(&target), (to_dir, to), (to_dir, &aside)).map_err(err)?;
        if let Err(e) = Self::move_name(st, id, from, (to_dir, to)) {
            if let Err(back) = Self::move_name(st, id_of(&target), (to_dir, &aside), (to_dir, to)) {
                eprintln!("ntfs-ai mount: renaming {} to {new} failed, and the file that was {new} is now {kept}: {back}", join(from.0, from.1));
                self.broken.store(true, Ordering::Relaxed);
            }
            return Err(err(e));
        }
        if let Err(e) = Self::remove_name(st, &kept, &target) {
            eprintln!("ntfs-ai mount: {new} was replaced, but the file it replaced is still there as {kept}: {e}");
            self.broken.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Remove the name `path` of the file or folder `a`. A file with another
    /// name (a hard link) lives on, and its id goes on working by that name.
    fn remove_name(st: &mut State, path: &str, a: &Attr) -> Result<(), fs_ntfs::facade::Error> {
        let id = id_of(a);
        let mut others = Vec::new();
        if a.link_count > 1 {
            const DOS: u8 = 2; // the 8.3 alias of another name
            others.extend(st.paths.get(&id).cloned());
            for n in fs_ntfs::write::read_file_names(Path::new(&st.dev), path).unwrap_or_default() {
                if n.namespace != DOS {
                    others.extend(st.paths.get(&id_of_reference(n.parent_reference)).map(|dir| join(dir, &n.name)));
                }
            }
            // No path to trim it by may be known once this one is gone.
            if let Some(&size) = st.logical.get(&id) {
                st.fs.truncate(path, size)?;
            }
        }
        st.fs.remove(path)?;
        st.paths.remove(&id);
        st.logical.remove(&id);
        if let Some(other) = others.into_iter().find(|p| st.fs.stat(p).is_ok_and(|a| id_of(&a) == id)) {
            st.paths.insert(id, other);
        }
        Ok(())
    }

    /// Write `data` to a new file in folder `dir`, under a name that stands in for `to`.
    fn write_spare(st: &State, dir: &str, to: &str, data: &[u8]) -> Result<(u64, String), nfsstat3> {
        let name = Self::spare_name(st, dir, "partial", to)?;
        let path = join(dir, &name);
        st.fs.create_file(dir, &name).map_err(err)?;
        let written = if data.is_empty() { Ok(()) } else { st.fs.write_file_contents(&path, data).map(drop) };
        match written.and_then(|()| st.fs.stat(&path)) {
            Ok(a) => Ok((id_of(&a), name)),
            Err(e) => {
                Self::drop_spare(st, &path);
                Err(err(e))
            }
        }
    }

    fn drop_spare(st: &State, path: &str) {
        if let Err(e) = st.fs.remove(path) {
            eprintln!("ntfs-ai mount: {path} is left over and can be deleted: {e}");
        }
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
        if name == "." {
            return Ok(dirid);
        }
        if let Some(v) = st.virt.get(&dirid) {
            return if name == ".." { Ok(v.parent) } else { Self::find_virtual(&st, dirid, &name).ok_or(nfsstat3::NFS3ERR_NOENT) };
        }
        let dir = Self::path(&st, dirid)?;
        if name == ".." {
            let parent = dir.rsplit_once('/').map(|(p, _)| if p.is_empty() { "/" } else { p }).unwrap_or("/").to_string();
            return Ok(self.stat(&mut st, &parent)?.0);
        }
        let name = spelled(&st, &dir, filename, false)?;
        Ok(self.stat(&mut st, &join(&dir, &name))?.0)
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        let mut st = self.st.lock().unwrap();
        if let Some(v) = st.virt.get(&id) {
            return Ok(self.virt_attr(id, v));
        }
        let (path, a) = Self::known(&st, id)?;
        Ok(self.told(&mut st, &path, a).1)
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        let mut st = self.st.lock().unwrap();
        if let Some(v) = st.virt.get_mut(&id) {
            if let set_size3::size(n) = setattr.size {
                if n > VIRTUAL_MAX {
                    return Err(nfsstat3::NFS3ERR_FBIG);
                }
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
            self.set_size(&mut st, id, &path, n)?;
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
        let (path, a) = Self::known(&st, id)?;
        let size = st.logical.get(&id).copied().unwrap_or(a.size);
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
                Err(e) => return Err(err(e)),
            }
        }
        buf.truncate(got);
        let _ = &mut st;
        Ok((buf, offset + got as u64 >= size))
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        let mut st = self.st.lock().unwrap();
        if let Some(v) = st.virt.get_mut(&id) {
            let end = offset.checked_add(data.len() as u64).filter(|end| *end <= VIRTUAL_MAX).ok_or(nfsstat3::NFS3ERR_FBIG)? as usize;
            if v.data.len() < end {
                v.data.resize(end, 0);
            }
            v.data[offset as usize..end].copy_from_slice(data);
            let v = st.virt.get(&id).unwrap();
            return Ok(self.virt_attr(id, v));
        }
        self.rw()?;
        let path = Self::path(&st, id)?;
        self.write_data(&mut st, id, &path, offset, data)?;
        Ok(self.stat(&mut st, &path)?.1)
    }

    async fn create(&self, dirid: fileid3, filename: &filename3, attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = name_of(filename)?;
        let mut st = self.st.lock().unwrap();
        if is_mac_clutter(&name) || is_virtual(dirid) {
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
        let name = spelled(&st, &dir, filename, true)?;
        let path = join(&dir, &name);
        match Self::look(&st, &path)? {
            Some(a) if is_dir(&a) => return Err(nfsstat3::NFS3ERR_ISDIR),
            // NFS CREATE (unchecked) opens an existing file. It is cut only
            // when the call sets a size: a call sent again, after the file it
            // made was written to, must not empty it.
            Some(a) => {
                if let set_size3::size(n) = attr.size {
                    self.set_size(&mut st, id_of(&a), &path, n)?;
                }
            }
            None => {
                windows_name(&name)?;
                st.fs.create_file(&dir, &name).map_err(err)?;
            }
        }
        self.stat(&mut st, &path)
    }

    async fn create_exclusive(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = name_of(filename)?;
        let mut st = self.st.lock().unwrap();
        if is_mac_clutter(&name) || is_virtual(dirid) {
            if Self::find_virtual(&st, dirid, &name).is_some() {
                return Err(nfsstat3::NFS3ERR_EXIST);
            }
            return Ok(Self::new_virtual(&mut st, dirid, name, false));
        }
        self.rw()?;
        let dir = Self::path(&st, dirid)?;
        let name = spelled(&st, &dir, filename, true)?;
        let path = join(&dir, &name);
        if Self::look(&st, &path)?.is_some() {
            return Err(nfsstat3::NFS3ERR_EXIST);
        }
        windows_name(&name)?;
        st.fs.create_file(&dir, &name).map_err(err)?;
        Ok(self.stat(&mut st, &path)?.0)
    }

    async fn mkdir(&self, dirid: fileid3, dirname: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        let name = name_of(dirname)?;
        let mut st = self.st.lock().unwrap();
        if is_mac_clutter(&name) || is_virtual(dirid) {
            if Self::find_virtual(&st, dirid, &name).is_some() {
                return Err(nfsstat3::NFS3ERR_EXIST);
            }
            let id = Self::new_virtual(&mut st, dirid, name, true);
            let v = st.virt.get(&id).unwrap();
            return Ok((id, self.virt_attr(id, v)));
        }
        self.rw()?;
        let dir = Self::path(&st, dirid)?;
        let name = spelled(&st, &dir, dirname, true)?;
        if Self::look(&st, &join(&dir, &name))?.is_none() {
            windows_name(&name)?;
        }
        st.fs.mkdir(&dir, &name).map_err(err)?;
        self.stat(&mut st, &join(&dir, &name))
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        let name = name_of(filename)?;
        let mut st = self.st.lock().unwrap();
        if is_mac_clutter(&name) || is_virtual(dirid) {
            let id = Self::find_virtual(&st, dirid, &name).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            st.virt.retain(|k, v| *k != id && v.parent != id);
            return Ok(());
        }
        self.rw()?;
        let dir = Self::path(&st, dirid)?;
        let name = spelled(&st, &dir, filename, true)?;
        let path = join(&dir, &name);
        let a = st.fs.stat(&path).map_err(err)?;
        Self::remove_name(&mut st, &path, &a).map_err(err)
    }

    async fn rename(&self, from_dirid: fileid3, from_filename: &filename3, to_dirid: fileid3, to_filename: &filename3) -> Result<(), nfsstat3> {
        let (from, to) = (name_of(from_filename)?, name_of(to_filename)?);
        let mut st = self.st.lock().unwrap();
        if is_mac_clutter(&from) || is_virtual(from_dirid) {
            let id = Self::find_virtual(&st, from_dirid, &from).ok_or(nfsstat3::NFS3ERR_NOENT)?;
            if is_mac_clutter(&to) || is_virtual(to_dirid) {
                if let Some(old) = Self::find_virtual(&st, to_dirid, &to).filter(|old| *old != id) {
                    st.virt.remove(&old);
                }
                let v = st.virt.get_mut(&id).unwrap();
                v.parent = to_dirid;
                v.name = to;
                return Ok(());
            }
            // An in-memory file given a real name: write it to the drive.
            self.rw()?;
            if st.virt[&id].dir {
                return Err(nfsstat3::NFS3ERR_NOTSUPP); // what is inside it would be lost
            }
            windows_name(&to)?;
            let dir = Self::path(&st, to_dirid)?;
            let to = spelled(&st, &dir, to_filename, true)?;
            let target = Self::replaceable(&st, &join(&dir, &to), false)?;
            let was = target.as_ref().map(id_of);
            let (new_id, spare) = Self::write_spare(&st, &dir, &to, &st.virt[&id].data)?;
            if let Err(e) = self.move_over(&mut st, new_id, (&dir, &spare), (&dir, &to), target) {
                // The data is still in memory, so this copy goes, unless the
                // file it was to replace could not be put back.
                if Self::look(&st, &join(&dir, &to)).is_ok_and(|a| a.as_ref().map(id_of) == was) {
                    Self::drop_spare(&st, &join(&dir, &spare));
                }
                return Err(e);
            }
            st.virt.remove(&id);
            return Ok(());
        }
        self.rw()?;
        if is_mac_clutter(&to) {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        let from_dir = Self::path(&st, from_dirid)?;
        let to_dir = Self::path(&st, to_dirid)?;
        let (from, to) = (spelled(&st, &from_dir, from_filename, true)?, spelled(&st, &to_dir, to_filename, true)?);
        let old = join(&from_dir, &from);
        let new = join(&to_dir, &to);
        let a = st.fs.stat(&old).map_err(err)?;
        if old == new {
            return Ok(());
        }
        windows_name(&to)?;
        let (id, from, to) = (id_of(&a), (from_dir.as_str(), from.as_str()), (to_dir.as_str(), to.as_str()));
        if Self::look(&st, &new)?.is_some_and(|t| id_of(&t) == id) {
            // The same name in other capitals, or another name (a hard link) of
            // the same file, which POSIX rename leaves as it is. The engine
            // tells them apart, by Windows' own table of capitals.
            if from_dir != to_dir {
                return Ok(());
            }
            return match Self::move_name(&mut st, id, from, to) {
                Err(e) if e.kind() == fs_ntfs::error::Kind::Exists => Ok(()),
                r => r.map_err(err),
            };
        }
        // NFS rename replaces an existing target, as POSIX rename does.
        let target = Self::replaceable(&st, &new, is_dir(&a))?;
        self.move_over(&mut st, id, from, to, target)
    }

    async fn readdir(&self, dirid: fileid3, start_after: fileid3, max_entries: usize) -> Result<ReadDirResult, nfsstat3> {
        let mut st = self.st.lock().unwrap();
        if is_virtual(dirid) {
            return Ok(ReadDirResult { entries: Vec::new(), end: true });
        }
        let dir = Self::path(&st, dirid)?;
        let mut list = st.fs.read_dir(&dir).map_err(err)?;
        list.retain(|e| e.name != "." && e.name != ".." && !(dirid == ROOT && e.file_record_number < 24) && !is_mac_clutter(&e.name));
        let mut entries = Vec::new();
        let mut rest = cookies(list).into_iter().filter(|(cookie, _)| *cookie > start_after).peekable();
        for (cookie, e) in rest.by_ref() {
            // One that cannot be read is listed, and gives its error when it is opened.
            let path = join(&dir, &e.name);
            let (fileid, attr) = match self.stat(&mut st, &path) {
                Ok((id, attr)) => (id, Some(attr)),
                Err(why) => {
                    eprintln!("ntfs-ai mount: {path} is in its folder but cannot be read ({why:?})");
                    (e.file_record_number, None)
                }
            };
            entries.push(DirEntry { fileid, name: e.name.as_bytes().into(), cookie, attr });
            if entries.len() >= max_entries {
                break;
            }
        }
        let end = rest.peek().is_none();
        Ok(ReadDirResult { entries, end })
    }

    /// Counted again after a change, but for no more than a twentieth of the time:
    /// the bitmap of a 4 TB drive is 128 MB, and nothing else is served meanwhile.
    async fn space(&self) -> Result<(u64, u64), nfsstat3> {
        let mut st = self.st.lock().unwrap();
        let changed = self.changed.load(Ordering::Relaxed);
        if let Some((space, ..)) = st.space.filter(|(_, when, took)| !changed || when.elapsed() < *took * 20) {
            return Ok(space);
        }
        self.changed.store(false, Ordering::Relaxed);
        let start = std::time::Instant::now();
        let space = Self::count_space(&st).map_err(err)?;
        st.space = Some((space, std::time::Instant::now(), start.elapsed()));
        Ok(space)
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
/// One that is there is used only if it is theirs or this process's, and empty. A link is not.
fn make_mount_point(mp: &Path) -> BoxResult<(bool, PathBuf)> {
    use std::os::unix::fs::MetadataExt;
    let owners = [unsafe { libc::geteuid() }, owner().0];
    Ok(as_invoker(mp, || -> std::io::Result<_> {
        let name = mp.file_name().ok_or_else(|| std::io::Error::other(format!("{} does not name a folder to mount on", mp.display())))?;
        let top = mp.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        std::fs::create_dir_all(top)?;
        let mp = top.canonicalize()?.join(name);
        let refused = |why: &str| Err(std::io::Error::other(format!("{} {why}", mp.display())));
        // Asked first: a mount whose server is gone would hang what looks into it.
        if is_mounted(&mp) {
            return refused("already has something mounted on it");
        }
        match std::fs::create_dir(&mp) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            made => return made.map(|()| (true, mp)),
        }
        let there = mp.symlink_metadata()?;
        if !there.is_dir() {
            return refused("is a link or a file; name a folder to mount on");
        }
        if !owners.contains(&there.uid()) {
            return refused("belongs to someone else; name another folder to mount on");
        }
        if std::fs::read_dir(&mp)?.any(|e| e.map_or(true, |e| !is_mac_clutter(&e.file_name().to_string_lossy()))) {
            return refused("is not empty; name another folder to mount on");
        }
        Ok((false, mp))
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

#[cfg(target_os = "macos")]
fn is_mounted(mountpoint: &Path) -> bool {
    let mp = mountpoint.to_string_lossy();
    let all = crate::drives::mounts();
    // A table without even the startup disk could not be read: nobody knows, so it still is.
    all.is_empty() || all.iter().any(|m| crate::drives::same_path(&m.on, &mp))
}

#[cfg(not(target_os = "macos"))]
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

/// Takes a mount away when the process that serves it dies. macOS does not by itself: a program
/// that was saving waited 20 minutes, and would have waited on, until somebody forced the unmount.
/// It is a shell that reads from a pipe only this process holds, so it wakes however this one ends.
/// macOS can refuse `umount` even to root, when the app behind it may not touch network volumes. `diskutil` may.
#[cfg(target_os = "macos")]
struct Watch(std::process::Child);

#[cfg(target_os = "macos")]
impl Watch {
    /// `source` is what the mount table calls the mount. It holds random digits, so nobody else's
    /// mount at the same place is ever taken for it.
    fn over(source: &str, mountpoint: &Path) -> std::io::Result<Watch> {
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;
        let script = r#"trap '' INT TERM HUP; read -r _
for i in 1 2 3 4 5; do /sbin/mount | /usr/bin/grep -qF "$1 on " || exit 0; /sbin/umount -f "$2" || /usr/sbin/diskutil unmount force "$2"; /bin/sleep 1; done"#;
        std::process::Command::new("/bin/sh")
            .args(["-c", script, "sh", source])
            .arg(mountpoint)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .current_dir("/")
            .process_group(0) // a Ctrl-C is for the mount, which unmounts by itself
            .spawn()
            .map(Watch)
    }
}

#[cfg(target_os = "macos")]
impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Linux has NTFS read-write in the kernel (ntfs3 since 5.15), so there the
/// system mounts the volume itself and ntfs-ai does not serve it.
#[cfg(target_os = "linux")]
pub fn mount(dev: &str, mountpoint: Option<&str>, writable: bool) -> BoxResult<()> {
    let label = Filesystem::mount(dev)?.volume_info()?.volume_name;
    let label = crate::drives::volume_dir_name(&label);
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
    let pin = crate::rust_engine::pin(dev, None)?;
    let fs = if writable { Filesystem::mount_rw(dev)? } else { Filesystem::mount(dev)? };
    let label = crate::drives::volume_dir_name(&fs.volume_info()?.volume_name);
    let mountpoint = match mountpoint {
        Some(m) => PathBuf::from(m),
        None if unsafe { libc::geteuid() } == 0 && cfg!(target_os = "macos") => PathBuf::from("/Volumes").join(&label),
        None => PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())).join("NTFS").join(&label),
    };
    let (made_dir, mountpoint) = make_mount_point(&mountpoint)?;
    if made_dir {
        let _ = give_mount_point(&mountpoint, owner());
    }

    let mut secret = [0u8; 8];
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut secret))?;
    if writable {
        crate::rust_engine::begin_write_session(dev, None)?;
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
        space: None,
    }));
    let broken = Arc::new(AtomicBool::new(false));
    let server = NtfsNfs {
        st: state.clone(),
        writable,
        uid,
        gid,
        broken: broken.clone(),
        changed: AtomicBool::new(false),
        secret: u64::from_le_bytes(secret),
    };
    nfsserve::ALLOWED_UID.store(uid, Ordering::Relaxed);
    let result = serve(server, state.clone(), &mountpoint, writable, &label, dev);
    if made_dir {
        let _ = as_invoker(&mountpoint, || std::fs::remove_dir(&mountpoint));
    }
    if writable {
        let trouble = broken.load(Ordering::Relaxed) || state.is_poisoned();
        let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
        match close_session(&mut st, &pin, trouble) {
            Ok(()) if result.is_ok() => out!("unmounted {label}; the drive checks clean and is safe to unplug"),
            Ok(()) => eprintln!("ntfs-ai: {label} is not mounted; the drive checks clean"),
            Err(why) => {
                for why in why {
                    eprintln!("ntfs-ai: {why}");
                }
                eprintln!("ntfs-ai: the volume stays marked for a full check: run chkdsk on Windows before writing to it again");
                result?;
                return Err(format!("{label} was not finished cleanly").into());
            }
        }
    } else {
        out!("unmounted {label}");
    }
    result
}

/// Finish what is left to write, flush and check the volume, and clear the mark
/// the session set. If any of that fails, or the drive failed or `trouble`
/// came up while it was mounted, the mark stays: the reasons are returned.
fn close_session(st: &mut State, pin: &fs_ntfs::block_io::Pin, trouble: bool) -> Result<(), Vec<String>> {
    let mut why = Vec::new();
    st.trim();
    if !st.logical.is_empty() {
        let mut names: Vec<_> = st.logical.keys().map(|id| st.called(*id)).collect();
        names.sort();
        why.push(format!("these files may have extra zeros at the end: {}", names.join(", ")));
    }
    let checked = || -> Result<bool, fs_ntfs::error::Error> {
        use fs_ntfs::block_io::BlockIo;
        let mut io = fs_ntfs::fsck::PathIo::open(Path::new(&st.dev))?;
        io.sync()?;
        let sound = fs_ntfs::fsck::check_io(&mut io)?.findings.is_empty();
        if sound && why.is_empty() && !trouble && !pin.failed() {
            fs_ntfs::fsck::end_write_session_io(&mut io)?;
        }
        Ok(sound)
    };
    match checked() {
        Ok(true) => {}
        Ok(false) => why.push("the check of the drive found problems".into()),
        Err(e) => why.push(format!("the drive could not be checked: {e}")),
    }
    if pin.failed() {
        why.push("the drive had errors while it was mounted, or another one took its place".into());
    } else if trouble {
        why.push("a change made while it was mounted did not finish".into());
    }
    if why.is_empty() { Ok(()) } else { Err(why) }
}

/// The first macOS that mounts for writing here. Its NFS client waits when a Unix socket is
/// full. The one in 13.0 to 13.2 gives up on that write, after the program that wrote was told
/// it went well, and throws the data away (Apple's NFS-209.40.5, `nfs_send` and
/// `nfs_buf_write_finish`; NFS-232.100.3 waits).
const WRITES_FROM: (u32, u32) = (13, 3);

/// Whether macOS `version` is new enough for that, or `None` if it is not a version.
fn writes_safely(version: &str) -> Option<bool> {
    let parts = version.trim().split('.').map(|p| p.parse().ok()).collect::<Option<Vec<u32>>>()?;
    Some((parts[0], parts.get(1).copied().unwrap_or(0)) >= WRITES_FROM)
}

/// Refuse a mount for writing where it could lose data. Asked before the drive is opened.
pub fn may_write() -> BoxResult<()> {
    #[cfg(target_os = "macos")]
    let version = unsafe {
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        let failed = libc::sysctlbyname(c"kern.osproductversion".as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) != 0;
        if failed { String::new() } else { String::from_utf8_lossy(&buf[..len]).trim_end_matches('\0').to_string() }
    };
    #[cfg(not(target_os = "macos"))]
    let version = format!("{}.{}", WRITES_FROM.0, WRITES_FROM.1);
    let (unread, free) = match writes_safely(&version) {
        Some(true) => return Ok(()),
        Some(false) => ("", " The update is free."),
        None => (", and this Mac's version could not be read", ""),
    };
    let message = format!("Writing in Finder needs macOS {}.{} or later, because earlier versions can lose data this way{unread}.{free} Opening the drive to read still works.", WRITES_FROM.0, WRITES_FROM.1);
    Err(Box::new(crate::ux::Coded { code: "macos_too_old", message }))
}

/// The socket behind a mount, in a folder made for it alone. Both go when this does. After a
/// crash or `kill -9` they stay: nothing answers there, and the next mount makes its own.
#[cfg(target_os = "macos")]
struct Door(PathBuf);

#[cfg(target_os = "macos")]
impl Door {
    fn open() -> BoxResult<(Door, tokio::net::UnixListener)> {
        let mut random = [0u8; 8];
        File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut random))?;
        Door::make(&Door::place()?, &format!("{}{:016x}", crate::drives::DOOR, u64::from_le_bytes(random)))
    }

    /// Where the folder goes. Not up to $TMPDIR or $HOME, and not in /tmp, which macOS cleans
    /// out while a mount may still need the socket to connect again.
    fn place() -> BoxResult<PathBuf> {
        if unsafe { libc::geteuid() } == 0 {
            // The group `daemon` may rename things here, so a program of that group could put a
            // server of its own in the socket's place. The system would turn to that one when it
            // connects again: it could show false files and keep what is written. It could not
            // reach the drive: ours still lets in nobody but root.
            return Ok("/private/var/run".into());
        }
        let mut buf = [0u8; 1024];
        let len = unsafe { libc::confstr(libc::_CS_DARWIN_USER_CACHE_DIR, buf.as_mut_ptr().cast(), buf.len()) };
        match buf.get(..len).and_then(|b| b.strip_suffix(b"\0")).filter(|b| !b.is_empty()) {
            Some(dir) => Ok(PathBuf::from(String::from_utf8_lossy(dir).into_owned()).canonicalize()?),
            None => Err("macOS did not name this account's cache folder, where the mount's socket goes".into()),
        }
    }

    /// Only ever in a folder this makes: one that is there, or a link, is an error.
    fn make(place: &Path, name: &str) -> BoxResult<(Door, tokio::net::UnixListener)> {
        use std::os::unix::{ffi::OsStrExt, fs::DirBuilderExt};
        let dir = place.join(name);
        let socket = dir.join("nfs");
        let len = socket.as_os_str().as_bytes().len();
        if len > 103 {
            return Err(format!("{} is too long a path for the mount's socket ({len} bytes; macOS takes 103)", socket.display()).into());
        }
        std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| format!("could not make {}: {e}", dir.display()))?;
        let door = Door(socket);
        let listener = tokio::net::UnixListener::bind(&door.0).map_err(|e| format!("could not make {}: {e}", door.0.display()))?;
        Ok((door, listener))
    }
}

#[cfg(target_os = "macos")]
impl Drop for Door {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = self.0.parent().map(std::fs::remove_dir);
    }
}

/// Serve whoever macOS says runs as `only`. The rest are closed before anything is read.
///
/// The listener stays open for as long as the drive is mounted, and a connection ends by a plain
/// close, never by `shutdown`. A test that called `shutdown` on them while the system's client
/// wrote left the kernel of macOS 27.2.1 stuck once, until a restart.
#[cfg(target_os = "macos")]
async fn answer(door: tokio::net::UnixListener, server: Arc<NtfsNfs>, only: u32) {
    let replies = Arc::new(nfsserve::replies::Replies::default());
    loop {
        match door.accept().await {
            Ok((client, _)) if client.peer_cred().is_ok_and(|p| p.uid() == only) => {
                tokio::spawn(nfsserve::tcp::serve_stream(client, server.clone(), replies.clone()));
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("ntfs-ai: could not accept a connection: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}

/// What to ask of the system's NFS client. Nothing on the drive runs with someone else's
/// rights or acts as a device, even when root does the mounting. nofollow: nor does a link
/// that took the mount point's place since lead root to mount elsewhere. `at` is the server's
/// socket on a Mac, where `ticotsord` stands for a Unix socket, and its port elsewhere.
fn options(at: &str, writable: bool) -> String {
    // A soft mount on a Mac gives up on a connection after 5 s without room to send, and can then
    // wait for good for a write it never sends again (NFS-343.100.5: `nfs_send` and
    // `nfs_request_timer`). A hard one waits 60 s and sends it. The drive may be that slow to wake.
    // deadtimeout: a server that is gone for good does not hold up programs for good.
    let proto = if cfg!(target_os = "macos") { "proto=ticotsord,hard,deadtimeout=300" } else { "tcp,soft,timeo=600,retrans=2" };
    let mut opts = format!("nosuid,nodev,vers=3,{proto},port={at},mountport={at},rsize=1048576,wsize=1048576,intr");
    opts.push_str(if cfg!(target_os = "macos") { ",nolocks,locallocks,nofollow" } else { ",nolock" });
    if !writable {
        opts.push_str(",ro");
    }
    opts
}

/// Was the drive pulled? macOS keeps the partition's own name in /dev for as long as this process
/// holds it open, and gives its number to no other disk until then. The whole disk's name goes at once.
fn gone(dev: &str) -> bool {
    let whole = crate::drives::parse::whole_disk(&dev.replacen("/dev/rdisk", "/dev/disk", 1));
    !Path::new(dev).exists() || whole.is_some_and(|w| !Path::new(&w).exists())
}

fn serve(server: NtfsNfs, state: Arc<Mutex<State>>, mountpoint: &Path, writable: bool, label: &str, dev: &str) -> BoxResult<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        // Heard from before the mount is there, so that one asked to stop meanwhile cleans up.
        let stop = Arc::new(AtomicU64::new(0));
        use tokio::signal::unix::{signal, SignalKind};
        let (mut int, mut term) = (signal(SignalKind::interrupt())?, signal(SignalKind::terminate())?);
        let stop2 = stop.clone();
        tokio::spawn(async move {
            while tokio::select! { s = int.recv() => s, s = term.recv() => s }.is_some() {
                stop2.store(1, Ordering::Relaxed);
            }
        });

        #[cfg(target_os = "macos")]
        let (task, at, source, _door) = {
            let (door, listener) = Door::open()?;
            let at = door.0.to_str().ok_or("the path of the mount's socket is not UTF-8")?.to_string();
            // Root: the system's NFS client connects as that, whoever mounts.
            (tokio::spawn(answer(listener, Arc::new(server), 0)), at.clone(), format!("<{at}>:/"), door)
        };
        #[cfg(not(target_os = "macos"))]
        let (task, at, source) = {
            let listener = NFSTcpListener::bind("127.0.0.1:0", server).await?;
            let port = listener.get_listen_port();
            (tokio::spawn(async move { listener.handle_forever().await }), port.to_string(), "localhost:/".to_string())
        };

        let opts = options(&at, writable);
        let status = tokio::task::spawn_blocking({
            let (mp, source) = (mountpoint.to_path_buf(), source.clone());
            move || {
                let (prog, extra): (&str, &[&str]) = if cfg!(target_os = "macos") { ("/sbin/mount_nfs", &[]) } else { (MOUNT, &["-t", "nfs"]) };
                std::process::Command::new(prog).args(extra).args(["-o", &opts, &source]).arg(&mp).status()
            }
        })
        .await??;
        if !status.success() {
            // Stopped with us by a Ctrl-C, it may have got as far as mounting.
            let mp = mountpoint.to_path_buf();
            let _ = tokio::task::spawn_blocking(move || is_mounted(&mp) && unmount(&mp, true)).await;
            task.abort();
            return Err::<(), Box<dyn std::error::Error>>(format!("mounting at {} failed", mountpoint.display()).into());
        }
        #[cfg(target_os = "macos")]
        let _watch = Watch::over(&source, mountpoint)
            .map_err(|e| eprintln!("ntfs-ai: could not start what takes the mount away after a crash: {e}"));
        let how = if writable { "read-write" } else { "read-only" };
        out!("{label} is mounted {how} at {}", mountpoint.display());
        out!("eject it in Finder, or press Ctrl-C, before unplugging the drive");

        loop {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            {
                let mut st = state.lock().unwrap();
                if !st.logical.is_empty() && st.last_write.elapsed() > std::time::Duration::from_secs(2) {
                    st.trim();
                }
            }
            if stop.swap(0, Ordering::Relaxed) == 1 {
                let mp = mountpoint.to_path_buf();
                let ok = tokio::task::spawn_blocking(move || unmount(&mp, false)).await.unwrap_or(false);
                if !ok {
                    eprintln!("ntfs-ai: {} is busy; close what is using it, then eject it", mountpoint.display());
                    continue;
                }
                break;
            }
            if gone(dev) {
                eprintln!("ntfs-ai: {dev} went away; unmounting");
                let mp = mountpoint.to_path_buf();
                let _ = tokio::task::spawn_blocking(move || unmount(&mp, true)).await;
                break;
            }
            let mp = mountpoint.to_path_buf();
            if task.is_finished() {
                let _ = tokio::task::spawn_blocking(move || unmount(&mp, true)).await;
                return Err("the server behind the mount stopped".into());
            }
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

    thread_local! {
        /// How many of the next renames on the drive work, then how many fail.
        static FAIL: std::cell::Cell<(u32, u32)> = const { std::cell::Cell::new((0, 0)) };
    }

    pub(super) fn fail_move(to: &str) -> Result<(), fs_ntfs::error::Error> {
        match FAIL.get() {
            (0, 0) => Ok(()),
            (0, n) => {
                FAIL.set((0, n - 1));
                Err(fs_ntfs::error::Error::io(format!("injected failure of a rename to {to}")))
            }
            (n, m) => {
                FAIL.set((n - 1, m));
                Ok(())
            }
        }
    }

    /// A server over a small volume of its own, called as the NFS client calls it.
    struct Vol {
        nfs: NtfsNfs,
        pin: fs_ntfs::block_io::Pin,
        image: PathBuf,
        rt: tokio::runtime::Runtime,
    }

    impl Drop for Vol {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.image);
        }
    }

    type Nfs<T> = Result<T, nfsstat3>;

    fn vol(name: &str) -> Vol {
        vol_of(name, 16 << 20)
    }

    fn vol_of(name: &str, size: u64) -> Vol {
        let image = std::env::temp_dir().join(format!("ntfs-ai-mount-{}-{name}.img", std::process::id()));
        File::create(&image).unwrap().set_len(size).unwrap();
        let mut io = fs_ntfs::fsck::PathIo::open(&image).unwrap();
        fs_ntfs::mkfs::format_filesystem(&mut io, size, 4096, 1024, Some("T"), Some(1)).unwrap();
        drop(io);
        let dev = image.to_str().unwrap().to_string();
        let state = State {
            fs: Filesystem::mount_rw(&dev).unwrap(),
            dev,
            paths: HashMap::from([(ROOT, "/".to_string())]),
            virt: BTreeMap::new(),
            next_virt: 0,
            logical: HashMap::new(),
            last_write: std::time::Instant::now(),
            space: None,
        };
        let nfs = NtfsNfs { st: Arc::new(Mutex::new(state)), writable: true, uid: 0, gid: 0, broken: Arc::default(), changed: AtomicBool::new(false), secret: 0 };
        Vol { nfs, pin: fs_ntfs::block_io::Pin::new(&image).unwrap(), image, rt: tokio::runtime::Builder::new_current_thread().build().unwrap() }
    }

    fn f(name: &str) -> filename3 {
        name.as_bytes().into()
    }

    impl Vol {
        fn id(&self, dir: u64, name: &str) -> Nfs<u64> {
            self.rt.block_on(self.nfs.lookup(dir, &f(name)))
        }
        fn file(&self, dir: u64, name: &str, data: &[u8]) -> u64 {
            let id = self.rt.block_on(self.nfs.create(dir, &f(name), sattr3::default())).unwrap().0;
            if !data.is_empty() {
                self.rt.block_on(self.nfs.write(id, 0, data)).unwrap();
            }
            id
        }
        fn dir(&self, dir: u64, name: &str) -> u64 {
            self.rt.block_on(self.nfs.mkdir(dir, &f(name))).unwrap().0
        }
        fn mv(&self, from: u64, old: &str, to: u64, new: &str) -> Nfs<()> {
            self.rt.block_on(self.nfs.rename(from, &f(old), to, &f(new)))
        }
        fn rm(&self, dir: u64, name: &str) -> Nfs<()> {
            self.rt.block_on(self.nfs.remove(dir, &f(name)))
        }
        fn read(&self, id: u64) -> Nfs<Vec<u8>> {
            self.rt.block_on(self.nfs.read(id, 0, 1 << 20)).map(|r| r.0)
        }
        fn link(&self, old: &str, dir: &str, name: &str) {
            let dev = self.nfs.st.lock().unwrap().dev.clone();
            fs_ntfs::write::link(Path::new(&dev), old, dir, name).unwrap();
        }
        /// What is stored in a folder, each name once, as it is spelled on the drive.
        fn ls(&self, dir: &str) -> Vec<String> {
            let mut l: Vec<_> = self.nfs.st.lock().unwrap().fs.read_dir(dir).unwrap().into_iter().map(|e| e.name).filter(|n| n != "." && n != "..").collect();
            l.retain(|n| !n.starts_with('$'));
            l.sort();
            l
        }
        #[track_caller]
        fn clean(&self) {
            let mut io = fs_ntfs::block_io::PathIo::open_ro(&self.image).unwrap();
            let r = fs_ntfs::fsck::check_io(&mut io).unwrap();
            assert!(r.findings.is_empty(), "{:?}", r.findings);
        }
        fn broken(&self) -> bool {
            self.nfs.broken.load(Ordering::Relaxed) || self.pin.failed()
        }
        fn write(&self, id: u64, at: u64, data: &[u8]) -> Nfs<()> {
            self.rt.block_on(self.nfs.write(id, at, data)).map(drop)
        }
        fn set_size(&self, id: u64, n: u64) -> Nfs<()> {
            let size = sattr3 { size: set_size3::size(n), ..Default::default() };
            self.rt.block_on(self.nfs.setattr(id, size)).map(drop)
        }
        fn size(&self, id: u64) -> u64 {
            self.rt.block_on(self.nfs.getattr(id)).unwrap().size
        }
        fn free(&self) -> u64 {
            self.nfs.st.lock().unwrap().fs.volume_stats().unwrap().free_clusters
        }
        fn trim(&self) {
            self.nfs.st.lock().unwrap().trim()
        }
        fn close(&self, trouble: bool) -> Result<(), Vec<String>> {
            close_session(&mut self.nfs.st.lock().unwrap(), &self.pin, trouble)
        }
    }

    #[test]
    fn a_rename_that_changes_only_capitals_keeps_the_file() {
        let v = vol("case");
        let a = v.file(ROOT, "photo.jpg", b"hello");
        v.mv(ROOT, "photo.jpg", ROOT, "Photo.jpg").unwrap();
        assert_eq!(v.ls("/"), ["Photo.jpg"]);
        assert_eq!(v.id(ROOT, "Photo.jpg").unwrap(), a);
        assert_eq!(v.read(a).unwrap(), b"hello");
        // A folder, empty or not, and what is inside it by its old id.
        let empty = v.dir(ROOT, "empty");
        v.mv(ROOT, "empty", ROOT, "Empty").unwrap();
        assert_eq!(v.id(ROOT, "Empty").unwrap(), empty);
        let d = v.dir(ROOT, "trip");
        let b = v.file(d, "b.txt", b"inside");
        v.mv(ROOT, "trip", ROOT, "TRIP").unwrap();
        assert_eq!(v.read(b).unwrap(), b"inside");
        // Letters beyond ASCII, as Windows folds them.
        let e = v.file(ROOT, "\u{e9}t\u{e9}.txt", b"summer");
        v.mv(ROOT, "\u{e9}t\u{e9}.txt", ROOT, "\u{c9}T\u{c9}.txt").unwrap();
        assert_eq!(v.read(e).unwrap(), b"summer");
        assert_eq!(v.ls("/"), ["Empty", "Photo.jpg", "TRIP", "\u{c9}T\u{c9}.txt"]);
        v.clean();
    }

    #[test]
    fn an_accented_name_is_found_however_the_drive_spells_it() {
        let v = vol("accents");
        let (whole, apart) = ("\u{e9}t\u{e9}.txt", "e\u{301}te\u{301}.txt");
        // As another program left it: letters and accents apart.
        v.nfs.st.lock().unwrap().fs.create_file("/", apart).unwrap();
        let a = v.id(ROOT, whole).unwrap();
        assert_eq!(v.id(ROOT, apart).unwrap(), a);
        v.write(a, 0, b"one").unwrap();
        assert_eq!(v.file(ROOT, whole, b""), a, "a create opens the one that is there");
        v.mv(ROOT, whole, ROOT, "x.txt").unwrap();
        assert_eq!(v.ls("/"), ["x.txt"]);
        // A new name is stored whole.
        v.mv(ROOT, "x.txt", ROOT, apart).unwrap();
        assert_eq!(v.ls("/"), [whole]);
        // Both at once: nobody knows which one is meant, so neither is changed.
        v.nfs.st.lock().unwrap().fs.create_file("/", apart).unwrap();
        assert!(v.id(ROOT, whole).is_ok());
        for name in [whole, apart] {
            assert!(v.rm(ROOT, name).is_err());
            assert!(v.mv(ROOT, name, ROOT, "y.txt").is_err());
        }
        assert_eq!(v.ls("/").len(), 2);
        assert_eq!(v.read(a).unwrap(), b"one");
        v.clean();
    }

    #[test]
    fn what_is_in_a_folder_kept_in_memory_is_found() {
        let v = vol("in-memory");
        let d = v.dir(ROOT, ".TemporaryItems");
        assert!(is_virtual(d));
        let inner = v.dir(d, "folders.501");
        let a = v.file(inner, "plain name", b"x");
        assert_eq!(v.id(d, "folders.501").unwrap(), inner);
        assert_eq!(v.id(inner, "plain name").unwrap(), a);
        assert_eq!((v.id(d, "..").unwrap(), v.id(inner, "..").unwrap()), (ROOT, d));
        assert!(v.id(d, "none").is_err());
        assert!(v.ls("/").is_empty());
    }

    #[test]
    fn a_rename_of_one_hard_link_onto_another_changes_nothing() {
        let v = vol("links");
        let a = v.file(ROOT, "a.txt", b"shared");
        let d = v.dir(ROOT, "d");
        v.link("/a.txt", "/", "b.txt");
        v.link("/a.txt", "/", "longer.txt");
        v.link("/a.txt", "/d", "c.txt");
        for (dir, to) in [(ROOT, "b.txt"), (ROOT, "longer.txt"), (d, "c.txt")] {
            v.mv(ROOT, "a.txt", dir, to).unwrap();
            assert_eq!(v.id(dir, to).unwrap(), a);
        }
        assert_eq!(v.ls("/"), ["a.txt", "b.txt", "d", "longer.txt"]);
        assert_eq!(v.ls("/d"), ["c.txt"]);
        // find, batch and windows-ready see every name too.
        let list = v.nfs.st.lock().unwrap().fs.read_dir("/").unwrap();
        let mut seen: Vec<_> = crate::rust_engine::visible_entries(list, "/").into_iter().map(|e| e.name).collect();
        seen.sort();
        assert_eq!(seen, ["a.txt", "b.txt", "d", "longer.txt"]);
        assert_eq!(v.read(a).unwrap(), b"shared");
        v.clean();
    }

    #[test]
    fn removing_one_hard_link_keeps_the_file_open_by_the_other() {
        let v = vol("rm-link");
        let a = v.file(ROOT, "a.txt", b"");
        // Larger than a small file, so space is reserved ahead of it.
        let data = vec![7u8; 200_000];
        v.rt.block_on(v.nfs.write(a, 0, &data)).unwrap();
        v.rt.block_on(v.nfs.write(a, data.len() as u64, &data)).unwrap();
        let d = v.dir(ROOT, "d");
        v.link("/a.txt", "/d", "b.txt");
        v.link("/a.txt", "/", "c.txt");
        v.rm(ROOT, "a.txt").unwrap();
        assert_eq!(v.rt.block_on(v.nfs.getattr(a)).unwrap().size, 400_000);
        assert_eq!(v.id(d, "b.txt").unwrap(), a);
        v.rm(d, "b.txt").unwrap();
        assert_eq!(v.read(a).unwrap().len(), 400_000);
        // Replacing one name by a rename keeps the other too.
        v.link("/c.txt", "/d", "b.txt");
        v.file(ROOT, "new", b"new");
        v.mv(ROOT, "new", d, "b.txt").unwrap();
        assert_eq!(v.read(a).unwrap().len(), 400_000);
        v.nfs.st.lock().unwrap().trim();
        assert_eq!(v.nfs.st.lock().unwrap().fs.stat("/c.txt").unwrap().size, 400_000);
        v.rm(ROOT, "c.txt").unwrap();
        assert!(matches!(v.read(a), Err(nfsstat3::NFS3ERR_STALE)));
        v.clean();
    }

    #[test]
    fn a_refused_rename_keeps_the_target() {
        let v = vol("refused");
        let a = v.file(ROOT, "a.txt", b"first");
        let b = v.file(ROOT, "b.txt", b"second");
        let d = v.dir(ROOT, "d");
        let full = v.dir(ROOT, "full");
        v.file(full, "x", b"x");
        assert!(matches!(v.mv(ROOT, "gone", ROOT, "b.txt"), Err(nfsstat3::NFS3ERR_NOENT)));
        assert!(matches!(v.mv(ROOT, "a.txt", ROOT, "d"), Err(nfsstat3::NFS3ERR_ISDIR)));
        assert!(matches!(v.mv(ROOT, "d", ROOT, "a.txt"), Err(nfsstat3::NFS3ERR_NOTDIR)));
        assert!(matches!(v.mv(ROOT, "d", ROOT, "full"), Err(nfsstat3::NFS3ERR_NOTEMPTY)));
        // The move itself is refused, after the target was set aside.
        let inside = v.dir(d, "inside");
        assert!(matches!(v.mv(ROOT, "d", d, "inside"), Err(nfsstat3::NFS3ERR_INVAL)));
        assert_eq!(v.id(d, "inside").unwrap(), inside);
        assert_eq!(v.ls("/d"), ["inside"]);
        assert_eq!(v.ls("/"), ["a.txt", "b.txt", "d", "full"]);
        assert_eq!((v.read(a).unwrap(), v.read(b).unwrap()), (b"first".to_vec(), b"second".to_vec()));
        assert!(!v.broken());
        v.clean();
    }

    /// The target is set aside, then the move fails, and then putting it back too.
    #[test]
    fn a_move_that_fails_puts_the_target_back_or_keeps_both() {
        for from_memory in [false, true] {
            let v = vol("inject");
            let tmp = v.dir(ROOT, ".TemporaryItems");
            let dir = if from_memory { tmp } else { ROOT };
            let a = v.file(dir, "a.txt", b"first");
            let b = v.file(ROOT, "b.txt", b"second");
            let d = v.dir(ROOT, "d");
            let e = v.dir(d, "e");
            let sorted = |extra: &str| {
                let mut l = vec!["a.txt".to_string(), "b.txt".into(), "d".into()];
                l.retain(|n| !(from_memory && n == "a.txt") && (extra.is_empty() || n != "b.txt"));
                l
            };
            FAIL.set((1, 1));
            assert!(v.mv(dir, "a.txt", ROOT, "b.txt").is_err());
            assert_eq!(v.id(ROOT, "b.txt").unwrap(), b);
            assert_eq!((v.read(a).unwrap(), v.read(b).unwrap()), (b"first".to_vec(), b"second".to_vec()));
            assert_eq!(v.ls("/"), sorted(""));
            assert!(!v.broken());
            v.clean();
            if !from_memory {
                // Folders.
                v.dir(ROOT, "e");
                FAIL.set((1, 1));
                assert!(v.mv(ROOT, "e", d, "e").is_err());
                assert_eq!(v.id(d, "e").unwrap(), e);
                v.rm(ROOT, "e").unwrap();
            }

            FAIL.set((1, 2));
            assert!(v.mv(dir, "a.txt", ROOT, "b.txt").is_err());
            assert!(v.broken());
            // Both are there, each still open by its id.
            assert_eq!((v.read(a).unwrap(), v.read(b).unwrap()), (b"first".to_vec(), b"second".to_vec()));
            let left = v.ls("/");
            assert_eq!(left.iter().filter(|n| n.starts_with(".ntf")).count(), if from_memory { 2 } else { 1 }, "{left:?}");
            assert!(sorted("aside").iter().all(|n| left.contains(n)), "{left:?}");
            v.clean();
        }
    }

    #[test]
    fn a_rename_replaces_a_file_or_an_empty_folder() {
        let v = vol("replace");
        let d = v.dir(ROOT, "d");
        for (dir, name) in [(ROOT, "b.txt"), (d, "b.txt")] {
            let a = v.file(ROOT, "a.txt", b"first");
            let b = v.file(dir, name, b"second");
            v.mv(ROOT, "a.txt", dir, name).unwrap();
            assert_eq!(v.id(dir, name).unwrap(), a);
            assert_eq!(v.read(a).unwrap(), b"first");
            assert!(matches!(v.read(b), Err(nfsstat3::NFS3ERR_STALE)));
        }
        let e = v.dir(ROOT, "e");
        let x = v.file(e, "x", b"x");
        v.mv(ROOT, "e", d, "e").unwrap();
        v.dir(ROOT, "e2");
        v.mv(d, "e", ROOT, "e2").unwrap();
        assert_eq!(v.read(x).unwrap(), b"x");
        assert_eq!(v.ls("/"), ["b.txt", "d", "e2"]);
        assert_eq!(v.ls("/d"), ["b.txt"]);
        v.clean();
    }

    #[test]
    fn a_file_saved_through_a_folder_in_memory_lands_whole_or_not_at_all() {
        let v = vol("virtual");
        let tmp = v.dir(ROOT, ".TemporaryItems");
        let old = v.file(ROOT, "doc.txt", b"old text");
        v.file(tmp, "doc.txt", b"new text");
        v.mv(tmp, "doc.txt", ROOT, "doc.txt").unwrap();
        let id = v.id(ROOT, "doc.txt").unwrap();
        assert_eq!(v.read(id).unwrap(), b"new text");
        assert!(id == old || v.read(old).is_err());
        assert!(v.id(tmp, "doc.txt").is_err());
        // Refused: the file in memory and the one on the drive both stay.
        v.dir(ROOT, "folder");
        let again = v.file(tmp, "again", b"more");
        assert!(matches!(v.mv(tmp, "again", ROOT, "folder"), Err(nfsstat3::NFS3ERR_ISDIR)));
        assert!(v.mv(tmp, "again", ROOT, "bad?").is_err());
        assert_eq!(v.read(again).unwrap(), b"more");
        // No room for it.
        let big = v.file(tmp, "big", &vec![1u8; 20 << 20]);
        assert!(v.mv(tmp, "big", ROOT, "doc.txt").is_err());
        assert_eq!(v.read(id).unwrap(), b"new text");
        assert_eq!(v.read(big).unwrap().len(), 1 << 20);
        // A folder in memory would lose what is in it.
        let dir = v.dir(tmp, "sub");
        assert!(matches!(v.mv(tmp, "sub", ROOT, "sub"), Err(nfsstat3::NFS3ERR_NOTSUPP)));
        assert!(v.rt.block_on(v.nfs.getattr(dir)).is_ok());
        assert_eq!(v.ls("/"), ["doc.txt", "folder"]);
        // Onto itself.
        v.mv(tmp, "again", tmp, "again").unwrap();
        assert_eq!(v.read(again).unwrap(), b"more");
        v.clean();
    }

    /// A small file lives in its record beside its name, so a longer name, even
    /// for a moment, may not fit.
    #[test]
    fn a_small_file_that_fills_its_record_can_be_replaced() {
        let v = vol("full-record");
        let tmp = v.dir(ROOT, ".TemporaryItems");
        for size in [640, 680, 700, 716, 740, 748] {
            for name in ["a", "ab.c", &"n".repeat(60)] {
                let source = "s".repeat(name.len());
                v.file(ROOT, name, &vec![1; size]);
                v.file(ROOT, &source, &vec![2; size]);
                v.mv(ROOT, &source, ROOT, name).unwrap_or_else(|e| panic!("{size} bytes onto {name}: {e:?}"));
                v.file(tmp, "x", &vec![3; size]);
                v.mv(tmp, "x", ROOT, name).unwrap_or_else(|e| panic!("{size} bytes from memory onto {name}: {e:?}"));
                assert_eq!(v.ls("/"), [name]);
                assert_eq!(v.read(v.id(ROOT, name).unwrap()).unwrap(), vec![3; size]);
                // The source's own new name may still not fit: refused, with both kept.
                v.file(ROOT, "s", &vec![2; size]);
                let moved = v.mv(ROOT, "s", ROOT, name).is_ok();
                assert_eq!(v.ls("/").len(), if moved { 1 } else { 2 });
                assert_eq!(v.read(v.id(ROOT, name).unwrap()).unwrap(), vec![if moved { 2 } else { 3 }; size]);
                assert!(!v.broken());
                let _ = v.rm(ROOT, "s");
                v.rm(ROOT, name).unwrap();
            }
        }
        v.clean();
    }

    #[test]
    fn writes_in_any_order_and_far_out_land_where_they_belong() {
        let v = vol("order");
        let free = v.free();
        let m = 1 << 20;
        // The client may send the second megabyte first.
        let a = v.file(ROOT, "a", b"");
        v.write(a, m, &vec![2; m as usize]).unwrap();
        v.write(a, 0, &vec![1; m as usize]).unwrap();
        assert_eq!(v.size(a), 2 * m);
        assert_eq!(v.read(a).unwrap(), vec![1; m as usize]);
        assert_eq!(v.rt.block_on(v.nfs.read(a, m, 1 << 20)).unwrap().0, vec![2; m as usize]);
        // The space reserved ahead of it is all this volume has.
        v.trim();
        // A small file, then past what is kept whole, then into its middle.
        let b = v.file(ROOT, "b", b"start");
        v.write(b, 100_000, b"end").unwrap();
        v.write(b, 50, b"middle").unwrap();
        let mut want = vec![0u8; 100_003];
        want[..5].copy_from_slice(b"start");
        want[50..56].copy_from_slice(b"middle");
        want[100_000..].copy_from_slice(b"end");
        assert_eq!(v.read(b).unwrap(), want);
        // Too far for the volume, or for any file: refused, and quickly.
        let c = v.file(ROOT, "c", b"");
        for id in [b, c] {
            let size = v.size(id);
            assert!(matches!(v.write(id, 1 << 40, b"x"), Err(nfsstat3::NFS3ERR_NOSPC)));
            assert!(matches!(v.write(id, u64::MAX, b"x"), Err(nfsstat3::NFS3ERR_FBIG)));
            assert!(matches!(v.set_size(id, 1 << 40), Err(nfsstat3::NFS3ERR_NOSPC)));
            assert_eq!(v.size(id), size);
            v.trim();
            assert_eq!(v.size(id), size);
        }
        assert_eq!(v.read(b).unwrap(), want);
        assert!(!v.broken(), "a full volume is no fault of the drive");
        for name in ["a", "b", "c"] {
            v.rm(ROOT, name).unwrap();
        }
        assert_eq!(v.free(), free);
        v.clean();
    }

    #[test]
    fn a_size_set_ahead_or_back_is_exact() {
        let v = vol("sizes");
        let a = v.file(ROOT, "a", b"");
        let mut want = vec![7u8; 300_000];
        v.write(a, 0, &want).unwrap();
        v.write(a, 300_000, &want).unwrap(); // space is now reserved ahead
        want.extend(vec![7u8; 300_000]);
        for n in [600_000, 500_000, 700_000, 70_000, 65_536, 65_000, 65_500, 10, 700, 0, 5, 900_000] {
            v.set_size(a, n).unwrap();
            want.resize(n as usize, 0);
            assert_eq!(v.size(a), n);
            assert!(v.read(a).unwrap() == want, "at {n}");
            assert_eq!(v.nfs.st.lock().unwrap().fs.stat("/a").unwrap().size, n);
        }
        assert!(v.nfs.st.lock().unwrap().logical.is_empty());
        v.clean();
    }

    #[test]
    fn create_empties_an_existing_file_only_when_told_to() {
        let v = vol("create");
        let a = v.file(ROOT, "a", b"kept");
        let create = |name: &str, size| v.rt.block_on(v.nfs.create(ROOT, &f(name), sattr3 { size, ..Default::default() })).map(|r| r.0);
        assert_eq!(create("a", set_size3::Void).unwrap(), a);
        assert_eq!(v.read(a).unwrap(), b"kept");
        assert_eq!(create("A", set_size3::size(2)).unwrap(), a);
        assert_eq!(v.read(a).unwrap(), b"ke");
        create("a", set_size3::size(0)).unwrap();
        assert_eq!(v.size(a), 0);
        v.dir(ROOT, "d");
        assert!(matches!(create("d", set_size3::size(0)), Err(nfsstat3::NFS3ERR_ISDIR)));
        assert!(matches!(v.rt.block_on(v.nfs.create_exclusive(ROOT, &f("a"))), Err(nfsstat3::NFS3ERR_EXIST)));
        assert!(matches!(v.rt.block_on(v.nfs.mkdir(ROOT, &f("a"))), Err(nfsstat3::NFS3ERR_EXIST)));
        v.clean();
    }

    /// The drive's name leads to another one for a while, as after a swap.
    #[test]
    fn what_fails_on_the_drive_is_remembered_and_told_at_the_end() {
        let _one = crate::rust_engine::ONE_SESSION.lock().unwrap_or_else(|p| p.into_inner());
        let v = vol("swap");
        let other = vol("other");
        // Another serial number than the fixed one of these volumes.
        use std::os::unix::fs::FileExt;
        File::options().write(true).open(&other.image).unwrap().write_all_at(&[9; 8], 0x48).unwrap();
        let theirs = std::fs::read(&other.image).unwrap();
        let dev = v.image.to_str().unwrap().to_string();
        let away = v.image.with_extension("away");

        // All well: the mark goes.
        crate::rust_engine::begin_write_session(&dev, None).unwrap();
        let a = v.file(ROOT, "a", b"");
        for i in 0..4 {
            v.write(a, i * 100_000, &vec![5; 100_000]).unwrap();
        }
        assert!(v.nfs.st.lock().unwrap().fs.stat("/a").unwrap().size > 400_000);
        assert!(matches!(v.mv(ROOT, "nothing", ROOT, "b"), Err(nfsstat3::NFS3ERR_NOENT)));
        assert_eq!(v.close(false), Ok(()));
        assert!(!fs_ntfs::fsck::is_dirty(&dev).unwrap());

        crate::rust_engine::begin_write_session(&dev, None).unwrap();
        v.write(a, 400_000, &vec![6; 100_000]).unwrap();
        let free = v.free();
        std::fs::rename(&v.image, &away).unwrap();
        std::fs::rename(&other.image, &v.image).unwrap();
        for at in [500_000, 10] {
            assert!(matches!(v.write(a, at, &vec![7; 100_000]), Err(nfsstat3::NFS3ERR_IO)));
        }
        assert!(matches!(v.rt.block_on(v.nfs.create_exclusive(ROOT, &f("a"))), Err(nfsstat3::NFS3ERR_IO)));
        assert!(matches!(v.rt.block_on(v.nfs.mkdir(ROOT, &f("new"))), Err(nfsstat3::NFS3ERR_IO)));
        v.trim();
        assert_eq!(v.nfs.st.lock().unwrap().logical, HashMap::from([(a, 500_000)]));
        assert!(v.nfs.st.lock().unwrap().last_write.elapsed().is_zero(), "tried again at once");
        let why = v.close(false).unwrap_err();
        assert!(why[0].ends_with("extra zeros at the end: /a") && why[1].contains("it is now another drive"), "{why:?}");
        assert_eq!(std::fs::read(&v.image).unwrap(), theirs);

        // Back again: the trim works, but the mark stays.
        std::fs::rename(&away, &v.image).unwrap();
        let why = v.close(false).unwrap_err();
        assert!(matches!(&why[..], [one] if one.contains("the drive had errors")), "{why:?}");
        assert!(v.free() > free);
        assert_eq!(v.size(a), 500_000);
        assert!(fs_ntfs::fsck::is_dirty(&dev).unwrap());
        v.clean();
    }

    #[test]
    fn a_rename_left_half_done_keeps_the_mark() {
        let _one = crate::rust_engine::ONE_SESSION.lock().unwrap_or_else(|p| p.into_inner());
        let v = vol("half");
        let dev = v.image.to_str().unwrap().to_string();
        crate::rust_engine::begin_write_session(&dev, None).unwrap();
        assert!(v.close(true).unwrap_err()[0].contains("did not finish"));
        assert!(fs_ntfs::fsck::is_dirty(&dev).unwrap());
        assert_eq!(v.close(false), Ok(()));
        assert!(!fs_ntfs::fsck::is_dirty(&dev).unwrap());
        v.clean();
    }

    /// The drive is full: a small file that can't grow keeps what it had.
    #[test]
    fn a_small_file_that_cannot_be_saved_keeps_its_content() {
        let v = vol("full");
        let (a, b) = (v.file(ROOT, "a", b"in the record"), v.file(ROOT, "b", &[7; 20_000]));
        let mut left = 16 << 20;
        for i in 0.. {
            let fill = v.file(ROOT, &format!("fill{i}"), b"");
            while left > 4096 && v.set_size(fill, left).is_err() {
                left /= 2;
            }
            if left <= 4096 {
                break;
            }
        }
        for i in 0.. {
            let one = v.file(ROOT, &format!("one{i}"), b"");
            if v.write(one, 0, &[1; 4096]).is_err() {
                break;
            }
        }
        assert!(matches!(v.write(a, 5, &[1; 9000]), Err(nfsstat3::NFS3ERR_NOSPC)));
        assert!(matches!(v.write(b, 19_000, &[1; 30_000]), Err(nfsstat3::NFS3ERR_NOSPC)));
        assert_eq!(v.read(a).unwrap(), b"in the record");
        assert_eq!(v.read(b).unwrap(), [7; 20_000]);
        assert!(!v.broken());
        v.clean();
    }

    /// Space is still reserved ahead of a file that is removed, replaced or
    /// moved: nothing is left to trim, or it is trimmed where it is now.
    #[test]
    fn files_gone_or_moved_before_the_trim_close_clean() {
        let _one = crate::rust_engine::ONE_SESSION.lock().unwrap_or_else(|p| p.into_inner());
        let v = vol("gone");
        let dev = v.image.to_str().unwrap().to_string();
        crate::rust_engine::begin_write_session(&dev, None).unwrap();
        let free = v.free();
        let ahead = |dir, name: &str| {
            let id = v.file(dir, name, b"");
            v.write(id, 0, &vec![1; 100_000]).unwrap();
            v.write(id, 100_000, &vec![2; 100_000]).unwrap();
            assert!(v.nfs.st.lock().unwrap().logical.contains_key(&id));
            id
        };
        ahead(ROOT, "removed");
        v.rm(ROOT, "removed").unwrap();
        ahead(ROOT, "replaced");
        v.file(ROOT, "new", b"new");
        v.mv(ROOT, "new", ROOT, "replaced").unwrap();
        v.trim();
        assert_eq!(free - v.free(), 0);
        let d = v.dir(ROOT, "d");
        let a = ahead(d, "a");
        v.mv(d, "a", d, "b").unwrap();
        v.mv(ROOT, "d", ROOT, "e").unwrap();
        assert_eq!(v.close(false), Ok(()));
        assert_eq!(v.nfs.st.lock().unwrap().fs.stat("/e/b").unwrap().size, 200_000);
        assert_eq!(v.size(a), 200_000);
        assert!(!fs_ntfs::fsck::is_dirty(&dev).unwrap());
        v.clean();
    }

    /// A SETATTR whose guard names another time changes nothing, and is
    /// answered once. Sent as the bytes a client sends.
    #[test]
    fn a_size_guarded_by_an_old_time_is_left_alone() {
        let v = vol("guard");
        let a = v.file(ROOT, "a", b"kept");
        let time = v.rt.block_on(v.nfs.getattr(a)).unwrap().ctime;
        let (fh, mut c) = (v.handle(a), Wire::connect(v.serve()));
        let mut setattr = |xid: u32, seconds: u32| {
            let mut args = fh.clone();
            // No mode, uid or gid; size 0; no times; the guard.
            args.extend([0, 0, 0, 1, 0, 0, 0, 0, 1, seconds, time.nseconds]);
            c.call(xid, 2, &args).unwrap()
        };
        const NOT_SYNC: u32 = 10_002;
        let stale = setattr(1, time.seconds + 1);
        // Replied, accepted, no verifier, success; the status; no attributes.
        assert_eq!(stale, [1, 1, 0, 0, 0, 0, NOT_SYNC, 0, 0]);
        assert_eq!(v.read(a).unwrap(), b"kept");
        let now = setattr(2, time.seconds);
        assert_eq!((now[0], now[6]), (2, 0));
        assert_eq!(v.read(a).unwrap(), b"");
        v.clean();
    }

    #[test]
    fn a_file_in_memory_has_a_size_limit() {
        let v = vol("cap");
        let tmp = v.dir(ROOT, ".TemporaryItems");
        let a = v.file(tmp, "a", b"data");
        for at in [1 << 40, u64::MAX - 1] {
            assert!(matches!(v.rt.block_on(v.nfs.write(a, at, b"xy")), Err(nfsstat3::NFS3ERR_FBIG)));
            let size = sattr3 { size: set_size3::size(at), ..Default::default() };
            assert!(matches!(v.rt.block_on(v.nfs.setattr(a, size)), Err(nfsstat3::NFS3ERR_FBIG)));
        }
        assert_eq!(v.read(a).unwrap(), b"data");
    }

    /// The NFS client's side of a connection, sending the bytes a client sends.
    struct Wire(File);

    fn words(bytes: &[u8]) -> Vec<u32> {
        bytes.chunks(4).map(|w| u32::from_be_bytes(w.try_into().unwrap())).collect()
    }

    impl Wire {
        fn connect(port: u16) -> Wire {
            Wire::over(std::net::TcpStream::connect(("127.0.0.1", port)).unwrap())
        }
        #[cfg(target_os = "macos")]
        fn enter(door: &Door) -> Wire {
            let c = std::os::unix::net::UnixStream::connect(&door.0).unwrap();
            // macOS refuses this once the server has hung up, which is what one test waits for.
            let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(3)));
            Wire(std::os::fd::OwnedFd::from(c).into())
        }
        /// From the port `from`.
        fn from_port(from: u16, port: u16) -> Wire {
            let c = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
                let s = tokio::net::TcpSocket::new_v4().unwrap();
                s.set_reuseaddr(true).unwrap();
                s.bind(([0, 0, 0, 0], from).into()).unwrap();
                s.connect(([127, 0, 0, 1], port).into()).await.unwrap().into_std().unwrap()
            });
            c.set_nonblocking(false).unwrap();
            // Cut when it is closed, so that the port is free again at once.
            use std::os::fd::AsRawFd;
            let cut = libc::linger { l_onoff: 1, l_linger: 0 };
            assert_eq!(unsafe { libc::setsockopt(c.as_raw_fd(), libc::SOL_SOCKET, libc::SO_LINGER, (&raw const cut).cast(), 8) }, 0);
            Wire::over(c)
        }
        fn over(c: std::net::TcpStream) -> Wire {
            c.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
            Wire(std::os::fd::OwnedFd::from(c).into())
        }
        fn call(&mut self, xid: u32, procedure: u32, args: &[u32]) -> std::io::Result<Vec<u32>> {
            use std::io::Write;
            let mut words_out = vec![xid, 0, 2, 100_003, 3, procedure, 0, 0, 0, 0];
            words_out.extend(args);
            let mut bytes = (0x8000_0000 | (words_out.len() as u32 * 4)).to_be_bytes().to_vec();
            bytes.extend(words_out.iter().flat_map(|w| w.to_be_bytes()));
            self.0.write_all(&bytes)?;
            let mut head = [0u8; 4];
            self.0.read_exact(&mut head)?;
            let mut body = vec![0u8; (u32::from_be_bytes(head) & 0x7FFF_FFFF) as usize];
            self.0.read_exact(&mut body)?;
            Ok(words(&body))
        }
        #[allow(clippy::type_complexity)]
        /// One page of a folder by READDIR (16) or READDIRPLUS (17): each entry's
        /// name, cookie and whether it came with attributes, and whether it was the last page.
        fn page(&mut self, procedure: u32, dir: &[u32], cookie: u64, count: u32) -> Result<(Vec<(String, u64, bool)>, bool), u32> {
            static XID: AtomicU64 = AtomicU64::new(1000);
            let mut args = dir.to_vec();
            args.extend([(cookie >> 32) as u32, cookie as u32, 0, 0, count]);
            if procedure == 17 {
                args.push(count);
            }
            let r = self.call(XID.fetch_add(1, Ordering::Relaxed) as u32, procedure, &args).unwrap();
            if r[6] != 0 {
                return Err(r[6]);
            }
            let mut at = 7;
            let mut next = |n: usize| {
                at += n;
                r[at - n..at].to_vec()
            };
            let attributes = |next: &mut dyn FnMut(usize) -> Vec<u32>| {
                let there = next(1)[0] == 1;
                next(if there { 21 } else { 0 });
                there
            };
            attributes(&mut next);
            next(2);
            let mut out = Vec::new();
            while next(1)[0] == 1 {
                next(2);
                let len = next(1)[0] as usize;
                let name: Vec<u8> = next(len.div_ceil(4)).iter().flat_map(|w| w.to_be_bytes()).take(len).collect();
                let cookie = next(2);
                let mut there = false;
                if procedure == 17 {
                    there = attributes(&mut next);
                    if next(1)[0] == 1 {
                        let len = next(1)[0] as usize;
                        next(len.div_ceil(4));
                    }
                }
                out.push((String::from_utf8(name).unwrap(), u64::from(cookie[0]) << 32 | u64::from(cookie[1]), there));
            }
            Ok((out, next(1)[0] == 1))
        }
        /// Every name in a folder, read in pages of `count` bytes, with `between` run after each page.
        fn list(&mut self, procedure: u32, dir: &[u32], count: u32, mut between: impl FnMut(usize)) -> Vec<String> {
            let (mut names, mut cookie) = (Vec::new(), 0);
            for page in 0..200 {
                let (entries, end) = self.page(procedure, dir, cookie, count).unwrap();
                assert!(end || !entries.is_empty(), "an empty page that is not the last");
                if let Some(last) = entries.last() {
                    cookie = last.1;
                }
                names.extend(entries.into_iter().map(|e| e.0));
                if end {
                    return names;
                }
                between(page);
            }
            panic!("the listing has no end");
        }
    }

    impl Vol {
        /// Serve this volume to NFS clients on a port of its own.
        fn serve(&self) -> u16 {
            self.serve_at(0).0
        }
        /// The same at `port`, until what this returns is called.
        fn serve_at(&self, port: u16) -> (u16, impl FnOnce()) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let listener = rt.block_on(NFSTcpListener::bind(&format!("127.0.0.1:{port}"), self.server())).unwrap();
            let port = listener.get_listen_port();
            (port, Vol::run(rt, async move { drop(listener.handle_forever().await) }))
        }
        /// The same behind `door`, for clients that run as `only`.
        #[cfg(target_os = "macos")]
        fn serve_behind(&self, door: &Door, only: u32) -> impl FnOnce() + use<> {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let _ = std::fs::remove_file(&door.0);
            let listener = rt.block_on(async { tokio::net::UnixListener::bind(&door.0) }).unwrap();
            Vol::run(rt, answer(listener, Arc::new(self.server()), only))
        }
        fn server(&self) -> NtfsNfs {
            NtfsNfs { st: self.nfs.st.clone(), writable: true, uid: 0, gid: 0, broken: self.nfs.broken.clone(), changed: AtomicBool::new(false), secret: 0 }
        }
        /// As `serve_behind`, for the system's client. The second closure closes every connection,
        /// whatever it is in the middle of, and says how many there were. The socket itself stays
        /// open, as it does for as long as a drive is mounted.
        #[cfg(target_os = "macos")]
        fn serve_and_cut(&self, door: &Door) -> (impl FnOnce() + use<>, impl Fn() -> u64 + use<>) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let _ = std::fs::remove_file(&door.0);
            let listener = rt.block_on(async { tokio::net::UnixListener::bind(&door.0) }).unwrap();
            let (server, asked, cut) = (Arc::new(self.server()), Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)));
            let (asked2, cut2) = (asked.clone(), cut.clone());
            let stop = Vol::run(rt, async move {
                let mut on = tokio::task::JoinSet::new();
                let replies = Arc::new(nfsserve::replies::Replies::default());
                loop {
                    tokio::select! {
                        Ok((client, _)) = listener.accept() => {
                            if client.peer_cred().is_ok_and(|p| p.uid() == 0) {
                                on.spawn(nfsserve::tcp::serve_stream(client, server.clone(), replies.clone()));
                            }
                        }
                        () = tokio::time::sleep(std::time::Duration::from_millis(5)) => {}
                    }
                    while on.try_join_next().is_some() {}
                    if asked.load(Ordering::Relaxed) {
                        cut.store(on.len() as u64, Ordering::Relaxed);
                        on.shutdown().await;
                        asked.store(false, Ordering::Release);
                    }
                }
            });
            (stop, move || {
                asked2.store(true, Ordering::Relaxed);
                while asked2.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                cut2.load(Ordering::Relaxed)
            })
        }
        /// `work` on a thread of its own, until what this returns is called.
        fn run(rt: tokio::runtime::Runtime, work: impl std::future::Future<Output = ()> + Send + 'static) -> impl FnOnce() {
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let server = std::thread::spawn(move || {
                rt.block_on(async {
                    tokio::spawn(work);
                    while !stopped.load(Ordering::Relaxed) {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                })
            });
            move || {
                stop.store(true, Ordering::Relaxed);
                server.join().unwrap();
            }
        }
        /// A file handle as it goes over the wire, its length first.
        fn handle(&self, id: u64) -> Vec<u32> {
            let fh = self.nfs.id_to_fh(id).data;
            std::iter::once(fh.len() as u32).chain(words(&fh)).collect()
        }
    }

    #[test]
    fn an_old_handle_never_reaches_the_file_that_took_its_record() {
        let v = vol("reuse");
        let d = v.dir(ROOT, "d");
        v.file(ROOT, "keep", b"keep");
        let record = |path: &str| v.nfs.st.lock().unwrap().fs.stat(path).unwrap().file_record_number;
        let old = v.file(ROOT, "old", b"old");
        let was = record("/old");
        v.rm(ROOT, "old").unwrap();
        let new = v.file(ROOT, "new", b"new");
        assert_eq!(record("/new"), was, "the record was not used again, so this shows nothing");
        assert!(matches!(v.read(old), Err(nfsstat3::NFS3ERR_STALE)));
        assert!(matches!(v.write(old, 0, b"bad"), Err(nfsstat3::NFS3ERR_STALE)));
        assert!(matches!(v.set_size(old, 0), Err(nfsstat3::NFS3ERR_STALE)));
        assert!(matches!(v.rt.block_on(v.nfs.getattr(old)), Err(nfsstat3::NFS3ERR_STALE)));
        assert_eq!(v.read(new).unwrap(), b"new");
        // A folder too: nothing lands in the one that took its record.
        v.rm(ROOT, "d").unwrap();
        let e = v.dir(ROOT, "e");
        assert!(matches!(v.id(d, "x"), Err(nfsstat3::NFS3ERR_STALE)));
        assert!(matches!(v.rt.block_on(v.nfs.create(d, &f("x"), sattr3::default())), Err(nfsstat3::NFS3ERR_STALE)));
        v.file(e, "x", b"x");
        assert_eq!(v.ls("/e"), ["x"]);
        v.clean();
    }

    /// A folder looked up in other capitals, and then renamed, leaves old paths
    /// behind for what is in it. They must not lead to what is there now.
    #[test]
    fn an_old_path_never_leads_to_another_file() {
        let v = vol("old-path");
        let d = v.dir(ROOT, "Trip");
        assert_eq!(v.id(ROOT, "trip").unwrap(), d);
        let a = v.file(d, "a", b"first");
        let sub = v.dir(d, "sub");
        assert_eq!(v.id(ROOT, "Trip").unwrap(), d);
        v.mv(ROOT, "Trip", ROOT, "Old").unwrap();
        let d = v.dir(ROOT, "Trip");
        v.file(d, "a", b"second");
        v.dir(d, "sub");
        assert!(v.read(a).is_ok_and(|b| b == b"first") || matches!(v.read(a), Err(nfsstat3::NFS3ERR_STALE)));
        let _ = v.rt.block_on(v.nfs.create(sub, &f("x"), sattr3::default()));
        assert!(v.ls("/Trip/sub").is_empty());
        v.clean();
    }

    #[test]
    fn a_listing_names_every_hard_link_at_any_page_size() {
        let v = vol("list-links");
        let d = v.dir(ROOT, "d");
        let mut want = Vec::new();
        for i in 0..10 {
            v.file(d, &format!("f{i}"), b"");
            want.push(format!("f{i}"));
        }
        for n in ["a", "another", "z"] {
            v.link("/d/f4", "/d", n);
            want.push(n.into());
        }
        want.sort();
        let (dir, mut c) = (v.handle(d), Wire::connect(v.serve()));
        for procedure in [17, 16] {
            for count in (420..1400).step_by(60).chain([1 << 17]) {
                let mut got = c.list(procedure, &dir, count, |_| {});
                got.sort();
                assert_eq!(got, want, "procedure {procedure}, {count} bytes a page");
            }
            // No room for one entry: said so, not an empty page that goes on forever.
            for count in [0, 100, 200] {
                assert_eq!(c.page(procedure, &dir, 0, count), Err(10_005), "{count}");
            }
        }
    }

    #[test]
    fn a_listing_is_right_while_files_come_and_go() {
        let v = vol("list-change");
        let d = v.dir(ROOT, "d");
        for i in 0..30 {
            v.file(d, &format!("f{i:02}"), b"");
        }
        v.link("/d/f10", "/d", "link");
        let (dir, mut c) = (v.handle(d), Wire::connect(v.serve()));
        for procedure in [17, 16] {
            // Take away a file that was listed and one that was not, and add two, after each page.
            let gone: Vec<String> = (0..4).flat_map(|i| [format!("f{i:02}"), format!("f{:02}", 29 - i)]).collect();
            let got = c.list(procedure, &dir, 800, |page| {
                if page < 4 {
                    v.rm(d, &gone[page * 2]).unwrap();
                    v.rm(d, &gone[page * 2 + 1]).unwrap();
                    v.file(d, &format!("new{page}"), b"");
                    v.link("/d/f12", "/d", &format!("more{page}"));
                }
            });
            let stayed = (4..26).map(|i| format!("f{i:02}")).chain(["link".to_string()]);
            for n in stayed {
                assert_eq!(got.iter().filter(|g| **g == n).count(), 1, "{n} in {got:?}");
            }
            for (i, n) in gone.iter().enumerate() {
                let _ = v.rm(d, &format!("more{}", i / 2));
                let _ = v.rm(d, &format!("new{}", i / 2));
                v.file(d, n, b"");
            }
        }
        v.clean();
    }

    #[test]
    fn an_entry_that_cannot_be_read_is_still_listed() {
        use std::os::unix::fs::FileExt;
        let v = vol("list-bad");
        let d = v.dir(ROOT, "d");
        for n in ["a", "bad", "c"] {
            v.file(d, n, b"");
        }
        let rec = v.nfs.st.lock().unwrap().fs.stat("/d/bad").unwrap().file_record_number;
        let img = File::options().read(true).write(true).open(&v.image).unwrap();
        let mut lcn = [0u8; 8];
        img.read_exact_at(&mut lcn, 0x30).unwrap();
        img.write_all_at(b"BAAD", u64::from_le_bytes(lcn) * 4096 + rec * 1024).unwrap();
        let (entries, end) = Wire::connect(v.serve()).page(17, &v.handle(d), 0, 1 << 17).unwrap();
        assert!(end);
        assert_eq!(entries.iter().map(|e| (e.0.as_str(), e.2)).collect::<Vec<_>>(), [("a", true), ("bad", false), ("c", true)]);
    }

    #[test]
    fn a_bad_connection_is_closed_and_the_others_go_on() {
        let v = vol("wire");
        let port = v.serve();
        bad_connections(&v, || Wire::connect(port));
        #[cfg(target_os = "macos")]
        {
            let door = door("bad");
            let stop = v.serve_behind(&door, unsafe { libc::getuid() });
            bad_connections(&v, || Wire::enter(&door));
            stop();
        }
    }

    fn bad_connections(v: &Vol, connect: impl Fn() -> Wire) {
        use std::io::Write;
        let mut good = connect();
        let root = v.handle(ROOT);
        assert_eq!(good.call(1, 1, &root).unwrap()[6], 0);
        let closed = |bytes: &[u8]| {
            let mut bad = connect();
            bad.0.write_all(bytes).unwrap();
            matches!(bad.0.read(&mut [0]), Ok(0)) || bad.0.read(&mut [0]).is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
        };
        // One part of a call that says it is 2 GB, then parts of 1 MB that never end.
        assert!(closed(&[0xFF; 4]), "2 GB was waited for");
        let part = [&(1u32 << 20).to_be_bytes()[..], &vec![0; 1 << 20]].concat();
        let mut bad = connect();
        assert!((0..64).any(|_| bad.0.write_all(&part).is_err()), "parts are added up without end");
        // Lists inside a short call that say they are 4 GB: a handle, and a credential.
        for args in [vec![0x8000_0028 + 4, 2, 0, 2, 100_003, 3, 1, 0, 0, 0, 0, u32::MAX], vec![0x8000_0020, 3, 0, 2, 100_003, 3, 1, 1, u32::MAX]] {
            let bytes: Vec<u8> = args.iter().flat_map(|w| w.to_be_bytes()).collect();
            assert!(closed(&bytes), "{args:x?}");
        }
        // Gone before it was let in.
        for _ in 0..50 {
            drop(connect());
        }
        assert_eq!(good.call(4, 1, &root).unwrap()[6], 0);
        assert_eq!(connect().call(5, 1, &root).unwrap()[6], 0);
    }

    /// A client that connects again from the same port sends again what it had no answer to.
    #[test]
    fn a_call_sent_again_on_a_new_connection_is_answered() {
        let v = vol("again");
        let (port, root) = (v.serve(), v.handle(ROOT));
        for _ in 0..2 {
            let mut c = Wire::from_port(40_113, port);
            assert_eq!(c.call(7, 1, &root).unwrap()[6], 0);
        }
        // Behind a door all clients look the same.
        #[cfg(target_os = "macos")]
        {
            let door = door("again");
            let stop = v.serve_behind(&door, unsafe { libc::getuid() });
            for _ in 0..2 {
                assert_eq!(Wire::enter(&door).call(7, 1, &root).unwrap()[6], 0);
            }
            // A REMOVE whose answer was lost comes again when the name is another file's by now.
            let old = v.file(ROOT, "a", b"old");
            let mut remove = root.clone();
            remove.extend([1, u32::from_be_bytes(*b"a\0\0\0")]);
            let first = Wire::enter(&door).call(8, 12, &remove).unwrap();
            assert_eq!(first[6], 0);
            let new = v.file(ROOT, "a", b"new");
            assert_ne!(new, old);
            assert_eq!(Wire::enter(&door).call(8, 12, &remove).unwrap(), first);
            assert_eq!(v.id(ROOT, "a").unwrap(), new);
            // A new call does it.
            assert_eq!(Wire::enter(&door).call(9, 12, &remove).unwrap()[6], 0);
            assert!(v.id(ROOT, "a").is_err());
            stop();
        }
    }

    #[test]
    fn only_a_folder_of_ones_own_with_nothing_in_it_is_mounted_on() {
        let top = std::env::temp_dir().canonicalize().unwrap().join(format!("ntfs-ai-mp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(top.join("full/in")).unwrap();
        std::fs::create_dir(top.join("empty")).unwrap();
        std::fs::write(top.join("file"), "").unwrap();
        std::os::unix::fs::symlink(top.join("empty"), top.join("link")).unwrap();
        std::os::unix::fs::symlink(top.join("nowhere"), top.join("dead")).unwrap();
        for bad in ["full", "file", "link", "dead", "full/..", "full/in/../../full"] {
            assert!(make_mount_point(&top.join(bad)).is_err(), "{bad}");
        }
        assert!(!top.join("nowhere").exists());
        // Somebody else's, and empty.
        assert!(make_mount_point(Path::new("/private/var/empty")).is_err());
        assert_eq!(make_mount_point(&top.join("empty")).unwrap(), (false, top.join("empty")));
        assert_eq!(make_mount_point(&top.join("a/b")).unwrap(), (true, top.join("a/b")));
        // What Finder leaves behind in a folder is no reason to refuse it.
        std::fs::write(top.join("empty/.DS_Store"), "").unwrap();
        assert!(make_mount_point(&top.join("empty")).is_ok());
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn writing_needs_macos_13_3() {
        for (version, safe) in [
            ("12.6", Some(false)),
            ("13", Some(false)),
            ("13.0", Some(false)),
            ("13.2.1", Some(false)),
            ("13.3", Some(true)),
            ("13.3.1", Some(true)),
            ("13.10", Some(true)),
            ("14.0", Some(true)),
            ("26", Some(true)),
            ("27.2.1", Some(true)),
            ("", None),
            ("garbage", None),
            ("13.x", None),
            ("27.", None),
            ("-14.0", None),
        ] {
            assert_eq!(writes_safely(version), safe, "{version:?}");
        }
        // This one was read from the system.
        assert!(may_write().is_ok());
    }

    /// A door in the temp folder.
    #[cfg(target_os = "macos")]
    fn door(name: &str) -> Door {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async { Door::make(&std::env::temp_dir(), &format!("door-{}-{name}", std::process::id())) }).unwrap().0
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_door_is_only_ever_in_a_folder_of_its_own() {
        use std::os::unix::fs::PermissionsExt;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _in = rt.enter();
        let top = std::env::temp_dir().canonicalize().unwrap().join(format!("ntfs-ai-door-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(top.join("folder")).unwrap();
        std::fs::write(top.join("file"), "mine").unwrap();
        std::os::unix::fs::symlink(top.join("folder"), top.join("link")).unwrap();
        std::os::unix::fs::symlink(top.join("nowhere"), top.join("dead")).unwrap();
        for planted in ["folder", "file", "link", "dead"] {
            assert!(Door::make(&top, planted).is_err(), "{planted}");
            assert!(top.join(planted).symlink_metadata().is_ok(), "{planted} was taken away");
        }
        assert!(!top.join("nowhere").exists() && std::fs::read_dir(top.join("folder")).unwrap().next().is_none());

        // 103 bytes with "/x/nfs" is as long as it gets.
        let long = top.join("l".repeat(103 - 6 - 1 - top.as_os_str().len()));
        std::fs::create_dir(&long).unwrap();
        assert!(Door::make(&long, "x").is_ok());
        let e = Door::make(&long, "xy").err().unwrap().to_string();
        assert!(e.contains("too long a path") && !long.join("xy").exists(), "{e}");

        let (door, _listener) = Door::make(&top, "new").unwrap();
        let mode = |p: &Path| p.symlink_metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&top.join("new")), 0o700);
        assert_eq!(door.0, top.join("new/nfs"));
        drop(door);
        assert!(!top.join("new").exists());
        std::fs::remove_dir_all(&top).unwrap();

        // The real one, which the rest of ntfs-ai must know for its own.
        let (door, _listener) = Door::open().unwrap();
        assert!(crate::drives::is_our_mount(&format!("<{}>:/", door.0.display())), "{}", door.0.display());
    }

    /// Closed with nothing said, before it has sent anything, and no bother to the others.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_program_that_is_not_root_is_turned_away() {
        let v = vol("door");
        let door = door("door");
        let stop = v.serve_behind(&door, 0);
        for _ in 0..20 {
            assert_eq!(Wire::enter(&door).0.read(&mut [0; 64]).unwrap(), 0);
            assert!(Wire::enter(&door).call(1, 1, &v.handle(ROOT)).is_err());
        }
        stop();
    }

    #[cfg(target_os = "macos")]
    struct Unmount(PathBuf);

    #[cfg(target_os = "macos")]
    impl Drop for Unmount {
        fn drop(&mut self) {
            if is_mounted(&self.0) {
                unmount(&self.0, true);
            }
            let _ = std::fs::remove_dir(&self.0);
        }
    }

    #[cfg(target_os = "macos")]
    fn mount_behind(door: &Door, mp: &Path) {
        let at = door.0.to_str().unwrap();
        let mut opts = options(at, true);
        if std::env::var_os("NTFS_AI_TEST_SOFT").is_some() {
            // As it was before, to see it fail.
            opts = opts.replace("hard,deadtimeout=300", "soft,timeo=600,retrans=2");
        }
        let mounted = std::process::Command::new("/sbin/mount_nfs").args(["-o", &opts, &format!("<{at}>:/")]).arg(mp).status().unwrap();
        assert!(mounted.success() && is_mounted(mp));
    }

    /// 200 MB through the system's own client while `trouble` goes on, which gets the closure that
    /// cuts every connection, and a flag that is set once all is written. No call of the program
    /// that writes may fail, and every byte has to be there.
    #[cfg(target_os = "macos")]
    fn big_write(name: &str, trouble: impl FnOnce(&Vol, &dyn Fn() -> u64, &AtomicBool) + Send) {
        use std::io::Write;
        use std::os::fd::IntoRawFd;
        let mb = |n: u32| -> Vec<u8> { (0..1u32 << 18).flat_map(|w| (w.wrapping_mul(2_654_435_761) ^ n.wrapping_mul(40_503)).to_le_bytes()).collect() };
        let v = vol_of(name, 300 << 20);
        let mp = make_mount_point(&v.image.with_extension("mp")).unwrap().1;
        let door = door(name);
        let (stop, cut) = v.serve_and_cut(&door);
        let _gone = Unmount(mp.clone());
        mount_behind(&door, &mp);
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| trouble(&v, &cut, &done));
            // It never came back: this ends the calls that wait, with an error.
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    if v.nfs.st.lock().unwrap().last_write.elapsed().as_secs() > 180 {
                        let _ = std::process::Command::new("/sbin/umount").arg("-f").arg(&mp).status();
                    }
                }
            });
            let began = std::time::Instant::now();
            let wrote = (|| -> std::io::Result<()> {
                let mut f = File::create(mp.join("big"))?;
                for n in 0..200 {
                    f.write_all(&mb(n))?;
                }
                f.sync_all()?;
                // The last word on what was written comes with close.
                if unsafe { libc::close(f.into_raw_fd()) } != 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
            })();
            done.store(true, Ordering::Relaxed);
            println!("{name}: 200 MB in {:?}: {wrote:?}", began.elapsed());
            let unmounted = unmount(&mp, false);
            stop();
            wrote.unwrap();
            assert!(unmounted);
        });
        let big = v.id(ROOT, "big").unwrap();
        assert_eq!(v.size(big), 200 << 20);
        for n in 0..200 {
            let got = v.rt.block_on(v.nfs.read(big, u64::from(n) << 20, 1 << 20)).unwrap().0;
            assert!(got == mb(n), "MB {n} is not what was written");
        }
        assert!(!v.broken());
        v.clean();
    }

    /// Every connection is cut again and again, each time once writes arrive again, and the server
    /// is slow to take them.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "to be settled after a restart: failed on a soft mount"]
    fn a_big_write_over_cut_connections_is_all_there() {
        big_write("big-cut", |v, cut, done| {
            let mut cuts = 0;
            let mut round = 0;
            while !done.load(Ordering::Relaxed) {
                // Whoever holds the volume keeps the server from its work.
                let held = v.nfs.st.lock().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(60));
                let idle = held.last_write.elapsed();
                drop(held);
                std::thread::sleep(std::time::Duration::from_millis(40));
                round += 1;
                if round % 4 == 0 && idle.as_millis() < 400 {
                    cuts += cut();
                }
            }
            println!("{cuts} cuts");
            assert!(cuts > 5);
        });
    }

    /// A drive that takes long to answer, as one that wakes up does: 12 s, or NTFS_AI_TEST_STALL.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "to be settled after a restart: hung on a soft mount"]
    fn a_big_write_to_a_drive_that_stalls_is_all_there() {
        let secs = std::env::var("NTFS_AI_TEST_STALL").map_or(12, |s| s.parse().unwrap());
        big_write("big-stall", |v, _, done| {
            let written = || v.nfs.st.lock().unwrap().last_write.elapsed().as_millis() < 200;
            let began = std::time::Instant::now();
            std::thread::sleep(std::time::Duration::from_millis(300));
            while !written() {
                assert!(began.elapsed().as_secs() < 60 && !done.load(Ordering::Relaxed), "it was over before the stall");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let held = v.nfs.st.lock().unwrap();
            std::thread::sleep(std::time::Duration::from_secs(secs));
            drop(held);
        });
    }

    /// The system's own client, when every connection is cut and the server comes back.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_system_client_connects_again() {
        let v = vol("reconnect");
        for n in ["a", "b", "c"] {
            v.file(ROOT, n, n.as_bytes());
        }
        let mp = make_mount_point(&v.image.with_extension("mp")).unwrap().1;
        let door = door("reconnect");
        let (stop, cut) = v.serve_and_cut(&door);
        let _gone = Unmount(mp.clone());
        mount_behind(&door, &mp);
        for n in ["a", "b", "c"] {
            assert_eq!(std::fs::read_to_string(mp.join(n)).unwrap(), n);
            assert_eq!(cut(), 1);
        }
        std::fs::write(mp.join("d"), "d").unwrap();
        assert!(unmount(&mp, false));
        stop();
        assert_eq!(v.read(v.id(ROOT, "d").unwrap()).unwrap(), b"d");
        v.clean();
    }
}
