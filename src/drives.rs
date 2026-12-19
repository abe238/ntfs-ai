//! `ntfs-ai drives`, `ntfs-ai open <device>` and `ntfs-ai autostart`: find NTFS partitions and
//! open one in Finder in one step. The parsing and text builders live in drives_parse.rs
//! (no system access, unit-tested); this file runs the system tools.
//!
//! The root-side work of `open` is a hidden mode of this same binary (`open --root-helper`),
//! so the serial number, the protected-volume list and the unmount are all handled by Rust
//! code running as root, and the one password dialog runs a single fixed command line.

#[path = "admin.rs"]
mod admin;
#[cfg(target_os = "macos")]
#[path = "helper.rs"]
pub mod helper;
#[path = "drives_parse.rs"]
pub mod parse;

use crate::invoker::{as_invoker, as_user, user_from_uid, User};
use crate::{human, json_str, BoxResult};
use parse::*;
#[cfg(target_os = "macos")]
pub(crate) use admin::{mounts, same_path};
#[cfg(target_os = "macos")]
pub(crate) use parse::DOOR;
#[cfg(all(test, target_os = "macos"))]
pub(crate) use parse::is_our_mount;
pub(crate) use parse::volume_dir_name;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const DISKUTIL: &str = "/usr/sbin/diskutil";

