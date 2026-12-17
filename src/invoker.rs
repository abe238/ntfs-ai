//! Root working in a normal user's folders.
//!
//! ntfs-ai often runs as root for someone (sudo, or the app's password dialog). That person's
//! own programs control their home folder, so a link or a swapped folder there could lead root
//! to write, read, remove or give away a file anywhere. So root never touches such a path as
//! root: it takes that person's ids for just those file calls ([`as_invoker`]). What it makes
//! is then theirs from the start. Without root, none of this changes anything.

use crate::BoxResult;
use std::path::{Path, PathBuf};

pub struct User {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
}

pub fn user_from_uid(uid: u32) -> BoxResult<User> {
    let pw = unsafe { libc::getpwuid(uid) };
    if pw.is_null() {
        return Err(format!("no user with uid {uid}").into());
    }
    unsafe {
        Ok(User {
            name: std::ffi::CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned(),
            uid,
            gid: (*pw).pw_gid,
            home: std::ffi::CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned(),
        })
    }
}

/// Run `f` as `user` when this process is root. One thread only, and no device opens or
/// commands inside: the effective ids are the whole process's.
pub fn as_user<T>(user: &User, f: impl FnOnce() -> T) -> BoxResult<T> {
    struct Root(u32, Vec<libc::gid_t>);
    impl Drop for Root {
        fn drop(&mut self) {
            // The user id first: only root may set the others. Setting the groups can change
            // the effective group too, so that goes last.
            sys::set_euid(0);
            sys::set_groups(&self.1);
            sys::set_egid(self.0);
        }
    }
    if sys::euid() != 0 {
        return Ok(f());
    }
    let _root = Root(sys::egid(), sys::groups());
    // Root's groups (wheel, admin) go too, or a link could still reach what they may write.
    if !(sys::user_groups(&user.name, user.gid) && sys::set_egid(user.gid) && sys::set_euid(user.uid)) {
        return Err(format!("could not act as {}", if user.name.is_empty() { user.uid.to_string() } else { user.name.clone() }).into());
    }
    Ok(f())
}

/// Run `f`, the file calls on `path`, as the person root works for when `path` is in their
/// home folder. A switch that fails is an error: `f` never runs as root instead.
pub fn as_invoker<T>(path: &Path, f: impl FnOnce() -> T) -> BoxResult<T> {
    match user_for(path) {
        Some(user) => as_user(&user, f),
        None => Ok(f()),
    }
}

/// Who must touch `path` in place of root; `None` when this process may do it itself.
pub fn user_for(path: &Path) -> Option<User> {
    if sys::euid() != 0 {
        return None;
    }
    let (uid, gid) = invoker_ids()?;
    let home = crate::user_home();
    // sudo can keep $HOME, or set it to root's own folder, which nobody else can change.
    let env_home = env_home().filter(|h| owner(h).is_some_and(|(uid, _)| uid != 0));
    if !is_within(path, &home) && !env_home.is_some_and(|h| is_within(path, &h)) {
        return None;
    }
    let name = user_from_uid(uid).map(|u| u.name).unwrap_or_default();
    Some(User { name, uid, gid, home: home.to_string_lossy().into_owned() })
}

/// As sudo says, else whoever owns the home folder in use (`su` and the password dialog may
/// leave it the user's).
fn invoker_ids() -> Option<(u32, u32)> {
    let env = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u32>().ok());
    let of_home = || owner(&crate::user_home()).map(|(uid, gid)| (uid, user_from_uid(uid).map_or(gid, |u| u.gid)));
    env("SUDO_UID").zip(env("SUDO_GID")).or_else(of_home).filter(|(uid, _)| *uid != 0)
}

/// `$HOME`, or a unit test's pretend home folder.
pub fn env_home() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(home) = sys::home() {
        return Some(home);
    }
    std::env::var_os("HOME").map(PathBuf::from)
}

fn owner(p: &Path) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| (m.uid(), m.gid()))
}

