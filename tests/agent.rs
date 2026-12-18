//! Tests for what AI agents drive: `find`, `batch`, `undo`, the `--json` error codes and
//! `help --json`.
//!
//! Every image, batch file and fake home (where the undo logs go) lives in a fresh temp folder
//! that is deleted afterwards. Needs the reference tools (scripts/build-ntfsprogs.sh).

#[path = "../src/ux.rs"]
#[allow(dead_code)]
mod ux;

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn tools() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/ntfsprogs");
    assert!(p.join("mkntfs").exists() && p.join("ntfsfix").exists(), "reference tools missing: run scripts/build-ntfsprogs.sh");
    p
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let p = std::env::temp_dir().join(format!("ntfs-ai-agent-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(p.join("home")).unwrap();
        Scratch(p)
    }
    fn path(&self, n: &str) -> PathBuf {
        self.0.join(n)
    }
    fn home(&self) -> PathBuf {
        self.0.join("home")
    }
    /// The undo logs this test's runs keep (under its fake home).
    fn undo_logs(&self) -> Vec<PathBuf> {
        let dir = if cfg!(target_os = "macos") {
            self.home().join("Library/Application Support/ntfs-ai/undo")
        } else {
            self.home().join(".local/state/ntfs-ai/undo")
        };
        let mut v: Vec<PathBuf> = fs::read_dir(dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        v.sort();
        v
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Run {
    ok: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Run ntfs-ai with HOME in the scratch folder (so undo logs and crash notes stay there),
/// feeding `stdin` if given.
fn run(s: &Scratch, args: &[&str], stdin: Option<&str>) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ntfs-ai"))
        .args(args)
        .env("HOME", s.home())
        .env_remove("SUDO_USER")
        .env_remove("SUDO_UID")
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(text) = stdin {
        child.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    Run { ok: out.status.success(), code: out.status.code(), stdout: String::from_utf8_lossy(&out.stdout).into_owned(), stderr: String::from_utf8_lossy(&out.stderr).into_owned() }
}

fn ok(s: &Scratch, args: &[&str]) -> String {
    let r = run(s, args, None);
    assert!(r.ok, "ntfs-ai {:?} failed: {}{}", args, r.stderr, r.stdout);
    r.stdout
}

fn batch(s: &Scratch, flags: &[&str], vol: &str, text: &str) -> Run {
    let mut args: Vec<&str> = flags.to_vec();
    args.extend(["batch", vol]);
    run(s, &args, Some(text))
}

/// A 64 MB sparse image formatted by mkntfs, label TESTVOL.
fn make_image(s: &Scratch, name: &str) -> PathBuf {
    let img = s.path(name);
    File::create(&img).unwrap().set_len(64 << 20).unwrap();
    let out = Command::new(tools().join("mkntfs")).args(["-F", "-Q", "-c", "4096", "-L", "TESTVOL"]).arg(&img).output().unwrap();
    assert!(out.status.success(), "mkntfs failed: {}", String::from_utf8_lossy(&out.stderr));
    img
}

/// ntfs-3g's checker and ntfs-ai's own must both find nothing wrong.
fn clean(s: &Scratch, img: &Path) {
    let out = Command::new(tools().join("ntfsfix")).arg("-n").arg(img).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("processed successfully"), "ntfsfix -n reported a problem:\n{}{}", text, String::from_utf8_lossy(&out.stderr));
    assert!(ok(s, &["check", img.to_str().unwrap()]).contains("problems found: 0"));
}

fn local(s: &Scratch, name: &str, len: usize) -> String {
    let p = s.path(name);
    fs::write(&p, vec![b'x'; len]).unwrap();
    p.to_str().unwrap().to_string()
}

/// Path and size of every entry, as `find` prints them (the time column left out).
fn tree(s: &Scratch, vol: &str) -> Vec<String> {
    ok(s, &["find", vol]).lines().map(|l| l.rsplit_once('\t').unwrap().0.to_string()).collect()
}

// ---------------------------------------------------------------------------------------------
// find

#[test]
fn find_lists_everything_recursively_with_filters() {
    let s = Scratch::new("find");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let small = local(&s, "small", 100);
    let mid = local(&s, "mid", 20 << 10);
    let big = local(&s, "big", 3 << 20);
    let r = batch(&s, &[], v, &format!(
        "mkdir /Photos\nmkdir /Photos/2009\nmkdir \"/Photos/2009/Deep er\"\nmkdir /Docs\n\
         put {small} /Photos/2009/IMG_1.JPG\nput {mid} \"/Photos/2009/Deep er/clip.MOV\"\nput {big} /Photos/big.png\n\
         put {small} /Docs/notes.txt\nput {mid} /Docs/report.PDF\n\
         touch /Photos/2009/IMG_1.JPG --mtime 1240000000\ntouch /Docs/notes.txt --mtime 1700000000\n"
    ));
    assert!(r.ok, "{}{}", r.stderr, r.stdout);
    // A DOS 8.3 name must not show the file twice.
    let out = Command::new(tools().join("ntfs-set-dosname")).arg(&img).args(["/Docs/report.PDF", "REPORT~1.PDF"]).output().unwrap();
    assert!(out.status.success(), "ntfs-set-dosname: {}", String::from_utf8_lossy(&out.stderr));

    let all = ok(&s, &["find", v]);
    let paths: Vec<&str> = all.lines().map(|l| l.split('\t').next().unwrap()).collect();
    assert_eq!(paths, [
        "/Docs", "/Photos", // the root first, in name order, then each folder
        "/Docs/notes.txt", "/Docs/report.PDF",
        "/Photos/2009", "/Photos/big.png",
        "/Photos/2009/Deep er", "/Photos/2009/IMG_1.JPG",
        "/Photos/2009/Deep er/clip.MOV",
    ], "{all}");
    assert!(!all.contains("$MFT") && !all.contains("REPORT~1"), "{all}");
    assert!(all.lines().any(|l| l == "/Photos/2009/IMG_1.JPG\t100\t2009-04-17 20:26"), "{all}");
    assert!(all.lines().any(|l| l.starts_with("/Photos\t-\t")), "{all}");

    let names = |args: &[&str]| -> Vec<String> {
        let mut a = vec!["find", v];
        a.extend_from_slice(args);
        ok(&s, &a).lines().map(|l| l.split('\t').next().unwrap().to_string()).collect()
    };
    assert_eq!(names(&["--name", "img_?.jpg"]), ["/Photos/2009/IMG_1.JPG"]);
    assert_eq!(names(&["--name", "*e*", "--type", "d"]), ["/Photos/2009/Deep er"]);
    assert_eq!(names(&["--ext", "jpg,.mov"]), ["/Photos/2009/IMG_1.JPG", "/Photos/2009/Deep er/clip.MOV"]);
    assert_eq!(names(&["--min-size", "10K", "--max-size", "1M"]), ["/Docs/report.PDF", "/Photos/2009/Deep er/clip.MOV"]);
    assert_eq!(names(&["--min-size", "3M"]), ["/Photos/big.png"]);
    assert_eq!(names(&["--older", "2010"]), ["/Photos/2009/IMG_1.JPG"]);
    assert_eq!(names(&["--newer", "2023-11-14", "--older", "2023-11-15"]), ["/Docs/notes.txt"]);
    assert_eq!(names(&["--type", "d"]), ["/Docs", "/Photos", "/Photos/2009", "/Photos/2009/Deep er"]);
    assert_eq!(names(&["/Photos/2009", "--type", "f"]), ["/Photos/2009/IMG_1.JPG", "/Photos/2009/Deep er/clip.MOV"]);

    let json = ok(&s, &["--json", "find", v, "/Docs"]);
    assert!(json.starts_with("{\"ok\":true,\"command\":\"find\""), "{json}");
    assert!(json.contains("{\"path\":\"/Docs/notes.txt\",\"dir\":false,\"size\":100,\"mtime\":1700000000}"), "{json}");
    let json = ok(&s, &["--json", "find", v, "--type", "d", "--name", "docs"]);
    assert!(json.contains("{\"path\":\"/Docs\",\"dir\":true,\"size\":null,\"mtime\":"), "{json}");

    for (args, want) in [
        (vec!["--size", "1"], "unknown option --size"),
        (vec!["--min-size", "lots"], "--min-size takes a size"),
        (vec!["--newer", "2009-1-1"], "--newer takes a date"),
        (vec!["--type", "x"], "--type takes f"),
        (vec!["Photos"], "NTFS paths start with /"),
    ] {
        let mut a = vec!["find", v];
        a.extend(args);
        let r = run(&s, &a, None);
        assert!(!r.ok && r.stderr.contains(want), "{a:?}: {}", r.stderr);
    }
    let r = run(&s, &["--json", "find", v, "/Nope"], None);
    assert!(!r.ok && r.stdout.contains("\"code\":\"not_found\""), "{}", r.stdout);
}

// ---------------------------------------------------------------------------------------------
// batch

#[test]
fn batch_of_500_lines_is_fast_and_correct() {
    let s = Scratch::new("batch500");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let src = local(&s, "f", 10);
    let n = 250;
    let puts: String = (0..n).map(|i| format!("put {src} /f{i}.txt\n")).collect();
    let r = batch(&s, &[], v, &puts);
    assert!(r.ok, "{}", r.stderr);

    // 250 mkdir and 250 mv, plus the folder they go in.
    let mut text = String::from("mkdir /Sorted\n");
    for i in 0..n {
        text.push_str(&format!("mkdir /Sorted/d{i}\nmv /f{i}.txt \"/Sorted/d{i}/file {i}.txt\"\n"));
    }
    let t = std::time::Instant::now();
    let r = batch(&s, &["--dry-run"], v, &text);
    let dry = t.elapsed();
    assert!(r.ok, "{}{}", r.stderr, r.stdout);
    let t = std::time::Instant::now();
    let r = batch(&s, &[], v, &text);
    let real = t.elapsed();
    assert!(r.ok, "{}", r.stderr);
    eprintln!("batch timing: {} lines, dry run {:.2}s, real run {:.2}s", 2 * n + 1, dry.as_secs_f64(), real.as_secs_f64());
    assert!(r.stdout.contains(&format!("batch done: {} lines", 2 * n + 1)), "{}", r.stdout);
    assert!(real.as_secs() < 120, "a 501-line batch took {real:?}");

    let found = tree(&s, v);
    assert_eq!(found.len(), 1 + 2 * n, "{found:?}");
    for i in 0..n {
        assert!(found.contains(&format!("/Sorted/d{i}/file {i}.txt\t10")), "file {i} missing");
    }
    assert!(!found.iter().any(|l| l.starts_with("/f")), "a file stayed in the root");
    clean(&s, &img);
    // One undo log, holding every line.
    let logs = s.undo_logs();
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert_eq!(fs::read_to_string(&logs[0]).unwrap().lines().filter(|l| l.starts_with("{\"line\":")).count(), 2 * n + 1);
}

#[test]
fn batch_with_a_bad_line_writes_nothing() {
    let s = Scratch::new("badline");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let mut text = String::new();
    for i in 1..=500 {
        text.push_str(&match i {
            300 => "mkdir /bad:name\n".to_string(),
            _ => format!("mkdir /d{i}\n"),
        });
    }
    let before = fs::read(&img).unwrap();
    for flags in [&[][..], &["--dry-run"][..], &["--json"][..]] {
        let r = batch(&s, flags, v, &text);
        assert!(!r.ok, "{flags:?}");
        assert!(r.stderr.contains("1 bad line(s), the first is line 300: \"bad:name\" can't be used on Windows"), "{}", r.stderr);
        assert!(fs::read(&img).unwrap() == before, "a refused batch changed the image ({flags:?})");
    }
    let r = batch(&s, &["--json"], v, &text);
    assert!(r.stdout.contains("\"entries\":[{\"line\":300,\"cmd\":\"mkdir /bad:name\",\"ok\":false,") && r.stdout.contains("\"code\":\"windows_name\""), "{}", r.stdout);

    // Every bad line is listed, with its number; comments and blank lines are skipped.
    let r = batch(&s, &[], v, "# sort\n\nmkdir /ok\nfrob /x\nmv /only-one\nmkdir \"/unclosed\nput /no/such/local /x\nattrib /ok\nmkdir relative\n");
    for want in ["line 4: frob: not a batch command", "line 5: mv takes 2 argument(s)", "line 6: a quote is not closed", "line 7: /no/such/local: No such file or directory", "line 8: attrib in a batch needs a change", "line 9: relative: NTFS paths start with /"] {
        assert!(r.stdout.contains(want), "{want} missing from {}", r.stdout);
    }
    assert!(!r.stdout.contains("line 3") && r.stderr.contains("6 bad line(s)"), "{}{}", r.stdout, r.stderr);
    assert!(fs::read(&img).unwrap() == before);
    assert!(s.undo_logs().is_empty(), "a refused batch made an undo log");
    let r = batch(&s, &[], v, "# nothing\n\n");
    assert!(!r.ok && r.stderr.contains("the batch has no commands"));
}

#[test]
fn batch_stops_at_the_first_failure() {
    let s = Scratch::new("stop");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let text = "mkdir /A\nmkdir /B\nmkdir \"/A/with space\"\nmv /missing /B/x\nmkdir /C\n";
    let r = batch(&s, &["--json"], v, text);
    assert!(!r.ok);
    assert!(r.stderr.contains("line 4 (mv /missing /B/x) failed:") && r.stderr.contains("3 of 5 lines were done before it and none after"), "{}", r.stderr);
    assert!(r.stdout.contains("\"code\":\"not_found\""), "{}", r.stdout);
    assert!(r.stdout.contains("{\"line\":3,\"cmd\":\"mkdir \\\"/A/with space\\\"\",\"ok\":true}") && r.stdout.contains("{\"line\":4,\"cmd\":\"mv /missing /B/x\",\"ok\":false,"), "{}", r.stdout);
    assert!(!r.stdout.contains("\"line\":5"), "{}", r.stdout);
    assert_eq!(tree(&s, v), ["/A\t-", "/B\t-", "/A/with space\t-"]);
    clean(&s, &img);
    // The write session closed: the volume takes another write, and undo reverses the three that ran.
    ok(&s, &["mkdir", v, "/D"]);
    ok(&s, &["rm", v, "/D"]);
    let out = ok(&s, &["undo", v]);
    assert!(out.contains("undo done"), "{out}");
    assert!(tree(&s, v).is_empty());
    clean(&s, &img);
}

/// Like `ntfs-ai batch ... | head` after head has quit: the batch still finishes and closes its
/// write session, instead of stopping part way with the volume marked for a check.
#[test]
fn batch_finishes_when_stdout_is_closed() {
    let s = Scratch::new("pipe");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let text: String = (0..50).map(|i| format!("mkdir /d{i}\n")).collect();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ntfs-ai"))
        .args(["batch", v])
        .env("HOME", s.home())
        .env_remove("SUDO_USER")
        .env_remove("SUDO_UID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    child.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(tree(&s, v).len(), 50);
    clean(&s, &img);
    ok(&s, &["mkdir", v, "/after"]); // not left marked dirty
}

/// A batch of only rm lines must not offer an undo it can't give.
#[test]
fn rm_only_batch_does_not_offer_undo() {
    let s = Scratch::new("rmonly");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let src = local(&s, "f", 10);
    ok(&s, &["put", v, &src, "/a.mp3"]);
    ok(&s, &["put", v, &src, "/b.mp3"]);
    let r = batch(&s, &[], v, "rm /a.mp3\nrm /b.mp3\n");
    assert!(r.ok, "{}{}", r.stderr, r.stdout);
    assert!(r.stdout.contains("batch done: 2 lines; none can be undone"), "{}", r.stdout);
    assert!(!r.stdout.contains("to reverse it"), "{}", r.stdout);
    let r = batch(&s, &[], v, "mkdir /x\n");
    assert!(r.stdout.contains("batch done: 1 lines; to reverse it: ntfs-ai undo"), "{}", r.stdout);
}

#[test]
fn batch_dry_run_follows_the_lines_before() {
    let s = Scratch::new("dry");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let src = local(&s, "f", 10);
    ok(&s, &["put", v, &src, "/IMG_1.JPG"]);
    let before = fs::read(&img).unwrap();
    // Each line needs what the ones before it made, moved or emptied.
    let good = "mkdir /Photos\nmkdir /Photos/2009\nmv /IMG_1.JPG /Photos/2009/IMG_1.JPG\nmkdir /A\nmkdir /A/x\nmv /A /B\nrm /B/x\nrm /B\nmv /Photos /Pics\nmv /Pics/2009/IMG_1.JPG /IMG_1.JPG\nrm /Pics/2009\n";
    let r = batch(&s, &["--dry-run"], v, good);
    assert!(r.ok, "{}{}", r.stderr, r.stdout);
    assert!(r.stdout.contains("line 3: would move /IMG_1.JPG to /Photos/2009/IMG_1.JPG") && r.stdout.contains("11 lines checked; nothing written"), "{}", r.stdout);
    assert!(r.stdout.contains("line 7 can't be undone (rm)"), "{}", r.stdout);
    assert!(fs::read(&img).unwrap() == before, "--dry-run wrote");

    let bad = "mkdir /A\nmkdir /A/x\nmv /A /B\nrm /B\nmv /IMG_1.JPG /A/y\nmkdir /IMG_1.JPG\nmv /B /B/inside\n";
    let r = batch(&s, &["--dry-run", "--json"], v, bad);
    assert!(!r.ok);
    for want in ["line 4: would fail: /B: directory not empty", "line 5: would fail: /A: No such file or directory", "line 6: would fail: /IMG_1.JPG: already exists", "line 7: would fail: /B -> /B/inside: Invalid argument"] {
        assert!(r.stdout.contains(want), "{want} missing from {}", r.stdout);
    }
    assert!(r.stdout.contains("\"code\":\"not_empty\""), "{}", r.stdout);
    assert!(r.stderr.contains("4 of 7 lines would fail, the first is line 4"), "{}", r.stderr);
    assert!(fs::read(&img).unwrap() == before, "--dry-run wrote");
    assert!(s.undo_logs().is_empty(), "--dry-run made an undo log");
    // And the good batch runs as its dry run said.
    let r = batch(&s, &[], v, good);
    assert!(r.ok, "{}", r.stderr);
    assert_eq!(tree(&s, v), ["/IMG_1.JPG\t10", "/Pics\t-"]);
}

// ---------------------------------------------------------------------------------------------
// undo

#[test]
fn undo_puts_the_tree_back() {
    let s = Scratch::new("undo");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let src = local(&s, "f", 1000);
    for f in ["/IMG_1.JPG", "/IMG_2.JPG", "/notes.txt", "/old.txt"] {
        ok(&s, &["put", v, &src, f]);
    }
    ok(&s, &["mkdir", v, "/Keep"]);
    ok(&s, &["touch", v, "/notes.txt", "--mtime", "1300000000", "--ctime-created", "1200000000"]);
    let tree_before = tree(&s, v);
    let ls_before = ok(&s, &["--json", "ls", v, "/", "-l"]);
    let attrib_before = ok(&s, &["attrib", v, "/IMG_2.JPG"]);

    let text = "mkdir /Photos\nmkdir /Photos/2009\nmv /IMG_1.JPG /Photos/2009/IMG_1.JPG\nmv /Keep /Photos/Keep\nput {src} /Photos/new.jpg\nln /IMG_2.JPG /Photos/link.jpg\nattrib /IMG_2.JPG +h +r\ntouch /notes.txt --mtime 1600000000 --created 1500000000\nlabel SORTED\nrm /old.txt\n"
        .replace("{src}", &src);
    let r = batch(&s, &[], v, &text);
    assert!(r.ok, "{}", r.stderr);
    assert!(r.stdout.contains("line 10 can't be undone (rm)"), "{}", r.stdout);
    assert!(ok(&s, &["info", v]).contains("label \"SORTED\""));
    assert_eq!(s.undo_logs().len(), 1);

    // --dry-run says what it would do and changes nothing.
    let mid = fs::read(&img).unwrap();
    let r = run(&s, &["--dry-run", "undo", v], None);
    assert!(r.ok, "{}{}", r.stderr, r.stdout);
    assert!(r.stdout.contains("line 3: would move /Photos/2009/IMG_1.JPG back to /IMG_1.JPG") && r.stdout.contains("line 1: would remove directory /Photos"), "{}", r.stdout);
    assert!(fs::read(&img).unwrap() == mid, "undo --dry-run wrote");

    let r = run(&s, &["--json", "undo", v], None);
    assert!(r.ok, "{}{}", r.stderr, r.stdout);
    assert!(r.stdout.contains("{\"line\":10,\"cmd\":\"rm /old.txt\",\"ok\":false,\"error\":\"can't be undone\",\"code\":\"irreversible\"}"), "{}", r.stdout);
    assert!(s.undo_logs().is_empty(), "the log stayed after a full undo");
    // The same tree, minus the file rm removed; the same times and attributes.
    let want: Vec<String> = tree_before.iter().filter(|l| !l.starts_with("/old.txt")).cloned().collect();
    assert_eq!(tree(&s, v), want);
    let ls_after = ok(&s, &["--json", "ls", v, "/", "-l"]);
    let notes = |ls: &str| ls.split("{\"name\":\"notes.txt\"").nth(1).unwrap().split('}').next().unwrap().to_string();
    assert_eq!(notes(&ls_after), notes(&ls_before), "notes.txt's times");
    assert_eq!(ok(&s, &["attrib", v, "/IMG_2.JPG"]), attrib_before);
    assert!(ok(&s, &["info", v]).contains("label \"TESTVOL\""));
    clean(&s, &img);

    // Nothing left to undo.
    let r = run(&s, &["--json", "undo", v], None);
    assert!(!r.ok && r.stdout.contains("\"code\":\"not_found\"") && r.stderr.contains("no batch to undo on this volume"), "{}{}", r.stdout, r.stderr);
}

#[test]
fn undo_reverses_what_it_can_and_keeps_the_rest() {
    let s = Scratch::new("partial");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let src = local(&s, "f", 10);
    ok(&s, &["put", v, &src, "/a.txt"]);
    let r = batch(&s, &[], v, "mkdir /P\nmv /a.txt /P/a.txt\nmkdir /Q\n");
    assert!(r.ok, "{}", r.stderr);
    // A change made after the batch is in the way of one line's undo.
    ok(&s, &["put", v, &src, "/Q/new.txt"]);
    let r = run(&s, &["--dry-run", "undo", v], None);
    assert!(!r.ok && r.stdout.contains("line 3: could not undo (mkdir /Q): /Q is not empty any more"), "{}", r.stdout);
    let r = run(&s, &["--json", "undo", v], None);
    assert!(!r.ok && r.code == Some(1));
    assert!(r.stdout.contains("\"code\":\"undo_incomplete\"") && r.stdout.contains("{\"line\":2,\"cmd\":\"mv /a.txt /P/a.txt\",\"ok\":true}"), "{}", r.stdout);
    assert_eq!(tree(&s, v), ["/Q\t-", "/a.txt\t10", "/Q/new.txt\t10"]);
    let logs = s.undo_logs();
    assert_eq!(logs.len(), 1);
    let log = fs::read_to_string(&logs[0]).unwrap();
    assert!(log.contains("\"cmd\":\"mkdir /Q\"") && !log.contains("/P"), "{log}");
    clean(&s, &img);
    // Clear the way and the rest goes.
    ok(&s, &["rm", v, "/Q/new.txt"]);
    assert!(ok(&s, &["undo", v]).contains("line 3: undone (remove directory /Q)"));
    assert!(s.undo_logs().is_empty());
    assert_eq!(tree(&s, v), ["/a.txt\t10"]);

    // A log is matched to its volume by serial: another volume's log is refused.
    let r = batch(&s, &[], v, "mkdir /Z\n");
    assert!(r.ok);
    let log = s.undo_logs().remove(0);
    let text = fs::read_to_string(&log).unwrap();
    let serial = log.file_stem().unwrap().to_str().unwrap().to_string();
    fs::write(&log, text.replace(&serial, "0123456789ABCDEF")).unwrap();
    let r = run(&s, &["--json", "undo", v], None);
    assert!(!r.ok && r.stdout.contains("\"code\":\"serial_mismatch\""), "{}", r.stdout);
    assert_eq!(tree(&s, v), ["/Z\t-", "/a.txt\t10"]);
}

/// What a person did to a file after the batch that made it is not undone with the batch.
#[test]
fn undo_keeps_a_file_that_was_changed_since() {
    let s = Scratch::new("undo-changed");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let src = local(&s, "f", 1000);
    ok(&s, &["put", v, &src, "/old.txt"]);
    let made = format!("put {src} /same.txt\nput {src} /edited.txt\nln /old.txt /link.txt\nput {src} /dated.txt\ntouch /dated.txt --mtime 1600000000\nput {src} /noted.txt\nstream put /noted.txt note {src}\ntouch /noted.txt --mtime 1500000000\nstream put /dated.txt note {src}\nstream put /noted.txt two {src}\n");
    assert!(batch(&s, &[], v, &made).ok);
    // As an editor leaves it: the same file, changed later.
    ok(&s, &["touch", v, "/edited.txt", "--mtime", "1700000000"]);
    let dry = run(&s, &["--dry-run", "undo", v], None);
    let real = run(&s, &["undo", v], None);
    for r in [&dry, &real] {
        let all = format!("{}{}", r.stdout, r.stderr);
        assert!(all.contains("/edited.txt was changed since, so it stays"), "{all}");
        assert_eq!(all.matches("changed since").count(), 1, "{all}");
    }
    assert_eq!(tree(&s, v), ["/edited.txt\t1000", "/old.txt\t1000"]);
    clean(&s, &img);
}

/// The same when the batch gave the file a date or a second name, or when it took the first one away.
#[test]
fn undo_keeps_what_only_it_would_delete() {
    let s = Scratch::new("undo-only-copy");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let src = local(&s, "f", 1000);
    ok(&s, &["put", v, &src, "/old.txt"]);
    let lines = format!("put {src} /dated.txt\ntouch /dated.txt --mtime 1600000000\nput {src} /two.txt\nln /two.txt /names.txt\nln /old.txt /new.txt\nrm /old.txt\n");
    assert!(batch(&s, &[], v, &lines).ok);
    for changed in ["/dated.txt", "/two.txt"] {
        ok(&s, &["touch", v, changed, "--mtime", "1700000000"]);
    }
    let dry = run(&s, &["--dry-run", "undo", v], None);
    let real = run(&s, &["undo", v], None);
    for r in [&dry, &real] {
        let all = format!("{}{}", r.stdout, r.stderr);
        assert!(all.contains("/new.txt is the only name its file has left"), "{all}");
        assert!(all.contains("/dated.txt was changed since, so it keeps its date"), "{all}");
        assert!(all.contains("/dated.txt was changed since, so it stays"), "{all}");
        assert!(all.contains("/two.txt was changed since, so it stays"), "{all}");
    }
    assert_eq!(tree(&s, v), ["/dated.txt\t1000", "/new.txt\t1000", "/two.txt\t1000"]);
    clean(&s, &img);
}

/// A log of version 0.2 does not say what the file held.
#[test]
fn undo_with_an_old_log_deletes_no_file() {
    let s = Scratch::new("undo-old-log");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let src = local(&s, "f", 1000);
    assert!(batch(&s, &[], v, &format!("put {src} /a.txt\n")).ok);
    let log = s.undo_logs().remove(0);
    let text = fs::read_to_string(&log).unwrap();
    let at = text.find(",\"size\":").expect("the log says what the file held");
    let end = at + text[at..].find('}').unwrap();
    fs::write(&log, format!("{}{}", &text[..at], &text[end..])).unwrap();
    let r = run(&s, &["undo", v], None);
    assert!(format!("{}{}", r.stdout, r.stderr).contains("was made by an older ntfs-ai"), "{}{}", r.stdout, r.stderr);
    assert_eq!(tree(&s, v), ["/a.txt\t1000"]);
}

// ---------------------------------------------------------------------------------------------
// error codes

/// Set VOLUME_IS_DIRTY in $Volume's VOLUME_INFORMATION, in both $MFT and $MFTMirr (as tests/ux.rs does).
fn set_dirty_flag(img: &Path) {
    let mut f = File::options().read(true).write(true).open(img).unwrap();
    let mut boot = [0u8; 512];
    f.read_exact(&mut boot).unwrap();
    let cluster = u16::from_le_bytes([boot[11], boot[12]]) as u64 * boot[13] as u64;
    let rec_size = match boot[64] as i8 {
        n if n < 0 => 1u64 << (-n),
        n => n as u64 * cluster,
    };
    for lcn in [u64::from_le_bytes(boot[48..56].try_into().unwrap()), u64::from_le_bytes(boot[56..64].try_into().unwrap())] {
        let off = lcn * cluster + 3 * rec_size;
        let mut rec = vec![0u8; rec_size as usize];
        f.seek(SeekFrom::Start(off)).unwrap();
        f.read_exact(&mut rec).unwrap();
        let mut a = u16::from_le_bytes([rec[20], rec[21]]) as usize;
        loop {
            let ty = u32::from_le_bytes(rec[a..a + 4].try_into().unwrap());
            assert_ne!(ty, 0xffff_ffff, "no VOLUME_INFORMATION attribute");
            if ty == 0x70 {
                let voff = u16::from_le_bytes([rec[a + 20], rec[a + 21]]) as usize;
                rec[a + voff + 10] |= 0x01;
                break;
            }
            a += u32::from_le_bytes(rec[a + 4..a + 8].try_into().unwrap()) as usize;
        }
        f.seek(SeekFrom::Start(off)).unwrap();
        f.write_all(&rec).unwrap();
    }
}

/// `--json` failure: one object on stdout with ok:false and this code.
fn code(s: &Scratch, args: &[&str]) -> String {
    let mut a = vec!["--json"];
    a.extend_from_slice(args);
    let r = run(s, &a, None);
    assert!(!r.ok, "{a:?} should fail");
    assert_eq!(r.stdout.lines().count(), 1, "{}", r.stdout);
    assert!(r.stdout.starts_with("{\"ok\":false,\"command\":"), "{}", r.stdout);
    let c = r.stdout.split("\"code\":\"").nth(1).unwrap_or_else(|| panic!("no code in {}", r.stdout));
    assert!(r.stdout.contains("\"message\":"), "{}", r.stdout);
    c.split('"').next().unwrap().to_string()
}

#[test]
fn json_failures_carry_a_stable_code() {
    let s = Scratch::new("codes");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let src = local(&s, "f", 10);
    ok(&s, &["mkdir", v, "/Full"]);
    ok(&s, &["put", v, &src, "/Full/a.txt"]);
    ok(&s, &["mkdir", v, "/already exists"]);

    assert_eq!(code(&s, &["rm", v, "/nothere"]), "not_found");
    assert_eq!(code(&s, &["rm", v, "/already exists/x"]), "not_found", "a name that reads like another code");
    assert_eq!(code(&s, &["mkdir", v, "/Full"]), "exists");
    assert_eq!(code(&s, &["mv", v, "/Full/a.txt", "/already exists"]), "exists");
    assert_eq!(code(&s, &["rm", v, "/Full"]), "not_empty");
    assert_eq!(code(&s, &["mkdir", v, "/a|b"]), "windows_name");
    assert_eq!(code(&s, &["mkdir", v]), "invalid_args");
    assert_eq!(code(&s, &["mkdir", v, "/a", "/b"]), "invalid_args");
    let r = run(&s, &["--json", "--min-free"], None);
    assert_eq!(r.code, Some(2), "argument errors keep exit status 2");
    assert!(r.stdout.contains("\"code\":\"invalid_args\""), "{}", r.stdout);
    assert_eq!(code(&s, &["--min-free", "100", "put", v, &src, "/b.txt"]), "no_space");

    // busy: another process holds the volume's lock.
    {
        use std::os::unix::io::AsRawFd;
        let f = File::open(&img).unwrap();
        assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        assert_eq!(code(&s, &["mkdir", v, "/x"]), "busy");
    }

    // dirty, with its fix.
    let dirty = s.path("dirty.img");
    fs::copy(&img, &dirty).unwrap();
    set_dirty_flag(&dirty);
    assert_eq!(code(&s, &["mkdir", dirty.to_str().unwrap(), "/x"]), "dirty");
    let r = run(&s, &["--json", "batch", dirty.to_str().unwrap()], Some("mkdir /x\n"));
    assert!(r.stdout.contains("\"code\":\"dirty\"") && r.stdout.contains("\"fix\":\"To fix: in Windows, run `chkdsk /f X:`"), "{}", r.stdout);
    let msg = r.stdout.split("\"message\":\"").nth(1).unwrap().split("\",").next().unwrap();
    assert!(!msg.contains("To fix"), "the fix is kept out of message: {msg}");

    // hibernated: a hiberfil.sys starting with "hibr", planted with ntfscp.
    let hib = s.path("hib.img");
    fs::copy(&img, &hib).unwrap();
    let mut data = b"hibr".to_vec();
    data.resize(8192, 0);
    fs::write(s.path("hiberfil.sys"), &data).unwrap();
    let out = Command::new(tools().join("ntfscp")).arg(&hib).arg(s.path("hiberfil.sys")).arg("/hiberfil.sys").output().unwrap();
    assert!(out.status.success(), "ntfscp: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(code(&s, &["--dry-run", "mkdir", hib.to_str().unwrap(), "/x"]), "hibernated");

    // journal_pending: the Windows-interrupted fixture.
    let journal = s.path("interrupted.img");
    let gz = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/windows-interrupted-1.img.gz");
    let out = Command::new("gunzip").arg("-c").arg(gz).output().unwrap();
    assert!(out.status.success());
    fs::write(&journal, out.stdout).unwrap();
    assert_eq!(code(&s, &["mkdir", journal.to_str().unwrap(), "/x"]), "journal_pending");

    // bitlocker.
    let bl = s.path("bitlocker.img");
    fs::copy(&img, &bl).unwrap();
    let mut f = File::options().write(true).open(&bl).unwrap();
    f.seek(SeekFrom::Start(3)).unwrap();
    f.write_all(b"-FVE-FS-").unwrap();
    drop(f);
    assert_eq!(code(&s, &["ls", bl.to_str().unwrap()]), "bitlocker");
}

/// The device-only refusals, on the messages main.rs and ux.rs make.
#[test]
fn codes_for_device_refusals() {
    let c = |m: &str| -> &'static str {
        let e: Box<dyn std::error::Error> = m.into();
        ux::error_code(e.as_ref())
    };
    assert_eq!(c("/dev/disk4s1 (label \"Photos\") is on the protected list /Users/x/.config/ntfs-ai/protected-volumes; refusing to write"), "protected");
    assert_eq!(c("/dev/disk4s1 has serial 1A2B (label \"is mounted at \"), not 99; refusing to write"), "serial_mismatch");
    assert_eq!(c("/dev/disk4s1 is mounted at /Volumes/X; unmount it first (diskutil unmount)"), "mounted");
    assert_eq!(c(&ux::fda_message("/dev/disk4s1")), "full_disk_access");
    assert_eq!(c(&ux::bitlocker_message("/dev/disk4s1")), "bitlocker");
    assert_eq!(c("/dev/disk4s1 is already open in ntfs-ai (mounted, or another command is writing); eject it or wait, then change it again"), "busy");
    assert_eq!(c("writing to a device needs --expect-serial; this volume's is 1A (label \"x\")"), "invalid_args");
    assert_eq!(c("/is mounted at x: File exists"), "exists", "a name that quotes another message");
    assert_eq!(c("/a: needs 2.0 MB but the volume has 1.0 MB free"), "no_space");
    assert_eq!(c("something new"), "other");
    let coded = ux::Coded { code: "undo_incomplete", message: "x: File exists".into() };
    assert_eq!(ux::error_code(&coded), "undo_incomplete");
    assert_eq!(ux::fix_for("journal_pending"), ux::fix_line("read-write mount refused: $LogFile holds records"));
    assert_eq!(ux::fix_for("not_found"), None);
}

// ---------------------------------------------------------------------------------------------
// help --json

#[test]
fn help_json_lists_every_command() {
    let s = Scratch::new("help");
    let out = ok(&s, &["--json", "help"]);
    assert!(out.starts_with("{\"ok\":true,\"command\":\"help\""), "{out}");
    for want in [
        "{\"name\":\"find\",\"args\":\"<volume> [dir]\",\"flags\":[\"--name <glob>\"",
        "{\"name\":\"batch\",\"args\":\"<volume> [file|-]\"",
        "{\"name\":\"undo\",\"args\":\"<volume>\"",
        "\"name\":\"undo-replay\"",
    ] {
        assert!(out.contains(want), "{want} missing from {out}");
    }
    assert!(out.contains("\"name\":\"mkdir\",\"args\":\"<volume> <ntfs-path>\",\"flags\":[\"--dry-run\",\"--allow-device\",\"--expect-serial <serial>\"],\"writes\":true"), "{out}");
    assert!(out.contains("\"name\":\"ls\",\"args\":\"<volume> [path]\",\"flags\":[\"-l\"],\"writes\":false"), "{out}");
    let text = ok(&s, &["help"]);
    assert!(text.contains("find  <volume> [dir] [filters]") && text.contains("batch <volume> [file|-]"), "{text}");
}

// ---------------------------------------------------------------------------------------------
// windows-ready

/// Copy `local` onto the volume as `dest` with ntfs-3g, which takes names ntfs-ai refuses.
fn plant(img: &Path, local: &str, dest: &str) {
    let out = Command::new(tools().join("ntfscp")).args(["-f", "-q"]).arg(img).args([local, dest]).output().unwrap();
    assert!(out.status.success(), "ntfscp {dest}: {}", String::from_utf8_lossy(&out.stderr));
}

/// Every kind of problem is found; the plan removes the clutter and renames
/// the bad names in an order that works; afterwards the drive is ready, every
/// good file is untouched, and undo puts the renamed names back.
#[test]
fn windows_ready_finds_problems_and_its_plan_fixes_them() {
    let s = Scratch::new("winready");
    let img = make_image(&s, "vol.img");
    let v = img.to_str().unwrap();
    let small = local(&s, "small", 100);
    let long = "d".repeat(200);
    let r = batch(&s, &[], v, &format!(
        "mkdir /Photos\nmkdir /.fseventsd\nmkdir /{long}\nmkdir /Photos/__MACOSX\nput {small} /Photos/__MACOSX/._a.jpg\n\
         put {small} /Photos/ok.jpg\nput {small} /Photos/._ok.jpg\nput {small} /Photos/.DS_Store\nput {small} /Photos/trailing\n\
         put {small} /.fseventsd/0001\nput {small} /{long}/{}\n", "f".repeat(60)
    ));
    assert!(r.ok, "{}{}", r.stderr, r.stdout);
    plant(&img, &small, "/Photos/x?.jpg");
    plant(&img, &small, "/Photos/trailing.");
    plant(&img, &small, "/aux.txt");

    let out = run(&s, &["windows-ready", v], None);
    assert!(out.ok, "{}{}", out.stderr, out.stdout);
    assert!(out.stdout.contains("Windows-ready: no, 3 problem(s)"), "{}", out.stdout);
    assert!(out.stdout.contains("/Photos/x?.jpg (it contains ?); rename to x_.jpg"), "{}", out.stdout);
    assert!(out.stdout.contains("/Photos/trailing. (it ends with a dot); rename to trailing (2)"), "{}", out.stdout);
    assert!(out.stdout.contains("/aux.txt (AUX is a reserved name); rename to _aux.txt"), "{}", out.stdout);
    assert!(out.stdout.contains("paths over 260 characters (Explorer may not open them): 1"), "{}", out.stdout);
    assert!(out.stdout.contains("Mac clutter (._ files, .DS_Store, Spotlight and Trash folders): 6"), "{}", out.stdout);

    let json = ok(&s, &["--json", "windows-ready", v]);
    assert!(json.contains(r#"{"kind":"bad_name","path":"/Photos/x?.jpg","why":"it contains ?","rename_to":"/Photos/x_.jpg"}"#), "{json}");
    assert!(json.contains(r#"{"kind":"mac_clutter","path":"/.fseventsd"}"#), "{json}");

    let plan = s.path("fix.txt");
    let p = plan.to_str().unwrap();
    ok(&s, &["windows-ready", v, "--plan", p]);
    let again = run(&s, &["windows-ready", v, "--plan", p], None);
    assert!(!again.ok && again.stderr.contains("never overwrites"), "{}", again.stderr);
    let text = fs::read_to_string(&plan).unwrap();
    let r = run(&s, &["batch", v, p], None);
    assert!(r.ok, "plan failed:\n{text}\n{}{}", r.stderr, r.stdout);
    clean(&s, &img);

    let after = ok(&s, &["windows-ready", v]);
    assert!(after.contains("Windows-ready: yes") && after.contains("Mac clutter (._ files, .DS_Store, Spotlight and Trash folders): 0"), "{after}");
    let mut t = tree(&s, v);
    t.sort();
    for w in ["/Photos", "/Photos/ok.jpg", "/Photos/trailing", "/Photos/trailing (2)", "/Photos/x_.jpg", "/_aux.txt"] {
        assert!(t.iter().any(|l| l.starts_with(&format!("{w}\t"))), "{w} missing: {t:?}");
    }
    assert!(!t.iter().any(|l| l.contains("._") || l.contains(".DS_Store") || l.contains(".fseventsd") || l.contains("__MACOSX")), "{t:?}");

    // Undo never writes a name Windows can't use back: those lines stay done.
    let u = run(&s, &["undo", v], None);
    assert!(!u.ok && u.stderr.contains("3 line(s) could not be undone"), "{}{}", u.stderr, u.stdout);
    assert!(u.stdout.contains("\"aux.txt\" can't be used on Windows (AUX is a reserved name)"), "{}", u.stdout);
    let back = ok(&s, &["find", v]);
    assert!(back.contains("/_aux.txt\t") && back.contains("/Photos/x_.jpg\t") && back.contains("/Photos/trailing (2)\t"), "{back}");
    clean(&s, &img);
}
