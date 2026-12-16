//! Tests for the first-run help: fix-it lines in refusals, BitLocker and Full Disk Access
//! messages, Windows-safe names, `uninstall` and `demo`.
//!
//! Every image and fake home lives in a fresh temp folder that is deleted afterwards. Needs the
//! reference tools (scripts/build-ntfsprogs.sh) for the hibernated image and the `demo` check.
//! The real macOS Full Disk Access block (EPERM on /dev/diskN as root) can't be provoked
//! here: only its message and its condition are tested.

#[path = "../src/names.rs"]
mod names;
#[path = "../src/ux.rs"]
mod ux;

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

fn tools() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/ntfsprogs");
    assert!(p.join("mkntfs").exists() && p.join("ntfsfix").exists(), "reference tools missing: run scripts/build-ntfsprogs.sh");
    p
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let p = std::env::temp_dir().join(format!("ntfs-ai-ux-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Scratch(p)
    }
    fn path(&self, n: &str) -> PathBuf {
        self.0.join(n)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn ntfs_ai_in(args: &[&str], envs: &[(&str, &Path)]) -> Run {
    let out = Command::new(env!("CARGO_BIN_EXE_ntfs-ai")).args(args).envs(envs.iter().map(|(k, v)| (*k, *v))).output().unwrap();
    Run { ok: out.status.success(), stdout: String::from_utf8_lossy(&out.stdout).into_owned(), stderr: String::from_utf8_lossy(&out.stderr).into_owned() }
}

fn ntfs_ai(args: &[&str]) -> Run {
    ntfs_ai_in(args, &[])
}

fn ok(args: &[&str]) -> String {
    let r = ntfs_ai(args);
    assert!(r.ok, "ntfs-ai {:?} failed: {}", args, r.stderr);
    r.stdout
}

fn fails(args: &[&str], expect: &str) -> String {
    let r = ntfs_ai(args);
    assert!(!r.ok, "ntfs-ai {:?} should have failed", args);
    assert!(r.stderr.contains(expect), "ntfs-ai {:?}: wanted {:?} in {:?}", args, expect, r.stderr);
    r.stderr
}

/// A 64 MB sparse image formatted by mkntfs, label TESTVOL.
fn make_image(s: &Scratch) -> PathBuf {
    let img = s.path("vol.img");
    File::create(&img).unwrap().set_len(64 << 20).unwrap();
    let out = Command::new(tools().join("mkntfs")).args(["-F", "-Q", "-c", "4096", "-L", "TESTVOL"]).arg(&img).output().unwrap();
    assert!(out.status.success(), "mkntfs failed: {}", String::from_utf8_lossy(&out.stderr));
    img
}

fn ntfsfix_clean(img: &Path) {
    let out = Command::new(tools().join("ntfsfix")).arg("-n").arg(img).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("processed successfully"), "ntfsfix -n reported a problem:\n{}{}", text, String::from_utf8_lossy(&out.stderr));
}

/// Set VOLUME_IS_DIRTY in $Volume's VOLUME_INFORMATION, in both $MFT and $MFTMirr (as tests/images.rs does).
fn set_dirty_flag(img: &Path) {
    let mut f = File::options().read(true).write(true).open(img).unwrap();
    let mut boot = [0u8; 512];
    f.read_exact(&mut boot).unwrap();
    let cluster = u16::from_le_bytes([boot[11], boot[12]]) as u64 * boot[13] as u64;
    let mft_lcn = u64::from_le_bytes(boot[48..56].try_into().unwrap());
    let mirr_lcn = u64::from_le_bytes(boot[56..64].try_into().unwrap());
    let rec_size = match boot[64] as i8 {
        n if n < 0 => 1u64 << (-n),
        n => n as u64 * cluster,
    };
    for lcn in [mft_lcn, mirr_lcn] {
        let off = lcn * cluster + 3 * rec_size;
        let mut rec = vec![0u8; rec_size as usize];
        f.seek(SeekFrom::Start(off)).unwrap();
        f.read_exact(&mut rec).unwrap();
        let mut a = u16::from_le_bytes([rec[20], rec[21]]) as usize;
        loop {
            let ty = u32::from_le_bytes(rec[a..a + 4].try_into().unwrap());
            assert_ne!(ty, 0xffff_ffff, "no VOLUME_INFORMATION attribute");
            let len = u32::from_le_bytes(rec[a + 4..a + 8].try_into().unwrap()) as usize;
            if ty == 0x70 {
                let voff = u16::from_le_bytes([rec[a + 20], rec[a + 21]]) as usize;
                rec[a + voff + 10] |= 0x01;
                break;
            }
            a += len;
        }
        f.seek(SeekFrom::Start(off)).unwrap();
        f.write_all(&rec).unwrap();
    }
}

const POWERCFG: &str = "To fix: in Windows, run `powercfg /h off` as administrator, then shut down (not restart).";
const CHKDSK: &str = "To fix: in Windows, run `chkdsk /f X:` (X: is the drive's letter), then eject it safely.";

// ---------------------------------------------------------------------------------------------
// 1. fix-it lines

#[test]
fn fix_line_matches_the_engines_wording() {
    let hibernated = "read-write mount refused: Windows is hibernated on this NTFS volume (hiberfil.sys starts with hibr).";
    let unreadable = "read-write mount refused: hiberfil.sys could not be read (io), so Windows may be hibernated";
    let dirty = "dirty NTFS volume: read-write mount refused; the dirty flag asks for the whole volume to be checked";
    // The pending-journal text itself talks about Fast Startup and hibernation.
    let journal = "read-write mount refused: $LogFile holds records after its last checkpoint. Windows leaves a $LogFile holding work after a crash, and after a Fast Startup shutdown or a hibernation, which replaying it corrupts";
    let unreadable_log = "read-write mount refused: $LogFile could not be read (x), so it may hold transactions";
    assert_eq!(ux::fix_line(hibernated), Some(POWERCFG));
    assert_eq!(ux::fix_line(unreadable), Some(POWERCFG));
    assert_eq!(ux::fix_line(dirty), Some(CHKDSK));
    assert_eq!(ux::fix_line(journal), Some(CHKDSK));
    assert_eq!(ux::fix_line(unreadable_log), Some(CHKDSK));
    assert_eq!(ux::fix_line("mkdir is refused: disk full"), None);
    assert_eq!(ux::with_fix("plain"), "plain");
    assert!(ux::with_fix(dirty).starts_with(dirty) && ux::with_fix(dirty).ends_with(CHKDSK));
}

#[test]
fn refusals_end_with_the_fix_line() {
    let s = Scratch::new("fix");

    // Hibernated: a hiberfil.sys starting with "hibr", planted with ntfscp as tests/images.rs does.
    let img = make_image(&s);
    let v = img.to_str().unwrap();
    let mut hib = b"hibr".to_vec();
    hib.resize(8192, 0);
    let src = s.path("hiberfil.sys");
    fs::write(&src, &hib).unwrap();
    let out = Command::new(tools().join("ntfscp")).arg(&img).arg(&src).arg("/hiberfil.sys").output().unwrap();
    assert!(out.status.success(), "ntfscp: {}", String::from_utf8_lossy(&out.stderr));
    let err = fails(&["mkdir", v, "/x"], "hibernated");
    assert!(err.contains(POWERCFG) && !err.contains("chkdsk"), "{err}");
    let err = fails(&["--dry-run", "mkdir", v, "/x"], "hibernated");
    assert!(err.contains(POWERCFG), "{err}");

    // Dirty flag.
    let img = s.path("dirty.img");
    fs::copy(make_image(&s), &img).unwrap();
    set_dirty_flag(&img);
    let v = img.to_str().unwrap();
    let before = fs::read(&img).unwrap();
    let err = fails(&["mkdir", v, "/x"], "dirty");
    assert!(err.contains(CHKDSK) && !err.contains("powercfg"), "{err}");
    assert!(fs::read(&img).unwrap() == before, "a refused write changed the image");

    // Unclean journal: the Windows-interrupted fixture.
    let img = s.path("interrupted.img");
    let gz = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/windows-interrupted-1.img.gz");
    let out = Command::new("gunzip").arg("-c").arg(gz).output().unwrap();
    assert!(out.status.success());
    fs::write(&img, out.stdout).unwrap();
    let err = fails(&["mkdir", img.to_str().unwrap(), "/x"], "$LogFile holds records");
    assert!(err.contains(CHKDSK) && !err.contains("powercfg"), "{err}");
}

// ---------------------------------------------------------------------------------------------
// 2. BitLocker

#[test]
fn bitlocker_volume_is_refused_before_anything_opens_it() {
    let s = Scratch::new("bitlocker");
    let img = make_image(&s);
    let v = img.to_str().unwrap();
    ok(&["info", v]); // a plain NTFS image is fine
    let mut f = File::options().write(true).open(&img).unwrap();
    f.seek(SeekFrom::Start(3)).unwrap();
    f.write_all(b"-FVE-FS-").unwrap();
    drop(f);
    let want = format!("{v} is locked with BitLocker. Unlock it in Windows (or turn BitLocker off for this drive), then try again. ntfs-ai can't read BitLocker drives.");
    for args in [vec!["info", v], vec!["ls", v], vec!["check", v], vec!["mkdir", v, "/x"], vec!["--dry-run", "mkdir", v, "/x"]] {
        let err = fails(&args, &want);
        assert!(!err.contains("boot sector"), "{err}");
    }
    assert!(ux::is_bitlocker(b"\xeb\x52\x90-FVE-FS-"));
    assert!(!ux::is_bitlocker(b"\xeb\x52\x90NTFS    "));
    assert!(!ux::is_bitlocker(b"short"));
}

// ---------------------------------------------------------------------------------------------
// 3. Full Disk Access (macOS)

#[test]
fn full_disk_access_message_and_condition() {
    assert_eq!(
        ux::fda_message("/dev/disk4s1"),
        "macOS blocked access to /dev/disk4s1. Give ntfs-ai, or the terminal app you run it in, Full Disk Access: System Settings > Privacy & Security > Full Disk Access, then run this again."
    );
    let (eperm, eacces) = (Some(libc::EPERM), Some(libc::EACCES));
    assert!(ux::fda_denied("/dev/disk4s1", eperm, 0, true));
    assert!(ux::fda_denied("/dev/disk4s1", eacces, 0, true));
    assert!(!ux::fda_denied("/dev/disk4s1", eperm, 501, true), "not root: the usual sudo hint applies instead");
    assert!(!ux::fda_denied("/dev/disk4s1", eperm, 0, false), "macOS only");
    assert!(!ux::fda_denied("/dev/disk4s1", Some(libc::ENOENT), 0, true));
    assert!(!ux::fda_denied("/tmp/x.img", eperm, 0, true));
    // An image that can't be opened is left to the command's own error.
    assert!(ux::preflight("/nonexistent/x.img").is_ok());
}

// ---------------------------------------------------------------------------------------------
// 5. Windows-safe names

#[test]
fn name_rules() {
    for (name, why) in [
        ("a<b", "it contains <"), ("a>b", "it contains >"), ("a:b", "it contains :"), ("a\"b", "it contains \""),
        ("a\\b", "it contains \\"), ("a|b", "it contains |"), ("a?b", "it contains ?"), ("a*b", "it contains *"),
        ("a\tb", "it contains a control character"), ("a\u{1}", "it contains a control character"),
        ("report.", "it ends with a dot"), ("trailing ", "it ends with a space"),
        ("CON", "CON is a reserved name"), ("con.txt", "CON is a reserved name"), ("Nul.tar.gz", "NUL is a reserved name"),
        ("prn", "PRN is a reserved name"), ("Aux.x", "AUX is a reserved name"), ("com1", "COM1 is a reserved name"),
        ("LPT9.log", "LPT9 is a reserved name"),
    ] {
        assert_eq!(names::problem(name).as_deref(), Some(why), "{name:?}");
    }
    for name in ["notes.txt", "Mamá 2024", "a.b.c", "console.txt", "com10", "com0", "lpt", "aux1", "con-x", ".hidden", "日本語.txt", "a b"] {
        assert_eq!(names::problem(name), None, "{name:?}");
    }
    assert_eq!(names::refusal("a:b").unwrap(), "\"a:b\" can't be used on Windows (it contains :); pick another name");
    let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(names::check_command("put", &args(&["/tmp/x", "/Dir/con.txt"])).unwrap(), "\"con.txt\" can't be used on Windows (CON is a reserved name); pick another name");
    assert!(names::check_command("ln", &args(&["-s", "/target", "/a/b:c"])).is_some());
    assert!(names::check_command("mkdir", &args(&["/a/"])).is_none(), "an empty last part is left to the command's own error");
    assert!(names::check_command("rm", &args(&["/con"])).is_none(), "rm names nothing new");
}

#[test]
fn cli_refuses_names_windows_cannot_use() {
    let s = Scratch::new("names");
    let img = s.path("vol.img");
    let v = img.to_str().unwrap();
    File::create(&img).unwrap().set_len(64 << 20).unwrap();
    ok(&["format", v, "--label", "NAMES"]);
    let src = s.path("src.txt");
    fs::write(&src, b"hello").unwrap();
    let src = src.to_str().unwrap();
    ok(&["mkdir", v, "/Dir"]);
    ok(&["put", v, src, "/Dir/old.txt"]);
    let before = fs::read(&img).unwrap();

    let cases: [(&str, &str); 6] = [
        ("a:b", "contains :"), ("a*b", "contains *"), ("end.", "ends with a dot"),
        ("end ", "ends with a space"), ("con.txt", "CON is a reserved name"), ("LPT3", "LPT3 is a reserved name"),
    ];
    for (name, why) in cases {
        let msg = format!("\"{name}\" can't be used on Windows ({}); pick another name", why.replacen("contains", "it contains", 1).replacen("ends", "it ends", 1));
        let path = format!("/Dir/{name}");
        fails(&["put", v, src, &path], &msg);
        fails(&["mkdir", v, &path], &msg);
        fails(&["mv", v, "/Dir/old.txt", &path], &msg);
        fails(&["ln", v, "/Dir/old.txt", &path], &msg);
        fails(&["ln", "-s", v, "/Dir/old.txt", &path], &msg);
        fails(&["--dry-run", "put", v, src, &path], &msg);
    }
    assert!(fs::read(&img).unwrap() == before, "a refused name changed the image");

    // Names that are fine still work.
    ok(&["put", v, src, "/notes.txt"]);
    ok(&["mkdir", v, "/Mamá 2024"]);
    ok(&["put", v, src, "/a.b.c"]);
    ok(&["mv", v, "/Dir/old.txt", "/Dir/console.txt"]);
    let ls = ok(&["ls", v, "/"]);
    assert!(ls.contains("notes.txt") && ls.contains("Mamá 2024/") && ls.contains("a.b.c"), "{ls}");
    assert!(ok(&["ls", v, "/Dir"]).contains("console.txt"));
    ok(&["check", v]);
}

// ---------------------------------------------------------------------------------------------
// 4. uninstall

fn plant(p: &Path) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, "x").unwrap();
}