/// In `home` as written, or where its links lead now.
fn is_within(path: &Path, home: &Path) -> bool {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let real = path.ancestors().find_map(|a| a.canonicalize().ok());
    path.starts_with(home) || real.zip(home.canonicalize().ok()).is_some_and(|(p, h)| p.starts_with(h))
}

#[cfg(not(test))]
mod sys {
    pub fn euid() -> u32 {
        unsafe { libc::geteuid() }
    }
    pub fn egid() -> u32 {
        unsafe { libc::getegid() }
    }
    pub fn set_euid(uid: u32) -> bool {
        unsafe { libc::seteuid(uid) == 0 }
    }
    pub fn set_egid(gid: u32) -> bool {
        unsafe { libc::setegid(gid) == 0 }
    }
    pub fn groups() -> Vec<libc::gid_t> {
        unsafe {
            let mut g = vec![0; libc::getgroups(0, std::ptr::null_mut()).max(0) as usize];
            let n = libc::getgroups(g.len() as libc::c_int, g.as_mut_ptr());
            g.truncate(n.max(0) as usize);
            g
        }
    }
    pub fn set_groups(g: &[libc::gid_t]) -> bool {
        unsafe { libc::setgroups(g.len() as _, g.as_ptr()) == 0 }
    }
    /// The groups `name` belongs to, or `gid` alone for an id without an account.
    pub fn user_groups(name: &str, gid: u32) -> bool {
        match std::ffi::CString::new(name) {
            Ok(c) if !name.is_empty() => unsafe { libc::initgroups(c.as_ptr(), gid as _) == 0 },
            _ => set_groups(&[gid]),
        }
    }
}

/// Stands in for root in unit tests. While "root", the pretend home folder is closed (mode 0),
/// and taking the user's ids opens it: a file call made outside [`as_user`] fails for real.
#[cfg(test)]
pub mod sys {
    use std::cell::RefCell;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    struct Fake {
        home: PathBuf,
        euid: u32,
        calls: Vec<String>,
        refuse: &'static str,
    }

    thread_local!(static FAKE: RefCell<Option<Fake>> = const { RefCell::new(None) });

    /// Root, working for the owner of a new home folder, until dropped.
    pub struct PretendRoot(pub PathBuf);

    impl PretendRoot {
        pub fn new(name: &str) -> PretendRoot {
            // In a folder of its own, where a test may put files next to it.
            let home = std::env::temp_dir().canonicalize().unwrap().join(format!("ntfs-ai-root-{name}-{}/home", std::process::id()));
            let _ = std::fs::remove_dir_all(home.parent().unwrap());
            std::fs::create_dir_all(&home).unwrap();
            FAKE.set(Some(Fake { home: home.clone(), euid: 0, calls: Vec::new(), refuse: "" }));
            chmod(&home, 0);
            assert!(std::fs::read_dir(&home).is_err(), "these tests prove nothing as root");
            PretendRoot(home)
        }
        /// The next id call that starts with `call` fails.
        pub fn refuse(&self, call: &'static str) {
            FAKE.with_borrow_mut(|f| f.as_mut().unwrap().refuse = call);
        }
        /// The id calls made since the last look.
        pub fn calls(&self) -> Vec<String> {
            FAKE.with_borrow_mut(|f| std::mem::take(&mut f.as_mut().unwrap().calls))
        }
        /// Set up or look at the home folder as the test itself.
        pub fn open<T>(&self, f: impl FnOnce() -> T) -> T {
            chmod(&self.0, 0o700);
            let t = f();
            chmod(&self.0, 0);
            t
        }
    }

