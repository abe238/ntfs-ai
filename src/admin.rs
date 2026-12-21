//! `ntfs-ai admin health|repair|undo|eject <device>`: the steps the app needs on a real drive.
//! Hidden: it is the app's interface, not something to type.
//!
//! The user side checks what a normal user can, then either runs the step itself (when the
//! user can open the device, as with an attached disk image) or shows one password dialog that
//! runs this same binary as root (`admin --root-helper`), or leaves that to the app's root
//! server (helper.rs), which runs the same root-side steps. The step re-reads the serial number
//! and the protected list itself either way. Writes go through the ordinary `replay-log` and
//! `undo` commands in a child process, so they pass main.rs's gate (mounted, protected,
//! serial, one writer) like any other.

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use super::parse::*;
use super::{capture, helper_user, target, Target, DISKUTIL};
use crate::invoker::{as_user, user_from_uid, User};
use crate::ux::{self, Coded};
use crate::{json_str, BoxResult};
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use unicode_normalization::UnicodeNormalization;

type Failure = Box<dyn std::error::Error>;

pub fn coded(code: &'static str, message: String) -> Failure {
    Box::new(Coded { code, message })
}

/// `message` with the how-to-fix line for `code` after it, as `--json` expects it.
fn coded_fix(code: &'static str, message: String) -> Failure {
    let fix = ux::fix_for(code).map(|f| format!("\n{f}")).unwrap_or_default();
    coded(code, format!("{message}{fix}"))
}

// ---------------------------------------------------------------------------------------------
// The password dialog, and the answer that comes back through it

/// What a step hands back: the JSON entry (for `open`, the mount point) and its messages.
#[derive(Debug, Default)]
pub struct Answer {
    pub entry: String,
    pub messages: Vec<String>,
}

/// Set by tests and by anything that must never put a window on the screen.
pub fn no_prompt() -> bool {
    std::env::var_os("NTFS_AI_NO_PROMPT").is_some()
}

/// Print a root-side step's result for the user side. The exit status stays 0 even for a
/// failure: osascript would otherwise wrap the error in its own words and lose the code.
pub fn answer(result: BoxResult<Answer>) {
    let json = match &result {
        Ok(a) => {
            let messages: Vec<String> = a.messages.iter().map(|m| json_str(m)).collect();
            format!("{{\"ok\":true,\"entry\":{},\"messages\":[{}]}}", json_str(&a.entry), messages.join(","))
        }
        Err(e) => format!("{{\"ok\":false,\"code\":{},\"message\":{}}}", json_str(ux::error_code(e.as_ref())), json_str(&e.to_string())),
    };
    println!("{}", encode_answer(&json));
}

/// The codes a root-side step can send back.
fn known_code(code: &str) -> &'static str {
    const CODES: &[&str] = &[
        "bitlocker", "busy", "dirty", "full_disk_access", "hibernated", "invalid_args", "journal_pending", "macos_too_old", "mounted", "no_space", "not_found",
        "protected", "serial_mismatch", "undo_incomplete", "unsupported_state",
    ];
    CODES.iter().find(|c| **c == code).copied().unwrap_or("other")
}

pub fn read_answer(json: &str) -> BoxResult<Answer> {
    let v: serde_json::Value = serde_json::from_str(json)?;
    let text = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    if v["ok"] == true {
        let messages = v["messages"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(str::to_string)).collect();
        return Ok(Answer { entry: text("entry"), messages });
    }
    Err(coded(known_code(&text("code")), text("message")))
}

/// Run `shell` as root behind the macOS password dialog and return the step's answer.
/// `not_done` finishes "Cancelled; ...".
pub fn elevate(shell: &str, prompt: &str, dev: &str, not_done: &str) -> BoxResult<Answer> {
    if no_prompt() {
        return Err(coded("needs_password", format!("{dev} needs your password, and NTFS_AI_NO_PROMPT is set; {not_done}")));
    }
    out!("{dev}: asking for your password (macOS dialog)...");
    let res = Command::new("/usr/bin/osascript").arg("-e").arg(admin_osascript(shell, prompt)).stdin(Stdio::null()).output()?;
    let stderr = String::from_utf8_lossy(&res.stderr);
    if !res.status.success() {
        if stderr.contains("-128") || stderr.contains("User canceled") {
            return Err(coded("cancelled", format!("Cancelled; {not_done}")));
        }
        return Err(format!("{dev}: this did not finish: {}. Check the drive's health before you try again", stderr.trim()).into());
    }
    let json = decode_answer(&String::from_utf8_lossy(&res.stdout)).ok_or_else(|| format!("{dev}: the step run with your password ended without an answer; check the drive's health before you try again"))?;
    read_answer(&json)
}

/// Can this user open the device without a password? Found out by opening it. macOS refuses a
/// read-write open of a mounted device as busy only after it has allowed the user.
pub fn can_open(dev: &str, write: bool) -> bool {
    match std::fs::OpenOptions::new().read(true).write(write).open(dev) {
        Ok(_) => true,
        Err(e) => e.raw_os_error() == Some(libc::EBUSY),
    }
}