#[test]
fn uninstall_removes_only_what_ntfs_ai_made() {
    let s = Scratch::new("uninstall");
    let home = s.path("home");
    let agents = s.path("LaunchAgents"); // also keeps launchctl from running
    let mac = cfg!(target_os = "macos");
    let ours: Vec<PathBuf> = if mac {
        vec![
            agents.join("com.ntfs-ai.autostart.plist"),
            home.join("Library/Logs/ntfs-ai/last-crash.txt"),
            home.join("Library/Logs/ntfs-ai-autostart.log"),
            home.join("Library/Logs/ntfs-ai-0123456789ABCDEF.log"),
            home.join("Library/Caches/ntfs-ai/autostart-notified"),
        ]
    } else {
        vec![home.join(".local/state/ntfs-ai/last-crash.txt")]
    };
    let others = [home.join("Library/Logs/other.log"), home.join("Library/LaunchAgents/com.other.plist"), home.join("Documents/ntfs-ai-notes.txt")];
    let protected = home.join(".config/ntfs-ai/protected-volumes");
    for p in ours.iter().chain(others.iter()).chain([&protected]) {
        plant(p);
    }
    let env: [(&str, &Path); 2] = [("HOME", &home), ("NTFSW_LAUNCHAGENTS_DIR", &agents)];

    // --dry-run lists and removes nothing.
    let r = ntfs_ai_in(&["--dry-run", "uninstall"], &env);
    assert!(r.ok, "{}", r.stderr);
    assert!(ours.iter().all(|p| p.exists()), "dry run removed something");
    assert!(r.stdout.contains("would remove") && !r.stdout.contains("\nremoved "), "{}", r.stdout);
    assert!(r.stdout.contains("last-crash.txt") || r.stdout.contains("/ntfs-ai\n"), "{}", r.stdout);

    // The real run, as JSON.
    let r = ntfs_ai_in(&["--json", "uninstall"], &env);
    assert!(r.ok, "{}", r.stderr);
    assert!(r.stdout.starts_with("{\"ok\":true,\"command\":\"uninstall\",\"messages\":["), "{}", r.stdout);
    assert!(r.stdout.contains("removed ") && r.stdout.contains("To finish, delete the ntfs-ai binary:"), "{}", r.stdout);
    assert!(ours.iter().all(|p| !p.exists()), "left behind: {:?}", ours.iter().filter(|p| p.exists()).collect::<Vec<_>>());
    assert!(others.iter().all(|p| p.exists()) && protected.exists(), "removed something that is not ntfs-ai's");
    assert!(r.stdout.contains("left in place") && r.stdout.contains("protected-volumes"), "{}", r.stdout);

    // Plain output; a second run finds nothing.
    let r = ntfs_ai_in(&["uninstall"], &env);
    assert!(r.ok && r.stdout.contains("nothing to remove") && r.stdout.contains("To finish, delete the ntfs-ai binary:"), "{}", r.stdout);
}