    impl Drop for PretendRoot {
        fn drop(&mut self) {
            FAKE.set(None);
            chmod(&self.0, 0o700);
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    fn chmod(p: &Path, mode: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn call(what: String) -> bool {
        FAKE.with_borrow_mut(|f| {
            let f = f.as_mut().expect("an id call without PretendRoot");
            let ok = f.refuse.is_empty() || !what.starts_with(f.refuse);
            f.calls.push(what);
            ok
        })
    }

    pub fn home() -> Option<PathBuf> {
        FAKE.with_borrow(|f| f.as_ref().map(|f| f.home.clone()))
    }
    pub fn euid() -> u32 {
        FAKE.with_borrow(|f| f.as_ref().map(|f| f.euid)).unwrap_or_else(|| unsafe { libc::geteuid() })
    }
    pub fn egid() -> u32 {
        0
    }
    pub fn groups() -> Vec<libc::gid_t> {
        vec![0, 80]
    }
    pub fn set_groups(g: &[libc::gid_t]) -> bool {
        call(format!("groups {g:?}"))
    }
    pub fn user_groups(_name: &str, gid: u32) -> bool {
        call(format!("groups of user, gid {gid}"))
    }
    pub fn set_egid(gid: u32) -> bool {
        call(format!("egid {gid}"))
    }
    pub fn set_euid(uid: u32) -> bool {
        let ok = call(format!("euid {uid}"));
        if ok {
            FAKE.with_borrow_mut(|f| {
                let f = f.as_mut().unwrap();
                f.euid = uid;
                chmod(&f.home, if uid == 0 { 0 } else { 0o700 });
            });
        }
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::sys::PretendRoot;
    use super::*;

    const BACK: [&str; 3] = ["euid 0", "groups [0, 80]", "egid 0"];

    #[test]
    fn root_takes_the_users_ids_for_the_files_only_and_always_comes_back() {
        let root = PretendRoot::new("ids");
        let (f, me) = (root.0.join("f"), unsafe { libc::getuid() });
        assert!(std::fs::write(&f, "x").is_err(), "the pretend home is open to root");
        as_invoker(&f, || std::fs::write(&f, "x")).unwrap().unwrap();
        let calls = root.calls();
        assert!(calls[0].starts_with("groups of user") && calls[1].starts_with("egid ") && calls[2] == format!("euid {me}"), "{calls:?}");
        assert_eq!(calls[3..], BACK);

        // An early return, a panic, and a call inside another.
        let early = |fail: bool| -> BoxResult<()> { as_invoker(&f, || if fail { Err("early".into()) } else { Ok(()) })? };
        assert!(early(true).is_err());
        assert_eq!(root.calls()[3..], BACK);
        assert!(std::panic::catch_unwind(|| as_invoker::<()>(&f, || panic!("inside"))).is_err());
        assert_eq!((root.calls()[3..].to_vec(), sys::euid()), (BACK.map(String::from).to_vec(), 0));
        as_invoker(&f, || as_invoker(&f, || assert_eq!(sys::euid(), me)).unwrap()).unwrap();
        assert_eq!(root.calls().len(), 6, "the inner one changes nothing");
    }

    #[test]
    fn a_switch_that_fails_runs_nothing_and_comes_back() {
        let root = PretendRoot::new("refused");
        let User { uid, gid, .. } = user_for(&root.0).unwrap();
        for call in ["groups of user", format!("egid {gid}").leak(), format!("euid {uid}").leak()] {
            root.refuse(call);
            assert!(as_invoker::<()>(&root.0, || panic!("ran as root")).is_err(), "{call}");
            let calls = root.calls();
            assert_eq!(calls[calls.len() - 3..], BACK, "{call}");
        }
    }

    #[test]
    fn only_the_users_own_folders_are_touched_as_the_user() {
        let root = PretendRoot::new("where");
        let home = &root.0;
        assert!(user_for(&home.join("no/such/folder")).is_some());
        for p in ["/Volumes/OLD PC", "/mnt/x", "/"] {
            assert!(user_for(Path::new(p)).is_none(), "{p}");
        }
        // Another name for the home folder, and a way out of it and back.
        let link = home.with_extension("link");
        std::os::unix::fs::symlink(home, &link).unwrap();
        let through = user_for(&link.join("f")).is_some() && user_for(&home.join("../").join(home.file_name().unwrap()).join("f")).is_some();
        std::fs::remove_file(&link).unwrap();
        assert!(through);
    }
}
