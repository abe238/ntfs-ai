//! `ntfs-ai admin --root-helper serve`: the root side of the app's one password.
//!
//! The app asks for the password once and keeps a private two-way pipe to this process. A request
//! on it is one line of JSON naming one of the steps the password box could already run, and this
//! process starts that step in a fresh process with the same hidden arguments. It opens no drive
//! and reads nothing from one. It ends with the pipe.
//!
//! The app does not start it directly: a small script run as root copies the app's ntfs-ai-cli to
//! a folder only root can change, compares the copy's SHA-256 with the one signed into the app,
//! and starts the copy (RootHelper.swift). So a file swapped in the app never runs as root here.

use super::admin::{coded, exe_of, read_answer};
use super::parse::*;
use crate::invoker::{user_from_uid, User};
use crate::BoxResult;
use serde_json::{json, Value};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

/// The whole command line that starts it.
pub const WORDS: [&str; 3] = ["admin", "--root-helper", "serve"];
const PROTOCOL: u32 = 1;
const MAX_REQUEST: usize = 4096;
const MAX_ANSWER: usize = 1 << 20;
/// The script's `mktemp` name for the folder, and the one file it puts there.
const FOLDER: &str = "ntfs-ai-helper.";
const COPY: &str = "ntfs-ai-cli";

type Conn = (File, File);

/// Called before anything else in `main`.
pub fn main() -> ExitCode {
    let hello = |more: Value| {
        let mut h = json!({"protocol": PROTOCOL, "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION")});
        h.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        h
    };
    let started = person().and_then(|user| {
        become_root()?;
        Ok((user, own_folder()?, detach()?))
    });
    let (user, dir, (input, mut output)) = match started {
        Ok(s) => s,
        Err(e) => {
            println!("{}", hello(json!({"error": e.to_string()})));
            if let Ok(dir) = own_folder() {
                remove(&dir, 0);
            }
            return ExitCode::FAILURE;
        }
    };
    sweep(&dir, 0);
    if writeln!(output, "{}", hello(json!({}))).is_ok() {
        serve(input, output, &dir.join(COPY), &user, &console_user);
    }
    remove(&dir, 0);
    ExitCode::SUCCESS
}

/// Who typed at the app: started through the password box, a process keeps their real id.
fn person() -> BoxResult<User> {
    let (uid, euid) = unsafe { (libc::getuid(), libc::geteuid()) };
    if euid != 0 {
        return Err("it did not start as root".into());
    }
    if uid == 0 {
        return Err("it was not started by a person's app".into());
    }
    let user = user_from_uid(uid)?;
    if !valid_user(&user.name) {
        return Err(format!("the user name {:?} is not usable", user.name).into());
    }
    Ok(user)
}

fn become_root() -> BoxResult<()> {
    let ok = unsafe {
        libc::initgroups(c"root".as_ptr(), 0) == 0
            && libc::setgid(0) == 0
            && libc::setuid(0) == 0
            && [libc::getuid(), libc::geteuid(), libc::getgid(), libc::getegid()] == [0; 4]
    };
    if ok { Ok(()) } else { Err(format!("could not become root: {}", std::io::Error::last_os_error()).into()) }
}

/// The folder this copy runs from. Anywhere else, someone could change the file every step starts.
fn own_folder() -> BoxResult<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let dir = exe.parent().ok_or("no folder")?;
    if exe.file_name().is_none_or(|n| n != COPY) || !is_ours(dir, 0) || std::fs::symlink_metadata(dir)?.mode() & 0o077 != 0 {
        return Err("it does not run from its own folder".into());
    }
    Ok(dir.to_path_buf())
}