// ---------------------------------------------------------------------------------------------
// 6. demo

#[test]
fn demo_builds_a_clean_sample_volume() {
    let s = Scratch::new("demo");
    let img = s.path("sample.img");
    let v = img.to_str().unwrap();
    let out = ok(&["demo", v]);
    for want in ["ntfs-ai info ", "ntfs-ai ls ", "ntfs-ai get ", "ntfs-ai put ", "ntfs-ai mount --write "] {
        assert!(out.contains(want), "{want} missing from:\n{out}");
    }
    let real = img.canonicalize().unwrap();
    assert!(out.contains(real.to_str().unwrap()), "the examples use the real path:\n{out}");
    assert!(ok(&["info", v]).contains("label \"DEMO\""));
    let root = ok(&["ls", v, "/"]);
    for dir in ["Photos/", "Documents/", "Mamá's recipes/"] {
        assert!(root.lines().any(|l| l == dir), "{dir} missing: {root}");
    }
    assert!(ok(&["ls", v, "/Photos"]).contains("2009/") && ok(&["ls", v, "/Photos"]).contains("2024/"));
    assert!(ok(&["ls", v, "/Mamá's recipes"]).contains("flan.txt"));
    let got = s.path("notes.txt");
    ok(&["get", v, "/Documents/notes.txt", got.to_str().unwrap()]);
    assert!(fs::read_to_string(&got).unwrap().starts_with("Hello from ntfs-ai"));
    // A file that isn't there leaves no empty local file behind.
    let missing = s.path("missing.txt");
    fails(&["get", v, "/Documents/nope.txt", missing.to_str().unwrap()], "not found");
    assert!(!missing.exists(), "a failed get left {}", missing.display());
    assert!(ok(&["check", v]).contains("problems found: 0"));
    ntfsfix_clean(&img);
    // Refuses to overwrite, leaving the first image alone.
    let before = fs::read(&img).unwrap();
    fails(&["demo", v], "already exists");
    fails(&["demo", "--size"], "unknown option --size");
    assert!(!Path::new("--size").exists());
    assert!(fs::read(&img).unwrap() == before);
}

/// A shell variable cannot hold a hyphen: the rename to ntfs-ai once turned
/// `ntfsw="..."` into `ntfs-ai="..."`, which bash runs as a command, and
/// `"$ntfs-ai"` expands `$ntfs` and appends "-ai". Every script must parse and
/// must not use the tool's name as a variable.
#[test]
fn scripts_parse_and_use_no_hyphenated_variable() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts");
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "sh") {
            continue;
        }
        let st = std::process::Command::new("bash").arg("-n").arg(&p).status().unwrap();
        assert!(st.success(), "{}: bash -n failed", p.display());
        let text = std::fs::read_to_string(&p).unwrap();
        for (i, line) in text.lines().enumerate() {
            let code = line.trim_start();
            let bad_assign = code.split('=').next().is_some_and(|lhs| {
                code.contains('=') && !lhs.is_empty() && !lhs.contains(' ') && lhs.contains('-')
                    && lhs.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            });
            assert!(
                !bad_assign && !code.contains("$ntfs-") && !code.contains("${ntfs-"),
                "{}:{}: hyphen in a shell variable: {line}",
                p.display(),
                i + 1
            );
        }
    }
}