/// Called from main's `run` before the volume-based commands; `None` means not ours.
pub fn dispatch(args: &[String], write: bool, dry_run: bool, expect: Option<&str>) -> Option<BoxResult<()>> {
    match args[0].as_str() {
        "drives" => Some(if args.len() == 1 { drives() } else { Err("drives takes no arguments; see --help".into()) }),
        "open" => Some(open(&args[1..], write, dry_run, expect)),
        "admin" => Some(admin::run(&args[1..])),
        "autostart" => Some(autostart(&args[1..])),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// drives

enum Serial {
    Known(String),
    NeedsSudo,
    Unavailable,
}

struct Entry {
    device: String,
    label: String,
    size_bytes: Option<u64>,
    size_text: String,
    fs: &'static str, // "ntfs" or "unverified"
    mounted_at: Option<String>,
    read_only: Option<bool>,
    uuid: Option<String>,
    serial: Serial,
    protected: bool,
    /// Where ntfs-ai itself has the volume mounted, and whether read-write.
    opened: Option<(String, bool)>,
}

fn capture(prog: &str, args: &[&str]) -> BoxResult<String> {
    let out = Command::new(prog).args(args).stdin(Stdio::null()).output().map_err(|e| format!("{prog}: {e}"))?;
    if !out.status.success() {
        return Err(format!("{prog} {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()).into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn diskutil_plist(args: &[&str]) -> BoxResult<Pv> {
    Ok(parse_plist(&capture(DISKUTIL, args)?)?)
}

/// diskutil takes accents apart (e + ´); Windows, `info` and the protected list have them whole.
fn composed(label: String) -> String {
    unicode_normalization::UnicodeNormalization::nfc(label.as_str()).collect()
}

/// The volume label as macOS has it; empty when the volume has none.
pub fn label(dev: &str) -> BoxResult<String> {
    let info = parse_disk_info(&diskutil_plist(&["info", "-plist", dev])?);
    Ok(info.volume_name.map(composed).unwrap_or_default())
}

fn serial_of(dev: &str) -> Serial {
    match crate::boot_serial(dev) {
        Ok(s) => Serial::Known(s),
        Err(e) => match e.downcast_ref::<std::io::Error>() {
            Some(io) if io.kind() == std::io::ErrorKind::PermissionDenied => Serial::NeedsSudo,
            _ => Serial::Unavailable,
        },
    }
}

fn is_protected(dev: &str, label: &str, serial: &Serial) -> bool {
    let serial = match serial {
        Serial::Known(s) => s.clone(),
        _ => String::new(),
    };
    crate::check_not_protected(dev, &crate::Identity { label: label.to_string(), serial, uuid: None }).is_err()
}

fn list_mac() -> BoxResult<Vec<Entry>> {
    let list = diskutil_plist(&["list", "-plist"])?;
    let running = admin::running();
    let mut out = Vec::new();
    for part in parse_disk_list(&list) {
        let info = diskutil_plist(&["info", "-plist", &part.device]).map(|r| parse_disk_info(&r)).unwrap_or_default();
        let known = info.volume_name.clone().or(part.label.clone());
        let opened = admin::opened_at(&running, &part.device, known.as_deref());
        // A volume ntfs-ai serves is NTFS, whatever macOS can tell about it unmounted.
        let Some(verdict) = opened.as_ref().map(|_| FsVerdict::Ntfs).or_else(|| classify(&part, &info)) else { continue };
        let label = known.or_else(|| opened.as_ref().and_then(|(mp, _)| mp.rsplit('/').next().map(str::to_string))).map(composed).unwrap_or_default();
        let serial = serial_of(&part.device);
        let size = info.size.or(Some(part.size).filter(|s| *s > 0));
        out.push(Entry {
            protected: is_protected(&part.device, &label, &serial),
            device: part.device,
            size_bytes: size,
            size_text: size.map(human).unwrap_or_default(),
            fs: if verdict == FsVerdict::Ntfs { "ntfs" } else { "unverified" },
            mounted_at: info.mount_point.or(part.mount_point),
            read_only: info.writable.map(|w| !w).filter(|_| opened.is_none()),
            uuid: info.uuid,
            label,
            serial,
            opened,
        });
    }
    Ok(out)
}

fn list_linux() -> BoxResult<Vec<Entry>> {
    let json = capture("lsblk", &["-J", "-p", "-o", "NAME,FSTYPE,LABEL,SIZE,MOUNTPOINT"])?;
    let mut out = Vec::new();
    for p in parse_lsblk(&json)? {
        let label = p.label.clone().unwrap_or_default();
        let serial = serial_of(&p.device);
        out.push(Entry {
            protected: is_protected(&p.device, &label, &serial),
            device: p.device,
            size_bytes: None,
            size_text: p.size,
            fs: "ntfs",
            mounted_at: p.mount_point,
            read_only: None,
            uuid: None,
            label,
            serial,
            opened: None,
        });
    }
    Ok(out)
}

fn list_drives() -> BoxResult<Vec<Entry>> {
    if cfg!(target_os = "macos") { list_mac() } else { list_linux() }
}

fn opt_json(v: &Option<String>) -> String {
    v.as_deref().map_or("null".into(), json_str)
}

fn drives() -> BoxResult<()> {
    let entries = list_drives()?;
    if entries.is_empty() {
        out!("no NTFS partitions found");
    }
    for e in &entries {
        let (serial_txt, serial_json) = match &e.serial {
            Serial::Known(s) => (s.clone(), json_str(s)),
            Serial::NeedsSudo => ("needs sudo".to_string(), "null".to_string()),
            Serial::Unavailable => ("unreadable".to_string(), "null".to_string()),
        };
        let mounted = match (&e.mounted_at, e.read_only) {
            _ if e.opened.is_some() => {
                let (mp, rw) = e.opened.as_ref().unwrap();
                format!("opened by ntfs-ai {} at {mp}", if *rw { "read-write" } else { "read-only" })
            }
            (Some(mp), Some(true)) => format!("mounted read-only at {mp}"),
            (Some(mp), Some(false)) => format!("mounted read-write at {mp}"),
            (Some(mp), None) => format!("mounted at {mp}"),
            (None, _) => "not mounted".to_string(),
        };
        let fs_note = if e.fs == "unverified" { " (type unverified: not mounted; NTFS or exFAT)" } else { "" };
        out!("{}  \"{}\"  {}{}", e.device, e.label, e.size_text, fs_note);
        out!("    {mounted}");
        out!("    serial: {serial_txt}");
        out!("    protected: {}", if e.protected { "yes (ntfs-ai will not open or write it)" } else { "no" });
        crate::emit_entry(format!(
            "{{\"device\":{},\"label\":{},\"size_bytes\":{},\"size\":{},\"fs\":{},\"mounted_at\":{},\"read_only\":{},\"uuid\":{},\"serial\":{serial_json},\"serial_status\":{},\"protected\":{},\"opened_at\":{},\"opened_writable\":{}}}",
            json_str(&e.device),
            json_str(&e.label),
            e.size_bytes.map_or("null".into(), |b| b.to_string()),
            json_str(&e.size_text),
            json_str(e.fs),
            opt_json(&e.mounted_at),
            e.read_only.map_or("null".to_string(), |b| b.to_string()),
            opt_json(&e.uuid),
            json_str(match e.serial {
                Serial::Known(_) => "known",
                Serial::NeedsSudo => "needs_sudo",
                Serial::Unavailable => "unavailable",
            }),
            e.protected,
            e.opened.as_ref().map_or("null".into(), |(mp, _)| json_str(mp)),
            e.opened.as_ref().map_or("null".to_string(), |(_, rw)| rw.to_string())
        ));
    }
    Ok(())
}

pub use crate::names_resolve::Named;

/// The attached NTFS partitions by name. A readable volume's own label is used, not diskutil's:
/// diskutil keeps showing the old one after `ntfs-ai label`, and may have none at all.
pub fn named() -> BoxResult<Vec<Named>> {
    let name = |e: Entry| {
        let own = if matches!(e.serial, Serial::Known(_)) { crate::rust_engine::label(&e.device).ok() } else { None };
        Named { label: own.unwrap_or(e.label), device: e.device, size_text: e.size_text }
    };
    Ok(list_drives()?.into_iter().map(name).collect())
}

// ---------------------------------------------------------------------------------------------
// open

/// The partition a user named for `open` or `admin`, checked as far as a normal user can.
struct Target {
    dev: String,
    label: String,
}

impl Target {
    fn shown(&self) -> &str {
        if self.label.is_empty() { &self.dev } else { &self.label }
    }
}

fn target(dev_arg: &str, cmd: &str) -> BoxResult<Target> {
    if unsafe { libc::geteuid() } == 0 {
        return Err(format!("run `ntfs-ai {cmd}` as your normal user, not with sudo: it shows the password dialog itself").into());
    }
    let dev = normalize_partition(dev_arg);
    if !valid_partition(&dev) {
        return Err(format!("{dev_arg} is not a partition like /dev/disk4s1 (see `ntfs-ai drives`)").into());
    }
    let info = diskutil_plist(&["info", "-plist", &dev]).map(|r| parse_disk_info(&r)).map_err(|_| format!("{dev}: diskutil does not know this device (see `ntfs-ai drives`)"))?;
    if let Some(fs) = info.fs_type.as_deref().filter(|f| *f != "ntfs") {
        return Err(format!("{dev} is {fs}, not NTFS").into());
    }
    Ok(Target { dev, label: info.volume_name.map(composed).unwrap_or_default() })
}

impl Target {
    /// Refuse before any prompt. The serial is usually root-only, so serial entries are
    /// checked again by the step itself.
    fn refuse_protected(&self, write: bool) -> BoxResult<()> {
        let serial = crate::boot_serial(&self.dev).unwrap_or_default();
        crate::check_protected(&self.dev, &crate::Identity { label: self.label.clone(), serial, uuid: None }, write).map(drop)
    }
}

fn open(args: &[String], write: bool, dry_run: bool, expect: Option<&str>) -> BoxResult<()> {
    if !cfg!(target_os = "macos") {
        return Err("open is for macOS; on Linux the kernel mounts NTFS itself (use `ntfs-ai mount`)".into());
    }
    if args.first().map(String::as_str) == Some("--root-helper") {
        admin::answer(root_helper(&args[1..], write));
        return Ok(());
    }
    let [dev_arg] = args else { return Err("usage: ntfs-ai open <device> [--write] [--expect-serial <serial>], for example ntfs-ai open /dev/disk4s1".into()) };
    if dev_arg.starts_with("--") {
        return Err(format!("unknown option {dev_arg}; see --help").into());
    }
    if dry_run {
        return Err(admin::coded("invalid_args", "open has no --dry-run: it opens the drive for real; nothing was opened".into()));
    }
    if let Some(s) = expect.filter(|s| !valid_serial(s)) {
        return Err(admin::coded("invalid_args", format!("--expect-serial takes 16 hex digits, not {s:?}")));
    }
    let t = target(dev_arg, "open")?;
    t.refuse_protected(write)?;
    if write {
        crate::mount::may_write()?;
    }
    admin::refuse_open_in_ntfs_ai(&t.dev)?;
    let (dev, what) = (&t.dev, t.shown());

    let mut user = user_from_uid(unsafe { libc::getuid() })?;
    let mp = if admin::can_open(dev, write) {
        user.home = crate::user_home().to_string_lossy().into_owned();
        mount_step(dev, &user, write, expect)?
    } else {
        let exe = std::env::current_exe()?.canonicalize()?.to_string_lossy().into_owned();
        let shell = helper_command(&HelperArgs { exe: &exe, dev, user: &user.name, uid: user.uid, gid: user.gid, home: &user.home, write }, expect)?;
        let prompt = format!("ntfs-ai needs your password to open the Windows drive \"{what}\" in Finder.");
        admin::elevate(&shell, &prompt, dev, "the drive was not opened")?.entry
    };
    // Tests and scripts that must not put anything on the screen set NO_PROMPT.
    let shown = admin::no_prompt() || Command::new("/usr/bin/open").arg(&mp).status().is_ok_and(|s| s.success());
    out!("{what} is mounted {} at {mp}; eject it in Finder when done", if write { "read-write (preview)" } else { "read-only" });
    if !shown {
        return Err(format!("mounted at {mp} but `open` could not show it in Finder").into());
    }
    Ok(())
}

fn flag_value(args: &[String], flag: &str) -> BoxResult<String> {
    let i = args.iter().position(|a| a == flag).ok_or_else(|| format!("missing {flag}"))?;
    args.get(i + 1).cloned().ok_or_else(|| format!("{flag} needs a value").into())
}

/// The user the root side works for, from its own command line, checked against the system's
/// account list. An unknown name would make the protected list silently come up empty.
fn helper_user(args: &[String]) -> BoxResult<User> {
    if unsafe { libc::geteuid() } != 0 {
        return Err("--root-helper must run as root".into());
    }
    let name = flag_value(args, "--user")?;
    let uid: u32 = flag_value(args, "--uid")?.parse().map_err(|_| "bad --uid")?;
    let gid: u32 = flag_value(args, "--gid")?.parse().map_err(|_| "bad --gid")?;
    let user = user_from_uid(uid)?;
    if !valid_user(&name) || user.name != name || user.gid != gid || user.home != flag_value(args, "--home")? {
        return Err(format!("--user, --gid or --home does not match the account with uid {uid}").into());
    }
    // The same variables sudo sets: they point the protected list and file ownership at the user.
    std::env::set_var("SUDO_USER", &user.name);
    std::env::set_var("SUDO_UID", uid.to_string());
    std::env::set_var("SUDO_GID", gid.to_string());
    Ok(user)
}

/// The serial number the user side was given, if any.
fn helper_serial(args: &[String]) -> BoxResult<Option<String>> {
    args.iter().any(|a| a == "--serial").then(|| flag_value(args, "--serial")).transpose()
}

/// Is this the drive the person chose? Disk numbers are used again, and the password dialog can
/// stay up for as long as it likes.
fn expected(dev: &str, id: &crate::Identity, expect: Option<&str>) -> BoxResult<()> {
    match expect {
        Some(s) if !s.eq_ignore_ascii_case(&id.serial) => {
            Err(admin::coded("serial_mismatch", format!("{dev} is now another drive (label \"{}\", serial {}, not {s}); nothing was opened", id.label, id.serial)))
        }
        _ => Ok(()),
    }
}

/// Runs as root, started by the password dialog. Hidden: the arguments are our own.
fn root_helper(args: &[String], write: bool) -> BoxResult<admin::Answer> {
    let dev = args.first().cloned().ok_or("missing device")?;
    if !valid_partition(&dev) {
        return Err(format!("{dev} is not a /dev/diskNsM partition").into());
    }
    let user = helper_user(args)?;
    let serial = helper_serial(args)?;
    Ok(admin::Answer { entry: mount_step(&dev, &user, write, serial.as_deref())?, messages: Vec::new() })
}

/// Take macOS's own mount away and serve `dev` from a separate process; returns the mount
/// point. Runs as root, or as the user when the device is theirs (an attached image). `expect`:
/// the serial number of the drive that was asked for. Without it, the drive found first is the one.
fn mount_step(dev: &str, user: &User, write: bool, expect: Option<&str>) -> BoxResult<String> {
    use std::os::unix::process::CommandExt;
    if write {
        crate::mount::may_write()?;
    }
    crate::ux::preflight(dev)?;
    let mut id = crate::identity(dev)?;
    expected(dev, &id, expect)?;
    id.uuid = crate::check_protected(dev, &id, write)?;
    let dir = if unsafe { libc::geteuid() } == 0 { PathBuf::from("/Volumes") } else { PathBuf::from(&user.home).join("NTFS") };
    let mp = dir.join(volume_dir_name(&id.label)).to_string_lossy().into_owned();
    if admin::mounts().iter().any(|m| admin::same_path(&m.on, &mp) && m.from != dev) {
        return Err(format!("{mp} is already in use; eject it first").into());
    }

    let log_path = PathBuf::from(&user.home).join("Library/Logs").join(format!("ntfs-ai-{}.log", id.serial));
    // Made as the user, never as root: root following a link planted there could be led anywhere.
    let log = as_user(user, || {
        std::fs::create_dir_all(log_path.parent().unwrap())?;
        std::fs::OpenOptions::new().create(true).append(true).open(&log_path)
    })?
    .map_err(|e| format!("{}: {e}", log_path.display()))?;
    let log_start = log.metadata()?.len();

    // Take macOS's own read-only mount away, then serve the volume ourselves.
    let taken = admin::PutBack::unmount(dev)?;
    let restore = |why: String| -> Box<dyn std::error::Error> {
        let note = match taken.put_back() {
            None => "",
            Some(true) => " (macOS's own mount was put back)",
            Some(false) => " (could not put macOS's own mount back: run `diskutil mount`)",
        };
        format!("{why}{note}").into()
    };
    if let Err(e) = crate::still_allowed(dev, &id, write) {
        return Err(admin::coded(crate::ux::error_code(e.as_ref()), restore(e.to_string()).to_string()));
    }
    if write {
        // Say why here, with the fix. macOS lets nobody look this far while it has the mount.
        if let Err(e) = crate::rust_engine::check_writable(dev) {
            return Err(restore(crate::ux::with_fix(&format!("mount is refused: {e}"))));
        }
    }

    let mut cmd = Command::new(std::env::current_exe()?);
    if write {
        crate::with_seen_uuid(&mut cmd, &id).args(["--allow-device", "--expect-serial", &id.serial, "--write"]);
    }
    cmd.args(["mount", dev, &mp]).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    // Its own session, so it keeps running after this helper and the dialog's shell exit.
    unsafe {
        cmd.pre_exec(|| {
            for s in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                libc::signal(s, libc::SIG_DFL); // PutBack ignores them in this process
            }
            libc::setsid();
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Err(restore(format!("could not start the mount: {e}"))),
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if let Some((at, _)) = admin::opened_at(&admin::running(), dev, Some(&id.label)) {
            taken.keep_away();
            return Ok(at);
        }
        if let Ok(Some(st)) = child.try_wait() {
            let said = admin::read_from(user, &log_path, log_start);
            let why = said.lines().rev().find_map(|l| l.strip_prefix("ntfs-ai: ")).map(|l| format!(": {l}")).unwrap_or_default();
            return Err(restore(format!("the mount exited ({st}){why}; see {}", log_path.display())));
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(restore(format!("{mp} did not appear within 30 seconds; see {}", log_path.display())));
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

// ---------------------------------------------------------------------------------------------
// autostart

fn home() -> BoxResult<PathBuf> {
    Ok(crate::invoker::env_home().ok_or("HOME is not set")?)
}

/// Tests point this at a temp dir; it also makes install/uninstall skip launchctl.
const AGENTS_ENV: &str = "NTFSW_LAUNCHAGENTS_DIR";
const STATE_ENV: &str = "NTFSW_STATE_DIR";

fn agents_override() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(home) = crate::invoker::sys::home() {
        return Some(home.join("LaunchAgents"));
    }
    std::env::var_os(AGENTS_ENV).map(PathBuf::from)
}

pub(crate) fn agent_path() -> BoxResult<PathBuf> {
    let dir = match agents_override() {
        Some(d) => d,
        None => home()?.join("Library/LaunchAgents"),
    };
    Ok(dir.join(format!("{AUTOSTART_LABEL}.plist")))
}

/// Run `f`, file calls on autostart's own files, as the person root works for (under sudo).
fn at_home<T>(f: impl FnOnce() -> T) -> BoxResult<T> {
    as_invoker(&home().unwrap_or_else(|_| crate::user_home()), f)
}

fn launchctl(args: &[&str]) -> bool {
    Command::new("/bin/launchctl").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn gui_domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

fn autostart(args: &[String]) -> BoxResult<()> {
    if !cfg!(target_os = "macos") {
        return Err("autostart is for macOS".into());
    }
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["install"] => autostart_install(),
        ["uninstall"] => autostart_uninstall(),
        ["status"] => autostart_status(),
        ["run"] => autostart_run(),
        _ => Err("usage: ntfs-ai autostart install|uninstall|status".into()),
    }
}

fn autostart_install() -> BoxResult<()> {
    let path = agent_path()?;
    let exe = std::env::current_exe()?.canonicalize()?.to_string_lossy().into_owned();
    let log = home()?.join("Library/Logs/ntfs-ai-autostart.log");
    at_home(|| std::fs::create_dir_all(path.parent().unwrap()).and_then(|()| std::fs::write(&path, launch_agent_plist(&exe, &log.to_string_lossy()))))??;
    if agents_override().is_some() {
        out!("wrote {} (launchctl skipped: {AGENTS_ENV} is set)", path.display());
        return Ok(());
    }
    let domain = gui_domain();
    let target = format!("{domain}/{AUTOSTART_LABEL}");
    launchctl(&["bootout", &target]); // a stale copy, if any
    if !launchctl(&["bootstrap", &domain, &path.to_string_lossy()]) {
        return Err(format!("wrote {} but launchctl could not load it; log out and in, or run: launchctl bootstrap {domain} {}", path.display(), path.display()).into());
    }
    out!("installed {}: when an NTFS drive appears, a notification offers `ntfs-ai open <device>`", path.display());
    out!("it never mounts or asks for a password by itself, and nothing stays running");
    Ok(())
}

pub(crate) fn autostart_uninstall() -> BoxResult<()> {
    let path = agent_path()?;
    if agents_override().is_none() {
        launchctl(&["bootout", &format!("{}/{AUTOSTART_LABEL}", gui_domain())]);
    }
    match at_home(|| std::fs::remove_file(&path))? {
        Ok(()) => out!("removed {}", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => out!("not installed ({} does not exist)", path.display()),
        Err(e) => return Err(format!("{}: {e}", path.display()).into()),
    }
    Ok(())
}

fn autostart_status() -> BoxResult<()> {
    let path = agent_path()?;
    let Ok(text) = at_home(|| std::fs::read_to_string(&path))? else {
        out!("autostart: not installed ({} does not exist)", path.display());
        return Ok(());
    };
    let exe = parse_plist(&text)
        .ok()
        .and_then(|p| match p.array("ProgramArguments").first() {
            Some(Pv::Str(s)) => Some(s.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "unknown".into());
    out!("autostart: installed at {}", path.display());
    out!("runs: {exe} autostart run");
    if !std::path::Path::new(&exe).exists() {
        out!("warning: {exe} no longer exists; run `ntfs-ai autostart install` again from the current binary");
    }
    if agents_override().is_some() {
        out!("loaded: not checked ({AGENTS_ENV} is set)");
    } else {
        let loaded = launchctl(&["print", &format!("{}/{AUTOSTART_LABEL}", gui_domain())]);
        out!("loaded: {}", if loaded { "yes" } else { "no (log out and in, or run `ntfs-ai autostart install`)" });
    }
    Ok(())
}

fn state_file() -> BoxResult<PathBuf> {
    let dir = match std::env::var_os(STATE_ENV) {
        Some(d) => PathBuf::from(d),
        None => home()?.join("Library/Caches/ntfs-ai"),
    };
    Ok(dir.join("autostart-notified"))
}

fn boot_time() -> u64 {
    capture("/usr/sbin/sysctl", &["-n", "kern.boottime"]).ok().and_then(|s| parse_boottime(&s)).unwrap_or(0)
}

/// Started by launchd on every mount. Posts a notification for each NTFS partition macOS has
/// mounted read-only that it has not announced since boot, then exits. It mounts nothing,
/// asks for no password, and skips protected volumes.
fn autostart_run() -> BoxResult<()> {
    let boot = boot_time();
    let path = state_file()?;
    let mut seen = parse_notified(&at_home(|| std::fs::read_to_string(&path))?.unwrap_or_default(), boot);
    let mut changed = false;
    for e in list_mac()? {
        if e.fs != "ntfs" || e.mounted_at.is_none() || e.read_only != Some(true) || e.protected {
            continue;
        }
        let key = e.uuid.clone().unwrap_or_else(|| format!("{} {}", e.device, e.label));
        if seen.contains(&key) {
            continue;
        }
        let name = if e.label.is_empty() { e.device.clone() } else { e.label.clone() };
        let msg = format!("{name}: Open with ntfs-ai: run `ntfs-ai open {}`", e.device);
        let _ = Command::new("/usr/bin/osascript").arg("-e").arg(notification_script("ntfs-ai", &msg)).stdin(Stdio::null()).status();
        out!("notified: {msg}");
        seen.push(key);
        changed = true;
    }
    if changed {
        at_home(|| {
            std::fs::create_dir_all(path.parent().unwrap())?;
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, format_notified(boot, &seen))?;
            std::fs::rename(&tmp, &path)
        })??;
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn another_drive_under_the_same_name_is_refused() {
        let id = crate::Identity { label: "OLD PC".into(), serial: "1A2B3C4D5E6F7081".into(), uuid: None };
        assert!(expected("/dev/disk4s1", &id, None).is_ok() && expected("/dev/disk4s1", &id, Some("1a2b3c4d5e6f7081")).is_ok());
        let e = expected("/dev/disk4s1", &id, Some("0000000000000001")).unwrap_err();
        assert_eq!(crate::ux::error_code(e.as_ref()), "serial_mismatch");
        let words = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(helper_serial(&words("/dev/disk4s1 --home /x --serial 1A2B3C4D5E6F7081")).unwrap().unwrap(), "1A2B3C4D5E6F7081");
        assert!(helper_serial(&words("/dev/disk4s1 --home /x")).unwrap().is_none() && helper_serial(&words("/dev/disk4s1 --serial")).is_err());
    }

    #[test]
    fn root_installs_and_removes_autostart_as_the_user() {
        let root = crate::invoker::sys::PretendRoot::new("autostart");
        let path = agent_path().unwrap();
        autostart_install().unwrap();
        assert!(root.open(|| path.exists()));
        root.calls();
        autostart_status().unwrap();
        assert_eq!(root.calls().len(), 6, "the plist was not read as the user");
        autostart_uninstall().unwrap();
        assert!(!root.open(|| path.exists()));
    }
}