/// Leave the app's session and descriptors behind, and keep the pipe where nothing printed and no
/// process started here can get at it.
fn detach() -> BoxResult<Conn> {
    let check = |what: &str, r: libc::c_int| if r < 0 { Err(format!("{what}: {}", std::io::Error::last_os_error())) } else { Ok(r) };
    unsafe {
        check("setsid", libc::setsid())?;
        libc::umask(0o077);
        check("chdir", libc::chdir(c"/".as_ptr()))?;
        let open: Vec<libc::c_int> = std::fs::read_dir("/dev/fd")?.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok()).collect();
        for fd in open.into_iter().filter(|fd| *fd > 2) {
            libc::close(fd); // the folder listing's own one is closed already
        }
        let input = File::from_raw_fd(check("pipe", libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3))?);
        let output = File::from_raw_fd(check("pipe", libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3))?);
        let null = std::fs::OpenOptions::new().read(true).write(true).open("/dev/null")?;
        for fd in 0..3 {
            check("dup2", libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&null), fd))?;
        }
        for s in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
            libc::signal(s, libc::SIG_IGN);
        }
        Ok((input, output))
    }
}

/// Whose session is on the screen.
fn console_user() -> Option<u32> {
    std::fs::metadata("/dev/console").ok().map(|m| m.uid())
}

// ---------------------------------------------------------------------------------------------
// Requests

#[derive(Debug, PartialEq)]
struct Request {
    action: String,
    dev: String,
    serial: Option<String>,
    write: bool,
}

/// One request line: its id, and the request or why it is refused. `None`: not a JSON object, so
/// the two ends no longer understand each other.
fn parse_request(line: &[u8]) -> Option<(Value, Result<Request, String>)> {
    let v: Value = serde_json::from_slice(line).ok()?;
    // serde_json keeps the last of two fields with one name and says nothing; this reader keeps both.
    let Jv::Obj(fields) = parse_json(std::str::from_utf8(line).ok()?).ok()? else { return None };
    let id = v["id"].as_u64().map_or(Value::Null, Value::from);
    let names: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
    Some((id.clone(), checked(&v, &names, id.is_null())))
}

fn checked(v: &Value, names: &[&str], no_id: bool) -> Result<Request, String> {
    for (i, n) in names.iter().enumerate() {
        if !["id", "action", "device", "serial", "write"].contains(n) {
            return Err(format!("unknown field {n:?}"));
        }
        if names[..i].contains(n) {
            return Err(format!("field {n:?} is there twice"));
        }
    }
    if no_id {
        return Err("no usable id".into());
    }
    let action = v["action"].as_str().filter(|a| *a == "open" || ADMIN_ACTIONS.contains(a)).ok_or("unknown action")?;
    let dev = v["device"].as_str().filter(|d| valid_partition(d)).ok_or("the device is not a /dev/diskNsM partition")?;
    let serial = match &v["serial"] {
        Value::Null => None,
        Value::String(s) if valid_serial(s) => Some(s.clone()),
        _ => return Err("the serial is not 16 hex digits".into()),
    };
    let write = match &v["write"] {
        Value::Null => false,
        Value::Bool(w) => *w,
        _ => return Err("write is not true or false".into()),
    };
    if write && action != "open" {
        return Err(format!("{action} takes no write"));
    }
    if serial.is_none() && (write || matches!(action, "repair" | "undo")) {
        return Err("a step that changes a drive needs its serial".into());
    }
    Ok(Request { action: action.into(), dev: dev.into(), serial, write })
}