/// What was added to `user`'s text file at `path` after its first `from` bytes.
pub fn read_from(user: &User, path: &Path, from: u64) -> String {
    as_user(user, || std::fs::read(path)).ok().and_then(Result::ok).and_then(|b| b.get(from as usize..).map(|t| String::from_utf8_lossy(t).into_owned())).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// What is mounted, and what ntfs-ai itself serves

pub struct Mnt {
    pub from: String,
    pub on: String,
    nfs: bool,
    writable: bool,
    owner: u32,
}

/// The mount table from the kernel, not from `mount`'s text: labels can hold " on " and " (".
/// Never waits for a file system, so a dead mount cannot hang it.
#[cfg(target_os = "macos")]
pub fn mounts() -> Vec<Mnt> {
    let text = |c: &[libc::c_char]| {
        let b: Vec<u8> = c.iter().take_while(|b| **b != 0).map(|b| *b as u8).collect();
        String::from_utf8_lossy(&b).into_owned()
    };
    unsafe {
        let n = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT).max(0) as usize + 16;
        let mut buf: Vec<libc::statfs> = vec![std::mem::zeroed(); n];
        let got = libc::getfsstat(buf.as_mut_ptr(), (n * std::mem::size_of::<libc::statfs>()) as libc::c_int, libc::MNT_NOWAIT).max(0) as usize;
        buf.iter()
            .take(got)
            .map(|m| Mnt {
                from: text(&m.f_mntfromname),
                on: text(&m.f_mntonname),
                nfs: text(&m.f_fstypename) == "nfs",
                writable: m.f_flags & libc::MNT_RDONLY as u32 == 0,
                owner: m.f_owner,
            })
            .collect()
    }
}

#[cfg(not(target_os = "macos"))]
pub fn mounts() -> Vec<Mnt> {
    Vec::new()
}

/// Two spellings of one path: macOS may hand back accents composed or decomposed.
pub fn same_path(a: &str, b: &str) -> bool {
    a.nfc().eq(b.nfc())
}

#[cfg(target_os = "macos")]
pub fn exe_of(pid: i32) -> Option<String> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn exe_of(_pid: i32) -> Option<String> {
    None
}

/// Every other live ntfs-ai, run by this user or root, that names a partition.
///
/// The link from a device to ntfs-ai's mount is the process that serves it: the mount table
/// only says that it is one of ntfs-ai's. The process cannot go stale as a saved note could. When it ends,
/// by an eject or a crash, the link is gone, even if a dead mount is left behind.
pub fn running() -> Vec<Proc> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    // A UTF-8 locale, or ps garbles accents in the mount point.
    let Ok(out) = Command::new("/bin/ps").args(["-axww", "-o", "pid=,uid=,command="]).env("LC_ALL", "en_US.UTF-8").stdin(Stdio::null()).output() else { return Vec::new() };
    let (me, uid) = (std::process::id() as i32, unsafe { libc::getuid() });
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(parse_ps_line)
        .filter(|p| p.pid != me && (p.uid == 0 || p.uid == uid || uid == 0))
        .filter(|p| exe_of(p.pid).is_some_and(|e| is_our_exe(&e)))
        .collect()
}

/// The mount a `mount` process serves, once it is in the mount table.
fn mount_of(p: &Proc, label: Option<&str>) -> Option<Mnt> {
    let typed = p.mount.as_ref()?;
    let wanted: Vec<String> = if typed.is_empty() {
        // Left out: `mount` picks /Volumes/<label> as root, else ~/NTFS/<label>.
        let name = volume_dir_name(label?);
        let home = user_from_uid(p.uid).ok()?.home;
        vec![if p.uid == 0 { format!("/Volumes/{name}") } else { format!("{home}/NTFS/{name}") }]
    } else {
        // The table has the resolved path (/tmp is /private/tmp). Only the folder above is
        // looked at: the mount point itself may not answer.
        let path = Path::new(typed);
        let real = path.parent().and_then(|d| d.canonicalize().ok()).zip(path.file_name()).map(|(d, n)| d.join(n).to_string_lossy().into_owned());
        real.into_iter().chain([typed.clone()]).collect()
    };
    mounts().into_iter().find(|m| m.nfs && is_our_mount(&m.from) && m.owner == p.uid && wanted.iter().any(|w| same_path(w, &m.on)))
}

/// Where ntfs-ai has `dev` mounted, and whether read-write.
pub fn opened_at(running: &[Proc], dev: &str, label: Option<&str>) -> Option<(String, bool)> {
    running.iter().filter(|p| p.dev == dev).find_map(|p| mount_of(p, label)).map(|m| (m.on, m.writable))
}