/// Answer requests, one after the other, until the pipe ends or makes no sense, or someone else
/// uses the Mac. A step that has begun always finishes first.
fn serve(input: impl Read, mut output: impl Write, worker: &Path, user: &User, console: &dyn Fn() -> Option<u32>) {
    let mut input = BufReader::new(input);
    loop {
        let mut line = Vec::new();
        let got = input.by_ref().take(MAX_REQUEST as u64 + 1).read_until(b'\n', &mut line);
        if got.is_err() || line.len() > MAX_REQUEST || line.last() != Some(&b'\n') {
            return;
        }
        let Some((id, request)) = parse_request(&line) else { return };
        let here = console() == Some(user.uid);
        let mut doc = match request {
            _ if !here => refusal("other", "someone else is using this Mac now; nothing was done"),
            Err(why) => refusal("invalid_args", &format!("{why}; nothing was done")),
            Ok(r) => run(&r, worker, user),
        };
        doc["id"] = id;
        if writeln!(output, "{doc}").is_err() || !here {
            return;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// One step, in a process of its own

fn refusal(code: &'static str, message: &str) -> Value {
    failed(coded(code, message.to_string()).as_ref())
}

/// What `--json` says for the same failure.
fn failed(e: &(dyn std::error::Error + 'static)) -> Value {
    serde_json::from_str(&format!("{{\"ok\":false{}}}", crate::error_fields(e))).expect("our own JSON")
}

/// Everything `r` has to say, of which the first `max` bytes are kept. Read to the end: a step must
/// never stall or die half way because nobody listens.
fn read_all(mut r: impl Read, max: usize) -> String {
    let mut kept = Vec::new();
    let _ = r.by_ref().take(max as u64).read_to_end(&mut kept);
    let _ = std::io::copy(&mut r, &mut std::io::sink());
    String::from_utf8_lossy(&kept).into_owned()
}

/// The step's answer, as `--json` would give it.
fn run(r: &Request, worker: &Path, user: &User) -> Value {
    let args = HelperArgs { exe: "", dev: &r.dev, user: &user.name, uid: user.uid, gid: user.gid, home: &user.home, write: r.write };
    let args = match helper_argv(&args, &r.action, r.serial.as_deref()) {
        Ok(a) => a,
        Err(e) => return refusal("invalid_args", &format!("{e}; nothing was done")),
    };
    let mut cmd = Command::new(worker);
    cmd.args(args).env_clear().env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin").env("HOME", &user.home);
    cmd.env("SUDO_USER", &user.name).env("SUDO_UID", user.uid.to_string()).env("SUDO_GID", user.gid.to_string());
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // What this process ignores, the step and the mount it may start must not.
    unsafe {
        cmd.pre_exec(|| {
            for s in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
                libc::signal(s, libc::SIG_DFL);
            }
            libc::umask(0o022);
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return refusal("other", &format!("{}: the step could not start ({e}); nothing was done", r.dev)),
    };
    let (out, err) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let err = std::thread::spawn(move || read_all(err, 4096));
    let out = read_all(out, MAX_ANSWER);
    let err = err.join().unwrap_or_default();
    let _ = child.wait();
    let lost = || refusal("other", format!("{}: the step run with your password ended without an answer; check the drive's health before you try again\n{}", r.dev, err.trim()).trim_end());
    let Some(json) = decode_answer(&out) else { return lost() };
    match read_answer(&json) {
        Err(e) => failed(e.as_ref()),
        Ok(a) => {
            let entry = if r.action == "open" { Ok(json!({"opened_at": a.entry})) } else { serde_json::from_str(&a.entry) };
            entry.map_or_else(|_| lost(), |e: Value| json!({"ok": true, "messages": a.messages, "entries": [e]}))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The folder the copy runs from. Never removed under a running process: a mount is found by its
// program's path, and one that cannot be found would be called closed.

/// A folder the script made, and `owner` (root) still owns.
fn is_ours(dir: &Path, owner: u32) -> bool {
    let named = dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with(FOLDER));
    named && std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.uid() == owner)
}

/// Does any other process run from `dir`? Yes when that cannot be told.
fn in_use(dir: &Path) -> bool {
    let Ok(real) = dir.canonicalize() else { return true };
    let mut pids = vec![0i32; 32768];
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len() * 4) as libc::c_int) };
    if n <= 0 || n as usize >= pids.len() {
        return true;
    }
    pids[..n as usize].iter().any(|p| *p != std::process::id() as i32 && exe_of(*p).is_some_and(|e| Path::new(&e).starts_with(&real)))
}

/// Only the one file and then the empty folder, never what else might be in it.
fn remove(dir: &Path, owner: u32) {
    if is_ours(dir, owner) && !in_use(dir) {
        let _ = std::fs::remove_file(dir.join(COPY));
        let _ = std::fs::remove_dir(dir);
    }
}

/// Remove what a crash or a mount that outlived its server left beside `mine`. A folder made just
/// now may belong to a start that has not got as far as running its copy.
fn sweep(mine: &Path, owner: u32) {
    for e in mine.parent().and_then(|p| std::fs::read_dir(p).ok()).into_iter().flatten().flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|a| a.as_secs() > 600));
        if old && e.path() != mine {
            remove(&e.path(), owner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant, SystemTime};

    const S: &str = "1A2B3C4D5E6F7081";

    /// A temp folder with a stand-in for the step's program: a shell script.
    struct Stub(PathBuf);

    impl Stub {
        fn new(name: &str, script: &str) -> Stub {
            let dir = std::env::temp_dir().canonicalize().unwrap().join(format!("ntfs-ai-serve-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let s = Stub(dir);
            std::fs::write(s.exe(), format!("#!/bin/sh\ncd '{}'\nanswer() {{ printf 'NTFS-AI-ANSWER '; printf %s \"$1\" | /usr/bin/xxd -p | /usr/bin/tr -d '\\n'; echo; }}\n{script}", s.0.display())).unwrap();
            std::fs::set_permissions(s.exe(), std::fs::Permissions::from_mode(0o755)).unwrap();
            s
        }
        fn exe(&self) -> PathBuf {
            self.0.join("worker")
        }
        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.0.join(name)).unwrap_or_default()
        }
        /// A server on one end of a socket pair, and the other end.
        fn start(&self, console: Option<u32>) -> (UnixStream, std::thread::JoinHandle<()>) {
            let (app, root) = UnixStream::pair().unwrap();
            app.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let exe = self.exe();
            (app, std::thread::spawn(move || serve(root.try_clone().unwrap(), root, &exe, &me(), &|| console)))
        }
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn me() -> User {
        user_from_uid(unsafe { libc::getuid() }).unwrap()
    }

    fn line(r: &mut impl BufRead) -> Value {
        let mut l = String::new();
        r.read_line(&mut l).unwrap();
        // The test runner's own words may stand before the first one.
        l.find('{').and_then(|i| serde_json::from_str(&l[i..]).ok()).unwrap_or(Value::Null)
    }

    fn health(id: u32, n: u32) -> String {
        format!("{{\"id\":{id},\"action\":\"health\",\"device\":\"/dev/disk{n}s1\"}}\n")
    }

    const OK: &str = "echo \"$4\" >> order\nanswer '{\"ok\":true,\"entry\":\"{\\\"a\\\":1}\",\"messages\":[\"m\"]}'\n";

    #[test]
    fn only_the_known_requests_are_taken() {
        let parse = |s: &str| parse_request(s.as_bytes());
        let ok = |s: &str| parse(s).unwrap_or_else(|| panic!("not JSON: {s}")).1;
        let dev = "\"device\":\"/dev/disk4s1\"";
        for (action, more, serial, write) in [
            ("health", "", None, false),
            ("identity", ",\"serial\":null,\"write\":false", None, false),
            ("eject", "", None, false),
            ("eject", ",\"serial\":\"1A2B3C4D5E6F7081\"", Some(S), false),
            ("repair", ",\"serial\":\"1A2B3C4D5E6F7081\"", Some(S), false),
            ("undo", ",\"serial\":\"1A2B3C4D5E6F7081\"", Some(S), false),
            ("open", "", None, false),
            ("open", ",\"write\":true,\"serial\":\"1A2B3C4D5E6F7081\"", Some(S), true),
        ] {
            let r = ok(&format!("{{\"id\":7,\"action\":\"{action}\",{dev}{more}}}\n")).unwrap();
            assert_eq!(r, Request { action: action.into(), dev: "/dev/disk4s1".into(), serial: serial.map(String::from), write });
        }
        // As the app writes it: Foundation escapes every slash.
        assert_eq!(ok("{\"write\":false,\"id\":7,\"device\":\"\\/dev\\/disk4s1\",\"action\":\"eject\"}").unwrap().dev, "/dev/disk4s1");
        for (bad, why) in [
            (format!("{{\"id\":7,\"action\":\"format\",{dev}}}"), "unknown action"),
            (format!("{{\"id\":7,\"action\":\"serve\",{dev}}}"), "unknown action"),
            (format!("{{\"id\":7,\"action\":[\"health\"],{dev}}}"), "unknown action"),
            (format!("{{\"id\":7,{dev}}}"), "unknown action"),
            ("{\"id\":7,\"action\":\"health\"}".into(), "the device is not"),
            ("{\"id\":7,\"action\":\"health\",\"device\":\"/dev/disk4\"}".into(), "the device is not"),
            ("{\"id\":7,\"action\":\"health\",\"device\":\"/dev/disk4s1 --write\"}".into(), "the device is not"),
            ("{\"id\":7,\"action\":\"health\",\"device\":\"/dev/../tmp/x\"}".into(), "the device is not"),
            (format!("{{\"id\":7,\"action\":\"health\",{dev},\"user\":\"root\"}}"), "unknown field"),
            (format!("{{\"id\":7,\"action\":\"health\",\"action\":\"undo\",{dev},\"serial\":\"{S}\"}}"), "is there twice"),
            (format!("{{\"id\":7,\"action\":\"health\",{dev},{dev}}}"), "is there twice"),
            (format!("{{\"id\":7,\"action\":\"health\",\"\\u0061ction\":\"undo\",{dev}}}"), "is there twice"),
            (format!("{{\"id\":7,\"action\":\"undo\",{dev},\"serial\":\"1A2B\"}}"), "16 hex digits"),
            (format!("{{\"id\":7,\"action\":\"undo\",{dev},\"serial\":12}}"), "16 hex digits"),
            (format!("{{\"id\":7,\"action\":\"undo\",{dev}}}"), "needs its serial"),
            (format!("{{\"id\":7,\"action\":\"repair\",{dev},\"serial\":null}}"), "needs its serial"),
            (format!("{{\"id\":7,\"action\":\"open\",{dev},\"write\":true}}"), "needs its serial"),
            (format!("{{\"id\":7,\"action\":\"open\",{dev},\"write\":1,\"serial\":\"{S}\"}}"), "true or false"),
            (format!("{{\"id\":7,\"action\":\"health\",{dev},\"write\":true,\"serial\":\"{S}\"}}"), "takes no write"),
            (format!("{{\"action\":\"health\",{dev}}}"), "no usable id"),
            (format!("{{\"id\":-1,\"action\":\"health\",{dev}}}"), "no usable id"),
        ] {
            let e = ok(&bad).expect_err(&bad);
            assert!(e.contains(why), "{bad}: {e}");
        }
        let deep = "[".repeat(4000);
        for bad in ["", "hello", "[]", "7", "null", "{\"id\":7", "{\"id\":7} {\"id\":8}", "{\"id\":7}x", deep.as_str()] {
            assert_eq!(parse(bad), None, "{bad}");
        }
        assert_eq!(parse_request(b"{\"id\":7,\"action\":\"\xff\"}"), None);
    }

    #[test]
    fn requests_are_answered_in_order_by_todays_steps() {
        let stub = Stub::new("order", &format!("printf '%s\\n' \"$*\" >> words\nenv | sort > env\n{OK}"));
        let (mut app, server) = stub.start(Some(me().uid));
        app.write_all(format!("{}{}", health(1, 4), health(2, 5)).as_bytes()).unwrap();
        app.write_all(format!("{{\"id\":3,\"action\":\"undo\",\"device\":\"/dev/disk6s1\"}}\n{{\"id\":4,\"action\":\"repair\",\"device\":\"/dev/disk7s1\",\"serial\":\"{S}\"}}\n").as_bytes()).unwrap();
        let mut r = BufReader::new(app);
        for id in [1, 2] {
            assert_eq!(line(&mut r), json!({"id": id, "ok": true, "messages": ["m"], "entries": [{"a": 1}]}));
        }
        let refused = line(&mut r);
        assert_eq!((&refused["id"], &refused["ok"], &refused["code"]), (&json!(3), &json!(false), &json!("invalid_args")), "{refused}");
        assert_eq!((&line(&mut r)["id"], stub.read("order").as_str()), (&json!(4), "/dev/disk4s1\n/dev/disk5s1\n/dev/disk7s1\n"));
        drop(r);
        server.join().unwrap();
        let u = me();
        let words = stub.read("words");
        assert_eq!(words.lines().last().unwrap(), format!("admin --root-helper repair /dev/disk7s1 --user {} --uid {} --gid {} --home {} --serial {S}", u.name, u.uid, u.gid, u.home));
        // Nothing of this process's own environment; the shell adds the last three.
        let names: Vec<String> = stub.read("env").lines().filter_map(|l| Some(l.split_once('=')?.0.to_string())).filter(|n| !["PWD", "SHLVL", "_", "OLDPWD"].contains(&n.as_str())).collect();
        assert_eq!(names, ["HOME", "PATH", "SUDO_GID", "SUDO_UID", "SUDO_USER"]);
    }

    #[test]
    fn answers_say_what_the_command_line_says() {
        for (script, want) in [
            ("answer '{\"ok\":false,\"code\":\"dirty\",\"message\":\"m\\nTo fix: in Windows, run `chkdsk /f X:` (X: is the drive'\\''s letter), then eject it safely.\"}'", json!({"code": "dirty", "message": "m"})),
            ("answer '{\"ok\":false,\"code\":\"made_up\",\"message\":\"m\"}'", json!({"code": "other", "message": "m"})),
            ("echo oops; echo why >&2; exit 3", json!({"code": "other"})),
            ("answer '{\"ok\":true,\"entry\":\"not json\",\"messages\":[]}'", json!({"code": "other"})),
        ] {
            let stub = Stub::new("say", script);
            let a = run(&Request { action: "health".into(), dev: "/dev/disk4s1".into(), serial: None, write: false }, &stub.exe(), &me());
            assert_eq!((&a["ok"], &a["code"]), (&json!(false), &want["code"]), "{a}");
            match want.get("message") {
                Some(m) => assert_eq!((&a["message"], a["fix"].is_string()), (m, want["code"] == "dirty"), "{a}"),
                None => assert!(a["message"].as_str().unwrap().contains("ended without an answer; check the drive's health"), "{a}"),
            }
        }
        let stub = Stub::new("say", "echo \"$*\" > words; answer '{\"ok\":true,\"entry\":\"/Volumes/A \\\"q\\\" é\",\"messages\":[]}'");
        let a = run(&Request { action: "open".into(), dev: "/dev/disk4s1".into(), serial: Some(S.into()), write: true }, &stub.exe(), &me());
        assert_eq!(a["entries"], json!([{"opened_at": "/Volumes/A \"q\" é"}]));
        assert!(stub.read("words").starts_with("open --root-helper /dev/disk4s1 --user ") && stub.read("words").trim_end().ends_with(&format!(" --write --serial {S}")));
    }

    /// A step must finish even when it says far more than anyone keeps, on both outputs.
    #[test]
    fn a_big_answer_neither_stalls_nor_stops_the_step() {
        let big = "/usr/bin/head -c 3000000 /dev/zero | /usr/bin/tr '\\0' e";
        let ask = Request { action: "health".into(), dev: "/dev/disk4s1".into(), serial: None, write: false };
        let stub = Stub::new("big", &format!("{big} >&2\n{OK}{big}\necho done > done"));
        let a = run(&ask, &stub.exe(), &me());
        assert_eq!((&a["ok"], stub.read("done").as_str()), (&json!(true), "done\n"), "{a}");
        // 200 KB of messages is an ordinary answer for an undo.
        let stub = Stub::new("big", "m=$(/usr/bin/head -c 200000 /dev/zero | /usr/bin/tr '\\0' e)\nprintf 'NTFS-AI-ANSWER '; printf '{\"ok\":true,\"entry\":\"{}\",\"messages\":[\"%s\"]}' \"$m\" | /usr/bin/xxd -p | /usr/bin/tr -d '\\n'; echo");
        assert_eq!(run(&ask, &stub.exe(), &me())["messages"][0].as_str().unwrap().len(), 200_000);
        let stub = Stub::new("big", &format!("printf 'NTFS-AI-ANSWER '; {big}\necho done > done"));
        let a = run(&ask, &stub.exe(), &me());
        assert!(a["message"].as_str().unwrap().contains("without an answer") && stub.read("done") == "done\n");
    }

    #[test]
    fn the_server_ends_with_the_pipe_after_the_running_step() {
        let stub = Stub::new("eof", &format!("echo > began; /bin/sleep 1; echo done > done\n{OK}"));
        let (mut app, server) = stub.start(Some(me().uid));
        app.write_all(format!("{}{}", health(1, 4), health(2, 5)).as_bytes()).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while stub.read("began").is_empty() {
            assert!(Instant::now() < end, "the step never began");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(app);
        server.join().unwrap();
        assert_eq!((stub.read("done").as_str(), stub.read("order").as_str()), ("done\n", "/dev/disk4s1\n"), "the step was cut off, or another one ran");
    }

    #[test]
    fn nonsense_or_another_person_ends_the_server_and_nothing_runs() {
        let long = format!("{{\"id\":1,\"action\":\"health\",\"device\":\"/dev/disk4s1\"{}}}\n", " ".repeat(MAX_REQUEST));
        for (console, sent, answers) in [(me().uid, long.as_str(), 0), (me().uid, "hello\n", 0), (me().uid, "{\"id\":1,\"action\":\"health\",\"device\":\"/dev/disk4s1\"}", 0), (me().uid + 1, &health(1, 4), 1)] {
            let stub = Stub::new("end", OK);
            let (mut app, server) = stub.start(Some(console));
            app.write_all(sent.as_bytes()).unwrap();
            // Still open for writing: it is not the end of the pipe that stops it.
            if !sent.ends_with("\"}") {
                server.join().unwrap();
            } else {
                app.shutdown(std::net::Shutdown::Write).unwrap();
                server.join().unwrap();
            }
            let mut said = String::new();
            app.read_to_string(&mut said).unwrap();
            assert_eq!((said.lines().count(), stub.read("order").as_str()), (answers, ""), "{said}");
        }
    }

    /// Runs in a process of its own (below): everything the server does after becoming root.
    #[test]
    #[ignore]
    fn as_the_server() {
        let Some(exe) = std::env::var_os("NTFS_AI_TEST_WORKER") else { return };
        let (input, mut output) = detach().unwrap();
        println!("this must not reach the app");
        writeln!(output, "{{\"hello\":[{},{}]}}", std::process::id(), unsafe { libc::getsid(0) }).unwrap();
        serve(input, output, Path::new(&exe), &me(), &|| Some(me().uid));
    }

    #[test]
    fn a_step_inherits_neither_the_pipe_nor_an_ignored_signal() {
        use std::os::fd::{AsRawFd, OwnedFd};
        // /dev/fd of the shell itself, and whether a TERM still ends a child of the step.
        let stub = Stub::new("fds", &format!("/usr/sbin/lsof -a -p $$ -d 0-1024 -F ft > fds\n/bin/sleep 20 & kill -TERM $!; wait $!; echo $? > term\numask > mask\n{OK}"));
        let (app, root) = UnixStream::pair().unwrap();
        let root = OwnedFd::from(root);
        // One more descriptor without close-on-exec, as a careless app might leave.
        let extra = File::open("/dev/null").unwrap();
        unsafe { libc::fcntl(extra.as_raw_fd(), libc::F_SETFD, 0) };
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "drives::helper::tests::as_the_server", "--ignored", "--nocapture", "--test-threads=1"])
            .env("NTFS_AI_TEST_WORKER", stub.exe())
            .stdin(root.try_clone().unwrap())
            .stdout(root)
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        app.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut r = BufReader::new(app.try_clone().unwrap());
        // The test runner prints first; after the hello only the protocol may come.
        let hello = (0..10).map(|_| line(&mut r)).find(|v| v["hello"].is_array()).expect("no hello");
        assert_eq!(hello["hello"], json!([child.id(), child.id()]), "not a session of its own");
        for s in [libc::SIGHUP, libc::SIGINT, libc::SIGTERM] {
            unsafe { libc::kill(child.id() as i32, s) };
        }
        (&app).write_all(health(1, 4).as_bytes()).unwrap();
        assert_eq!(line(&mut r)["ok"], true);
        let fds = stub.read("fds");
        let open: Vec<&str> = fds.lines().filter_map(|l| l.strip_prefix('f')).collect();
        // 255 is bash's own name for the script it reads.
        assert_eq!(open.iter().filter(|f| **f != "255").copied().collect::<Vec<_>>(), ["0", "1", "2"], "{fds}");
        assert!(!fds.contains("tunix"), "the step holds a socket: {fds}");
        assert_eq!((stub.read("term").trim(), stub.read("mask").trim()), ("143", "0022"), "an ignored signal was inherited");
        app.shutdown(std::net::Shutdown::Both).unwrap();
        child.wait().unwrap();
    }

    /// What runs from the `live` folder below, until its input ends. A copy of one of the system's own
    /// programs will not do: macOS ends it a moment after it starts.
    #[test]
    #[ignore = "run by only_our_old_unused_folders_are_removed"]
    fn stand_in_for_a_running_copy() {
        let _ = std::io::stdin().read(&mut [0]);
    }

    #[test]
    fn only_our_old_unused_folders_are_removed() {
        let stub = Stub::new("sweep", "");
        let uid = me().uid;
        let folder = |name: &str, old: bool| {
            let d = stub.0.join(name);
            std::fs::create_dir(&d).unwrap();
            std::fs::copy(std::env::current_exe().unwrap(), d.join(COPY)).unwrap();
            if old {
                File::open(&d).unwrap().set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
            }
            d
        };
        let (mine, old, fresh) = (folder("ntfs-ai-helper.mine", true), folder("ntfs-ai-helper.old", true), folder("ntfs-ai-helper.fresh", false));
        let (other, live, full) = (folder("someone.else", true), folder("ntfs-ai-helper.live", true), folder("ntfs-ai-helper.full", true));
        std::fs::write(full.join("keep"), "x").unwrap();
        File::open(&full).unwrap().set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
        let link = stub.0.join("ntfs-ai-helper.link");
        std::os::unix::fs::symlink(&other, &link).unwrap();
        let wait = ["--ignored", "--exact", "drives::helper::tests::stand_in_for_a_running_copy"];
        let mut running = Command::new(live.join(COPY)).args(wait).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
        sweep(&mine, uid + 1);
        let untouched = old.exists();
        sweep(&mine, uid);
        let kept: Vec<bool> = [&mine, &old, &fresh, &other, &live, &full].iter().map(|d| d.join(COPY).exists()).collect();
        remove(&live, uid);
        let under_a_process = live.join(COPY).exists();
        assert!(running.try_wait().unwrap().is_none(), "the stand-in ended by itself");
        running.kill().unwrap();
        running.wait().unwrap();
        remove(&live, uid);
        assert!(untouched, "a folder someone else owns was removed");
        assert_eq!(kept, [true, false, true, true, true, false]);
        assert!(!old.exists() && full.join("keep").exists() && link.symlink_metadata().is_ok());
        assert!(under_a_process && !live.exists());
    }

    #[test]
    fn without_root_it_says_so_and_ends() {
        assert!(person().is_err_and(|e| e.to_string().contains("did not start as root")));
        assert!(become_root().is_err());
        assert!(own_folder().is_err());
    }
}