pub fn refuse_open_in_ntfs_ai(dev: &str) -> BoxResult<()> {
    if running().iter().any(|p| p.dev == dev) {
        return Err(format!("{dev} is already open in ntfs-ai (mounted, or another command is writing); eject it or wait, then try again").into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// macOS's own mount: taken away for a step, put back after it

/// Puts macOS's own mount back when dropped, so no way out of a step (an error, a panic)
/// leaves the drive unmounted. Ctrl-C and a polite kill are ignored while it is alive, in this
/// process and the commands it starts.
pub struct PutBack {
    dev: String,
    pending: Cell<bool>,
}

const HELD: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

impl PutBack {
    pub fn unmount(dev: &str) -> BoxResult<PutBack> {
        for s in HELD {
            unsafe { libc::signal(s, libc::SIG_IGN) };
        }
        let p = PutBack { dev: dev.to_string(), pending: Cell::new(false) };
        if let Some(old) = crate::mounted_at(dev)? {
            // Set first: an unmount that fails half way is put right too.
            p.pending.set(true);
            capture(DISKUTIL, &["unmount", dev]).map_err(|e| coded("busy", format!("could not unmount {old}; close what is using it and try again ({e})")))?;
        }
        Ok(p)
    }

    /// `None` when macOS had nothing mounted, else whether its mount is back.
    pub fn put_back(&self) -> Option<bool> {
        if !self.pending.replace(false) {
            return None;
        }
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(1));
            }
            let _ = Command::new(DISKUTIL).args(["mount", &self.dev]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
            if crate::mounted_at(&self.dev).is_ok_and(|m| m.is_some()) {
                return Some(true);
            }
        }
        Some(false)
    }

    /// ntfs-ai serves the volume now; macOS's mount stays away.
    pub fn keep_away(&self) {
        self.pending.set(false);
    }
}

impl Drop for PutBack {
    fn drop(&mut self) {
        if self.put_back() == Some(false) {
            eprintln!("ntfs-ai: could not put macOS's own mount of {} back: run `diskutil mount {}`", self.dev, self.dev);
        }
        for s in HELD {
            unsafe { libc::signal(s, libc::SIG_DFL) };
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The command

/// main.rs takes `--expect-serial` and `--dry-run` off the command line before any command
/// sees them, so they are read from the process's own arguments.
fn raw_flag(flag: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let i = args.iter().position(|a| a == flag)?;
    Some(args.get(i + 1).cloned().unwrap_or_default())
}

pub fn run(args: &[String]) -> BoxResult<()> {
    if !cfg!(target_os = "macos") {
        return Err("admin is for macOS".into());
    }
    if args.first().map(String::as_str) == Some("--root-helper") {
        answer(root_side(&args[1..]));
        return Ok(());
    }
    let usage = "usage: ntfs-ai admin health|repair|undo|eject <device> [--expect-serial <serial>]";
    let [action, dev_arg] = args else { return Err(usage.into()) };
    if !ADMIN_ACTIONS.contains(&action.as_str()) || dev_arg.starts_with("--") {
        return Err(usage.into());
    }
    if raw_flag("--dry-run").is_some() {
        return Err(coded("invalid_args", "admin has no --dry-run; nothing done".into()));
    }
    let writes = matches!(action.as_str(), "repair" | "undo");
    let serial = raw_flag("--expect-serial");
    match &serial {
        Some(s) if !valid_serial(s) => return Err(coded("invalid_args", format!("--expect-serial takes 16 hex digits, not {s:?}"))),
        None if writes => return Err(coded("invalid_args", format!("admin {action} needs --expect-serial; read it with admin health"))),
        _ => {}
    }
    let t = target(dev_arg, "admin")?;
    let a = if action == "eject" {
        // Protected drives too: an eject writes nothing to them.
        eject(&t, serial.as_deref())?
    } else {
        t.refuse_protected(writes)?;
        refuse_open_in_ntfs_ai(&t.dev)?;
        if can_open(&t.dev, writes) {
            let mut user = user_from_uid(unsafe { libc::getuid() })?;
            user.home = crate::user_home().to_string_lossy().into_owned();
            step(action, &t.dev, &user, serial.as_deref())?
        } else {
            let verb = match action.as_str() {
                "health" | "identity" => "check",
                "repair" => "repair",
                _ => "undo the last changes on",
            };
            with_password(&t, action, serial.as_deref(), verb, "nothing was done")?
        }
    };
    for m in a.messages {
        out!("{m}");
    }
    if !crate::json_mode() {
        out!("{}", a.entry);
    }
    crate::emit_entry(a.entry);
    Ok(())
}

fn with_password(t: &Target, action: &str, serial: Option<&str>, verb: &str, not_done: &str) -> BoxResult<Answer> {
    let user = user_from_uid(unsafe { libc::getuid() })?;
    let exe = std::env::current_exe()?.canonicalize()?.to_string_lossy().into_owned();
    let words = HelperArgs { exe: &exe, dev: &t.dev, user: &user.name, uid: user.uid, gid: user.gid, home: &user.home, write: false };
    let shell = admin_helper_command(&words, action, serial)?;
    elevate(&shell, &format!("ntfs-ai needs your password to {verb} the Windows drive \"{}\".", t.shown()), &t.dev, not_done)
}

/// Runs as root, started by the password dialog. Its arguments are our own, and are checked
/// again all the same.
fn root_side(args: &[String]) -> BoxResult<Answer> {
    let [action, dev, rest @ ..] = args else { return Err("missing step or device".into()) };
    if !valid_partition(dev) {
        return Err(format!("{dev} is not a /dev/diskNsM partition").into());
    }
    let user = helper_user(rest)?;
    let serial = super::helper_serial(rest)?;
    if action == "eject" {
        may_eject(dev, serial.as_deref())?;
        return eject_step(dev, &user);
    }
    step(action, dev, &user, serial.as_deref())
}

fn unmounted_step(action: &str, dev: &str, user: &User, id: &crate::Identity) -> BoxResult<Answer> {
    // One ntfs-ai on a volume at a time. Let go before a child takes the same lock. Only now:
    // macOS lets nobody open a volume it has mounted.
    let lock = crate::own_volume(dev, action)?;
    crate::still_allowed(dev, id, action != "health")?;
    match action {
        "health" => health(dev, id),
        "repair" => {
            let state = write_state(dev)?;
            drop(lock);
            repair(dev, user, id, state)
        }
        "undo" => {
            drop(lock);
            undo(dev, id)
        }
        _ => Err(format!("unknown admin step {action}").into()),
    }
}

/// `health`, `repair`, `undo` or `identity`, as root or as a user who can open the device.
fn step(action: &str, dev: &str, user: &User, expect: Option<&str>) -> BoxResult<Answer> {
    let reads = matches!(action, "health" | "identity");
    if let Err(e) = ux::preflight(dev) {
        if action == "health" && ux::error_code(Failure::from(e.clone()).as_ref()) == "bitlocker" {
            return bitlocker_health(dev, e);
        }
        return Err(e.into());
    }
    let mut id = crate::identity(dev)?;
    id.uuid = crate::check_protected(dev, &id, !reads)?;
    match expect {
        Some(s) if !s.eq_ignore_ascii_case(&id.serial) => {
            return Err(format!("{dev} has serial {} (label \"{}\"), not {s}; refusing to write", id.serial, id.label).into())
        }
        None if !reads => return Err(coded("invalid_args", format!("admin {action} needs --expect-serial"))),
        _ => {}
    }
    if action == "identity" {
        let entry = format!("{{\"action\":\"identity\",\"device\":{},\"label\":{},\"serial\":{}}}", json_str(dev), json_str(&id.label), json_str(&id.serial));
        return Ok(Answer { entry, messages: Vec::new() });
    }
    let taken = PutBack::unmount(dev)?;
    let done = unmounted_step(action, dev, user, &id);
    with_put_back(done, taken.put_back() != Some(false), dev)
}

/// Adds the news that macOS could not show the drive again, never in place of the answer: what a
/// check found matters more than the missing Finder icon.
fn with_put_back(done: BoxResult<Answer>, back: bool, dev: &str) -> BoxResult<Answer> {
    if back {
        return done;
    }
    let note = format!("macOS's own mount of {dev} could not be put back; to see the drive in Finder again, run `diskutil mount {dev}` or plug it in again");
    match done {
        Ok(mut a) => {
            a.messages.push(note);
            Ok(a)
        }
        Err(e) => Err(coded(ux::error_code(e.as_ref()), format!("{note}. Before that: {e}"))),
    }
}

// ---------------------------------------------------------------------------------------------
// health

struct Health<'a> {
    device: &'a str,
    label: &'a str,
    serial: Option<&'a str>,
    size: u64,
    free: Option<u64>,
    state: &'a str,
    problems: Vec<String>,
    windows_ready: bool,
    undo_lines: usize,
}

impl Health<'_> {
    fn entry(&self) -> String {
        let problems: Vec<String> = self.problems.iter().map(|p| json_str(p)).collect();
        format!(
            "{{\"action\":\"health\",\"device\":{},\"label\":{},\"serial\":{},\"size_bytes\":{},\"free_bytes\":{},\"state\":{},\"problems\":[{}],\"windows_ready\":{},\"undo_lines\":{}}}",
            json_str(self.device),
            json_str(self.label),
            self.serial.map_or("null".into(), json_str),
            self.size,
            self.free.map_or("null".into(), |f| f.to_string()),
            json_str(self.state),
            problems.join(","),
            self.windows_ready,
            self.undo_lines
        )
    }
}

fn bitlocker_health(dev: &str, why: String) -> BoxResult<Answer> {
    // No label or serial can be read; a volume UUID entry still counts.
    crate::check_not_protected(dev, &crate::Identity::default())?;
    let size = fs_ntfs::block_io::PathIo::open_ro(Path::new(dev)).map(|io| fs_ntfs::block_io::BlockIo::size(&io))?;
    let h = Health { device: dev, label: "", serial: None, size, free: None, state: "bitlocker", problems: vec![why], windows_ready: false, undo_lines: 0 };
    Ok(Answer { entry: h.entry(), messages: vec!["state: bitlocker".into()] })
}

/// Would the engine write to this volume, and if not, why: "ok", "hibernated", "dirty",
/// "journal_pending" or "problems", with what to tell the person. Hibernation goes first:
/// only there can a repair do harm.
fn write_state(dev: &str) -> BoxResult<(&'static str, Option<String>)> {
    let mut io = fs_ntfs::block_io::PathIo::open_ro(Path::new(dev))?;
    let hibernated = matches!(fs_ntfs::fsck::hibernation_io(&mut io), Ok(Some(_)));
    let Err(e) = crate::rust_engine::check_writable(dev) else { return Ok(("ok", None)) };
    let why = e.to_string();
    let code = if hibernated { "hibernated" } else { ux::error_code(Failure::from(format!("write refused: {why}")).as_ref()) };
    Ok(match code {
        "hibernated" => ("hibernated", Some(format!("Windows is hibernated on this drive. {}", ux::fix_for("hibernated").unwrap_or_default()))),
        "dirty" => ("dirty", Some(format!("Windows has to check this drive. {}", ux::fix_for("dirty").unwrap_or_default()))),
        // The same code covers a journal that could not be read, which no repair helps.
        // Offer a repair only when it would work. Windows keeps an older log (LFS 1.x) on USB sticks,
        // which the replay refuses. The plan is the replay's own, and writes nothing.
        "journal_pending" if fs_ntfs::fsck::logfile_state_io(&mut io).is_ok_and(|s| s.needs_replay()) => match fs_ntfs::repair_plan::plan_fsck_io(&mut io, Default::default()) {
            Err(e) => ("dirty", Some(format!("Windows has to finish its last save on this drive; ntfs-ai can't do it here ({e}). {}", ux::fix_for("dirty").unwrap_or_default()))),
            Ok(_) => (
                "journal_pending",
                Some("The last changes made in Windows are waiting in the drive's journal. If the PC it was used on is asleep or was shut down with Fast Startup, start that PC and shut it down fully instead of repairing here.".into()),
            ),
        },
        _ => ("problems", Some(why)),
    })
}

/// What the volume check found, in its own words.
fn findings(dev: &str) -> BoxResult<Vec<String>> {
    let mut io = fs_ntfs::block_io::PathIo::open_ro(Path::new(dev))?;
    let found = fs_ntfs::fsck::check_io(&mut io)?.findings;
    let mut text: Vec<String> = found.iter().take(20).map(|f| format!("{f:?}")).collect();
    if found.len() > 20 {
        text.push(format!("and {} more", found.len() - 20));
    }
    Ok(text)
}

fn health(dev: &str, id: &crate::Identity) -> BoxResult<Answer> {
    let fs = fs_ntfs::facade::Filesystem::mount(dev)?;
    let vi = fs.volume_info()?;
    let size = vi.total_clusters * u64::from(vi.cluster_size);
    let free = fs.volume_stats().ok().map(|s| s.free_clusters * u64::from(vi.cluster_size));
    drop(fs);
    let (mut state, why) = write_state(dev)?;
    let mut problems: Vec<String> = why.into_iter().collect();
    let mut damaged = false;
    let windows_ready = match crate::winready::scan(dev) {
        Ok(r) => {
            if r.check_problems > 0 {
                damaged = true;
                problems.extend(findings(dev)?);
            }
            if r.unreadable > 0 {
                damaged = true;
                problems.push(format!("{} files or folders could not be read", r.unreadable));
            }
            // These don't make the drive unhealthy, but they are why windows_ready is false.
            if !r.bad_names.is_empty() {
                problems.push(format!("{} names Windows can't open", r.bad_names.len()));
            }
            if !r.case_clashes.is_empty() {
                problems.push(format!("{} names that differ only by case (Windows shows one)", r.case_clashes.len()));
            }
            if !r.locked.is_empty() {
                problems.push(format!("{} files and folders only a Windows administrator can open (ntfs-ai fix-permissions corrects that)", r.locked.len()));
            }
            r.ready()
        }
        Err(e) => {
            // A drive that went away is a failed check, not a damaged drive.
            if crate::boot_serial(dev)? != id.serial {
                return Err(coded("serial_mismatch", format!("{dev} changed to another drive during the check")));
            }
            damaged = true;
            problems.push(format!("the check could not finish: {e}"));
            false
        }
    };
    if damaged && state == "ok" {
        state = "problems";
    }
    let undo_lines = if state == "ok" || state == "problems" { undo_lines(dev, id)? } else { 0 };
    let h = Health { device: dev, label: &id.label, serial: Some(&id.serial), size, free, state, problems, windows_ready, undo_lines };
    Ok(Answer { entry: h.entry(), messages: vec![format!("\"{}\": state {state}", id.label)] })
}

// ---------------------------------------------------------------------------------------------
// repair and undo: the ordinary commands, in a child

/// Run this same binary with `--json` on the volume `id` and return its JSON object, whether or not
/// it was ok.
fn ntfs_ai(id: &crate::Identity, args: &[&str]) -> BoxResult<serde_json::Value> {
    let out = crate::with_seen_uuid(&mut Command::new(std::env::current_exe()?), id).arg("--json").args(args).stdin(Stdio::null()).output()?;
    serde_json::from_slice(&out.stdout).map_err(|_| format!("ntfs-ai {} ended without a result: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()).into())
}

fn failure(v: &serde_json::Value) -> Failure {
    coded(known_code(v["code"].as_str().unwrap_or_default()), v["error"].as_str().unwrap_or("failed without saying why").to_string())
}

fn messages(v: &serde_json::Value) -> Vec<String> {
    v["messages"].as_array().into_iter().flatten().filter_map(|m| m.as_str().map(str::to_string)).collect()
}

/// Lines `undo` reversed, or would: an entry that is ok.
fn ok_lines(v: &serde_json::Value) -> usize {
    v["entries"].as_array().into_iter().flatten().filter(|e| e["ok"] == true).count()
}

/// How many lines of the last batch `undo` could reverse now: none where `undo` would be refused.
fn undo_lines(dev: &str, id: &crate::Identity) -> BoxResult<usize> {
    Ok(ok_lines(&ntfs_ai(id, &["--dry-run", "undo", dev])?))
}

fn undo(dev: &str, id: &crate::Identity) -> BoxResult<Answer> {
    let v = ntfs_ai(id, &["--allow-device", "--expect-serial", &id.serial, "undo", dev])?;
    if v["ok"] != true {
        return Err(failure(&v));
    }
    Ok(Answer { entry: format!("{{\"action\":\"undo\",\"device\":{},\"lines\":{}}}", json_str(dev), ok_lines(&v)), messages: messages(&v) })
}

fn repair(dev: &str, user: &User, id: &crate::Identity, (state, why): (&'static str, Option<String>)) -> BoxResult<Answer> {
    if state != "journal_pending" {
        let why = why.unwrap_or_else(|| "the journal holds no work, so there is nothing to repair".into());
        let fix = if state == "problems" { ux::fix_for("dirty").map(|f| format!("\n{f}")).unwrap_or_default() } else { String::new() };
        // The app turns "dirty" into "plug it into a Windows PC".
        let code = if state == "dirty" { "dirty" } else { "unsupported_state" };
        return Err(coded(code, format!("{dev} was not repaired (state {state}): {why}{fix}")));
    }
    let dir = PathBuf::from(&user.home).join("Library/Application Support/ntfs-ai/repairs");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    let file = dir.join(format!("{}-{now}.undo", id.serial));
    as_user(user, || std::fs::create_dir_all(&dir))?.map_err(|e| format!("{}: {e}; nothing written", dir.display()))?;
    let path = file.to_string_lossy().into_owned();
    let v = ntfs_ai(id, &["--allow-device", "--expect-serial", &id.serial, "replay-log", dev, "--undo", &path]);
    let saved = if as_user(user, || file.exists())? { format!(" (what the repair overwrote is saved in {path})") } else { String::new() };
    let v = v.map_err(|e| format!("{e}{saved}"))?;
    if v["ok"] != true {
        let e = failure(&v);
        return Err(coded(ux::error_code(e.as_ref()), format!("{e}{saved}")));
    }
    // The repair is done; a check that fails now must not read as a repair that failed.
    let after = match write_state(dev) {
        Ok(("ok", _)) => if findings(dev).is_ok_and(|f| f.is_empty()) { "ok" } else { "problems" },
        Ok((s, _)) => s,
        Err(_) => "problems",
    };
    let entry = format!("{{\"action\":\"repair\",\"device\":{},\"undo_file\":{},\"state\":{}}}", json_str(dev), json_str(&path), json_str(after));
    Ok(Answer { entry, messages: messages(&v) })
}

// ---------------------------------------------------------------------------------------------
// eject

/// How long a mount process gets to finish its check after its volume is unmounted. The check
/// reads every file record, which takes minutes on a big, slow drive.
const CLOSE_WAIT: Duration = Duration::from_secs(20 * 60);

fn eject(t: &Target, serial: Option<&str>) -> BoxResult<Answer> {
    // Usually only root can read the number; then the root side compares it.
    if let Some(s) = serial.filter(|_| crate::boot_serial(&t.dev).is_ok()) {
        eject_the_same(&t.dev, s)?;
    }
    let mut user = user_from_uid(unsafe { libc::getuid() })?;
    user.home = crate::user_home().to_string_lossy().into_owned();
    match eject_step(&t.dev, &user) {
        Err(e) if e.downcast_ref::<NotAllowed>().is_some() => with_password(t, "eject", serial, "eject", &format!("the drive was not ejected ({e})")),
        done => done,
    }
}

/// Disk numbers are used again: is `dev` still the drive the person meant?
fn eject_the_same(dev: &str, serial: &str) -> BoxResult<()> {
    let now = crate::boot_serial(dev).map_err(|e| format!("{dev}: could not read which drive this is ({e}); it was not ejected"))?;
    if !now.eq_ignore_ascii_case(serial) {
        return Err(coded("serial_mismatch", format!("{dev} is now another drive (serial {now}, not {serial}); it was not ejected")));
    }
    Ok(())
}

/// As root, eject only what the app may offer: a Windows drive, or one open in ntfs-ai. The drive's
/// first sector decides where macOS cannot: exFAT has the same partition type, and after the user's
/// own try nothing may have the drive open any more.
fn may_eject(dev: &str, serial: Option<&str>) -> BoxResult<()> {
    if let Some(s) = serial {
        return eject_the_same(dev, s);
    }
    let locked = || ux::preflight(dev).is_err_and(|e| ux::error_code(Failure::from(e).as_ref()) == "bitlocker");
    let macos_says_so = || super::diskutil_plist(&["info", "-plist", dev]).is_ok_and(|r| parse_disk_info(&r).fs_type.as_deref() == Some("ntfs"));
    if crate::boot_serial(dev).is_ok() || locked() || running().iter().any(|p| p.dev == dev) || macos_says_so() {
        return Ok(());
    }
    Err(coded("invalid_args", format!("{dev} is not a Windows (NTFS) drive; it was not ejected")))
}

/// macOS wants an administrator for this unmount or eject.
#[derive(Debug)]
struct NotAllowed(String);

impl std::fmt::Display for NotAllowed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotAllowed {}

/// Run diskutil and sort a failure: not allowed (ask for the password) or in use. `foreign`:
/// the mount is root's, so a failure that does not say "in use" is taken as not allowed.
fn diskutil(args: &[&str], what: &str, foreign: bool) -> BoxResult<()> {
    let out = Command::new(DISKUTIL).args(args).stdin(Stdio::null()).output()?;
    if out.status.success() {
        return Ok(());
    }
    let said = format!("{} {}", String::from_utf8_lossy(&out.stdout).trim(), String::from_utf8_lossy(&out.stderr).trim()).trim().to_string();
    if needs_admin(&said, foreign) && unsafe { libc::geteuid() } != 0 {
        return Err(Box::new(NotAllowed(said)));
    }
    Err(coded("busy", format!("{what} could not be ejected; close what is using it and try again. Don't unplug the drive yet ({said})")))
}

fn needs_admin(said: &str, foreign: bool) -> bool {
    let l = said.to_lowercase();
    let in_use = ["busy", "in use", "dissent"].iter().any(|w| l.contains(w));
    (foreign && !in_use) || ["privilege", "not permitted", "permission", "not authorized", "must be root", "-69888"].iter().any(|w| l.contains(w))
}

/// Close everything ntfs-ai has open on the disk, wait until each of its processes has ended,
/// and eject the disk. "Safe to unplug" only when all of it is seen to have worked.
fn eject_step(dev: &str, user: &User) -> BoxResult<Answer> {
    let disk = whole_disk(dev).ok_or_else(|| format!("{dev} is not a partition"))?;
    let on_disk = |d: &str| d == disk || whole_disk(d).as_deref() == Some(disk.as_str());
    let ours: Vec<Proc> = running().into_iter().filter(|p| on_disk(&p.dev)).collect();
    // Look at them all before closing any.
    let mut open = Vec::new();
    for p in ours {
        let label = super::diskutil_plist(&["info", "-plist", &p.dev]).ok().and_then(|r| parse_disk_info(&r).volume_name);
        match mount_of(&p, label.as_deref()) {
            Some(m) => open.push((p, m)),
            None => return Err(coded("busy", format!("ntfs-ai is still working on {}; wait for it to finish (or press Ctrl-C where it runs), then eject again. Don't unplug the drive yet", p.dev))),
        }
    }
    let mut messages = Vec::new();
    for (p, m) in open {
        let log = p.serial.as_ref().map(|s| Path::new(&user.home).join("Library/Logs").join(format!("ntfs-ai-{}.log", s.to_ascii_uppercase())));
        let log_start = log.as_ref().and_then(|l| as_user(user, || std::fs::metadata(l)).ok()?.ok()).map_or(0, |m| m.len());
        diskutil(&["unmount", &m.on], &m.on, m.owner != unsafe { libc::geteuid() })?;
        let deadline = Instant::now() + CLOSE_WAIT;
        while running().iter().any(|q| q.pid == p.pid) {
            if Instant::now() > deadline {
                return Err(coded("busy", format!("ntfs-ai is still checking {} after {} minutes; don't unplug the drive yet, and eject again later", p.dev, CLOSE_WAIT.as_secs() / 60)));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        if m.writable {
            // The process ending proves nothing by itself: it may have crashed. Its own last
            // words, or the volume itself when it can be read, must say it closed clean.
            let said = log.as_ref().map(|l| read_from(user, l, log_start)).unwrap_or_default();
            let clean = match write_state(&p.dev) {
                Ok((state, _)) => state == "ok",
                Err(_) => closed_clean(&said),
            };
            if !clean {
                return Err(coded_fix("dirty", format!("{} is closed, but ntfs-ai could not confirm that it checks clean, so it was not ejected. To unplug it anyway, eject it again; then let Windows check it", p.dev)));
            }
        }
        messages.push(format!("closed {}", m.on));
    }
    // Last look before "safe to unplug": any ntfs-ai that holds the volume holds this lock,
    // however it was started.
    if can_open(dev, false) {
        crate::own_volume(dev, "eject").map_err(|e| coded("busy", format!("{e}. Don't unplug the drive yet")))?;
    }
    diskutil(&["eject", &disk], &disk, false)?;
    if mounts().iter().any(|m| on_disk(&m.from)) || running().iter().any(|p| on_disk(&p.dev)) {
        return Err(coded("busy", format!("{disk} is in use again; don't unplug the drive yet")));
    }
    messages.push(format!("{disk} is ejected and safe to unplug"));
    Ok(Answer { entry: format!("{{\"action\":\"eject\",\"device\":{},\"safe_to_unplug\":true}}", json_str(dev)), messages })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_reads_the_mounts_log_as_the_user() {
        let root = crate::invoker::sys::PretendRoot::new("log");
        let log = root.0.join("x.log");
        root.open(|| std::fs::write(&log, "old\nnew\n")).unwrap();
        let user = user_from_uid(unsafe { libc::getuid() }).unwrap();
        assert_eq!(read_from(&user, &log, 4), "new\n");
        assert_eq!(read_from(&user, &root.0.join("none"), 0), "");
    }

    #[test]
    fn root_ejects_only_windows_drives_and_only_the_one_meant() {
        let dir = std::env::temp_dir().join(format!("ntfs-ai-eject-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let disk = |name: &str, oem: &[u8; 8]| {
            let mut boot = vec![0u8; 8192];
            boot[3..11].copy_from_slice(oem);
            boot[0x48..0x50].copy_from_slice(&0x1A2B_3C4D_5E6F_7081u64.to_le_bytes());
            let p = dir.join(name);
            std::fs::write(&p, boot).unwrap();
            p.to_str().unwrap().to_string()
        };
        let (ntfs, locked, exfat) = (disk("n", b"NTFS    "), disk("b", b"-FVE-FS-"), disk("e", b"EXFAT   "));
        let code = |dev: &str, serial| may_eject(dev, serial).map_err(|e| ux::error_code(e.as_ref()));
        let got = [
            code(&ntfs, None), code(&locked, None), code(&exfat, None), code("/dev/none", None),
            code(&ntfs, Some("1a2b3c4d5e6f7081")), code(&ntfs, Some("0000000000000001")), code(&locked, Some("1A2B3C4D5E6F7081")),
        ];
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, [Ok(()), Ok(()), Err("invalid_args"), Err("invalid_args"), Ok(()), Err("serial_mismatch"), Err("other")]);
    }

    #[test]
    fn a_lost_mount_never_hides_what_a_check_found() {
        let found = || Ok(Answer { entry: "{\"state\":\"problems\"}".into(), messages: vec!["state problems".into()] });
        let a = with_put_back(found(), false, "/dev/disk4s1").ok().expect("still an answer");
        assert!(a.entry.contains("problems") && a.messages.len() == 2 && a.messages[1].contains("could not be put back"));
        assert_eq!(with_put_back(found(), true, "/dev/disk4s1").ok().unwrap().messages.len(), 1);
        assert!(with_put_back(Err("no".into()), false, "/dev/disk4s1").is_err());
    }

    #[test]
    fn health_entry_matches_the_contract() {
        let mut h = Health {
            device: "/dev/disk4s1", label: "OLD PC", serial: Some("1A2B3C4D5E6F7081"), size: 500107862016, free: Some(120034123776),
            state: "ok", problems: vec![], windows_ready: true, undo_lines: 0,
        };
        assert_eq!(
            h.entry(),
            r#"{"action":"health","device":"/dev/disk4s1","label":"OLD PC","serial":"1A2B3C4D5E6F7081","size_bytes":500107862016,"free_bytes":120034123776,"state":"ok","problems":[],"windows_ready":true,"undo_lines":0}"#
        );
        (h.serial, h.free, h.problems) = (None, None, vec!["a \"b\"".into()]);
        assert!(h.entry().contains(r#""serial":null,"#) && h.entry().contains(r#""free_bytes":null,"#) && h.entry().contains(r#""problems":["a \"b\""]"#));
    }

    #[test]
    fn answers_keep_codes_fixes_and_odd_labels() {
        let entry = "{\"label\":\"A \\\"q\\\" \\\\ é 日本 🎒\"}";
        let a = read_answer(&format!("{{\"ok\":true,\"entry\":{},\"messages\":[\"one\\ntwo\"]}}", json_str(entry))).unwrap();
        assert_eq!((a.entry.as_str(), a.messages[0].as_str()), (entry, "one\ntwo"));
        let e = read_answer(r#"{"ok":false,"code":"dirty","message":"m\nTo fix: x"}"#).unwrap_err();
        assert_eq!((ux::error_code(e.as_ref()), e.to_string().as_str()), ("dirty", "m\nTo fix: x"));
        let e = read_answer(r#"{"ok":false,"code":"made_up","message":"m"}"#).unwrap_err();
        assert_eq!(ux::error_code(e.as_ref()), "other");
    }

    #[test]
    fn only_a_refusal_of_rights_asks_for_the_password() {
        assert!(needs_admin("Unmount failed: kDAReturnNotPrivileged", false) && needs_admin("Operation not permitted", false));
        assert!(needs_admin("Unmount failed for /Volumes/X", true) && !needs_admin("Unmount failed for /Volumes/X", false));
        assert!(!needs_admin("disk4 was already busy", true) && !needs_admin("Unmount was dissented by PID 12 (Finder)", true));
    }
}
