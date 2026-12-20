//! Tests for the app's privileged steps (`admin health|repair|undo|eject`), `open` without a
//! password, and `opened_at` in `drives`.
//!
//! The disk tests attach their own image files with hdiutil. The user owns such a device, so
//! every step runs without a password. No test shows a dialog (NTFS_AI_NO_PROMPT is set on
//! every run) or acts on a device it did not attach. The steps run as root are not covered:
//! that takes a password.

#[path = "../src/drives_parse.rs"]
mod parse;
use parse::*;

// ---------------------------------------------------------------------------------------------
// Pure functions

#[test]
fn root_command_lines_are_validated_and_quoted() {
    let a = HelperArgs { exe: "/Users/o'brien/My \"T\" $(id)/ntfs-ai-cli", dev: "/dev/disk4s1", user: "o.brien", uid: 501, gid: 20, home: "/Users/o'brien", write: false };
    assert_eq!(
        admin_helper_command(&a, "repair", Some("1A2B3C4D5E6F7081")).unwrap(),
        "'/Users/o'\\''brien/My \"T\" $(id)/ntfs-ai-cli' admin --root-helper repair '/dev/disk4s1' --user 'o.brien' --uid 501 --gid 20 --home '/Users/o'\\''brien' --serial 1A2B3C4D5E6F7081"
    );
    assert!(admin_helper_command(&a, "health", None).unwrap().ends_with("--home '/Users/o'\\''brien'"));
    for action in ["format", "health; reboot", ""] {
        assert!(admin_helper_command(&a, action, None).is_err(), "{action:?}");
    }
    for serial in ["", "1A2B", "1A2B3C4D5E6F708;", "1A2B3C4D5E6F7081 ; reboot", "$(reboot)1234567"] {
        assert!(admin_helper_command(&a, "undo", Some(serial)).is_err(), "{serial:?}");
    }
    assert!(admin_helper_command(&HelperArgs { dev: "/dev/disk4s1;id", ..a }, "undo", None).is_err());
}

/// The root server's words are the ones a shell makes of the password box's command line.
#[cfg(unix)]
#[test]
fn both_ways_to_root_run_the_same_step() {
    const S: &str = "1A2B3C4D5E6F7081";
    let args = |dev, write| HelperArgs { exe: "x", dev, user: "o.brien", uid: 501, gid: 20, home: "/Users/o'brien \"$(id)\" é", write };
    let a = args("/dev/disk4s1", false);
    for (action, write, serial) in [("health", false, None), ("identity", false, None), ("eject", false, Some(S)), ("repair", false, Some(S)), ("open", false, None), ("open", true, Some(S))] {
        let a = args("/dev/disk4s1", write);
        let shell = if action == "open" { helper_command(&a, serial) } else { admin_helper_command(&a, action, serial) }.unwrap();
        let o = std::process::Command::new("/bin/sh").args(["-c", &format!("set -- {shell}; shift; printf '%s\\n' \"$@\"")]).output().unwrap();
        assert_eq!(helper_argv(&a, action, serial).unwrap(), String::from_utf8(o.stdout).unwrap().lines().collect::<Vec<_>>(), "{action}");
    }
    assert!(helper_argv(&a, "format", None).is_err() && helper_argv(&a, "serve", None).is_err());
    assert!(helper_argv(&a, "undo", Some("1A2B")).is_err() && helper_argv(&args("/dev/disk4", false), "open", None).is_err());
}

#[test]
fn answers_survive_osascript() {
    let json = "{\"label\":\"A \\\"q\\\" \\\\ é 日本 🎒\\n\"}";
    let line = encode_answer(json);
    assert!(line.bytes().all(|b| (0x20..0x7f).contains(&b)));
    // osascript ends lines with CR inside, LF at the end
    for out in [line.clone(), format!("{line}\n"), format!("{line}\r\n"), format!("{line}\rlater output\n")] {
        assert_eq!(decode_answer(&out).as_deref(), Some(json));
    }
    // only a first line counts, and only a whole one
    assert_eq!(decode_answer(&format!("label\n{line}")), None);
    assert_eq!(decode_answer(&format!("label {line}")), None);
    assert_eq!(decode_answer(&line[..line.len() - 1]), None);
    assert_eq!(decode_answer("NTFS-AI-ANSWER zz"), None);
    assert_eq!(decode_answer("NTFS-AI-ANSWER "), None);
    assert_eq!(decode_answer(""), None);
}

#[test]
fn ps_lines_name_the_volume_ntfs_ai_serves() {
    let p = |cmd: &str| parse_ps_line(&format!("  812     0 {cmd}"));
    let m = p("/Applications/My App.app/Contents/MacOS/ntfs-ai-cli --allow-device --expect-serial 1A2B3C4D5E6F7081 --write mount /dev/disk4s1 /Volumes/OLD \"PC\" é").unwrap();
    assert_eq!((m.pid, m.uid, m.dev.as_str(), m.mount.as_deref(), m.serial.as_deref()), (812, 0, "/dev/disk4s1", Some("/Volumes/OLD \"PC\" é"), Some("1A2B3C4D5E6F7081")));
    assert_eq!(p("ntfs-ai mount /dev/disk4s1").unwrap().mount.as_deref(), Some(""));
    assert_eq!(p("ntfs-ai mount /dev/disk4s1 /x y --write").unwrap().mount.as_deref(), Some("/x y"));
    // another command on the drive: known, but not a mount
    assert_eq!(p("/opt/bin/ntfs-ai --json put /dev/disk12s3 a /mount").unwrap().mount, None);
    // an eject waits for the others, so it must not count itself or its parent
    assert_eq!(p("/opt/bin/ntfs-ai --json admin eject /dev/disk4s1"), None);
    assert_eq!(p("/opt/bin/ntfs-ai admin --root-helper eject /dev/disk4s1 --user u"), None);
    // the copy the root server runs from, and the server itself
    assert_eq!(p("/var/run/ntfs-ai-helper.Ab12Cd34/ntfs-ai-cli mount /dev/disk4s1 /Volumes/OLD PC").unwrap().mount.as_deref(), Some("/Volumes/OLD PC"));
    assert_eq!(p("/var/run/ntfs-ai-helper.Ab12Cd34/ntfs-ai-cli admin --root-helper serve"), None);
    for other in ["/opt/bin/ntfs-ai drives", "/opt/bin/ntfs-air mount /dev/disk4s1", "vi mount /dev/disk4s1", "ntfs-ai info /tmp/x.img", "ntfs-ai"] {
        assert_eq!(p(other), None, "{other}");
    }
    assert_eq!(parse_ps_line(""), None);
    assert!(is_our_exe("/opt/homebrew/bin/ntfs-ai") && is_our_exe("/a b/ntfs-ai-cli") && !is_our_exe("/usr/bin/sudo") && !is_our_exe("/bin/zsh"));
}

#[test]
fn names_that_would_mount_somewhere_else() {
    assert_eq!(volume_dir_name(".."), "NTFS");
    assert_eq!(volume_dir_name(" . "), "NTFS");
    assert_eq!(volume_dir_name("/../"), "NTFS");
    assert_eq!(volume_dir_name("a\nb"), "ab");
    assert_eq!(volume_dir_name("..x"), "..x");
    assert_eq!(whole_disk("/dev/disk12s3").as_deref(), Some("/dev/disk12"));
    assert_eq!(whole_disk("/dev/disk12"), None);
}

#[test]
fn only_the_mounts_own_words_mean_it_closed_clean() {
    assert!(closed_clean("x\nunmounted OLD PC; the drive checks clean and is safe to unplug\n"));
    assert!(!closed_clean("unmounted OLD PC\n"));
    assert!(!closed_clean("ntfs-ai: the volume stays marked for a full check: run chkdsk on Windows before writing to it again\n"));
    assert!(!closed_clean(""));
}

// ---------------------------------------------------------------------------------------------
// On attached images

#[cfg(target_os = "macos")]
mod attached {
    use super::parse::*;
    use serde_json::Value;
    use std::fs::{self, File};
    use std::io::{Read, Seek, SeekFrom, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const START: u64 = 1 << 20; // where the partition begins on the disk image

    fn run(prog: &str, args: &[&str]) -> (bool, String) {
        let o = Command::new(prog).args(args).stdin(Stdio::null()).output().unwrap();
        (o.status.success(), String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr))
    }

    /// An attached disk image with one NTFS partition, its own HOME, and nothing left behind.
    struct Disk {
        dir: PathBuf,
        dev: String,
    }

    impl Disk {
        fn new(name: &str, label: &str, dirty: bool) -> Disk {
            let dir = Self::dir(name);
            let vol = dir.join("vol.img");
            File::create(&vol).unwrap().set_len(64 << 20).unwrap();
            let o = Command::new(env!("CARGO_BIN_EXE_ntfs-ai")).env("HOME", &dir).arg("format").arg(&vol).args(["--label", label]).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
            if dirty {
                set_dirty_flag(&vol);
            }
            Self::attach(dir, &vol, &[])
        }

        fn dir(name: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!("ntfs-ai-admin-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            dir.canonicalize().unwrap()
        }

        /// Put `vol` in a partitioned disk image and attach that, without mounting it.
        fn attach(dir: PathBuf, vol: &Path, extra: &[&str]) -> Disk {
            let size = fs::metadata(vol).unwrap().len();
            let img = dir.join("disk.img");
            let mut f = File::create(&img).unwrap();
            let mut mbr = [0u8; 512];
            mbr[446..454].copy_from_slice(&[0, 0xfe, 0xff, 0xff, 7, 0xfe, 0xff, 0xff]);
            mbr[454..458].copy_from_slice(&((START / 512) as u32).to_le_bytes());
            mbr[458..462].copy_from_slice(&((size / 512) as u32).to_le_bytes());
            mbr[510..].copy_from_slice(&[0x55, 0xaa]);
            f.write_all(&mbr).unwrap();
            f.seek(SeekFrom::Start(START)).unwrap();
            std::io::copy(&mut File::open(vol).unwrap(), &mut f).unwrap();
            drop(f);
            fs::remove_file(vol).unwrap();
            let mut d = Disk { dir, dev: String::new() };
            d.dev = d.attach_again(extra);
            d
        }

        fn attach_again(&self, extra: &[&str]) -> String {
            let img = self.dir.join("disk.img");
            let mut args = vec!["attach", "-nomount", "-plist", "-imagekey", "diskimage-class=CRawDiskImage"];
            args.extend(extra);
            let o = Command::new("/usr/bin/hdiutil").args(&args).arg(&img).output().unwrap();
            assert!(o.status.success(), "hdiutil: {}", String::from_utf8_lossy(&o.stderr));
            let out = String::from_utf8_lossy(&o.stdout);
            let p = parse_plist(&out[out.find("<?xml").unwrap()..]).unwrap();
            p.array("system-entities").iter().filter_map(|e| e.str("dev-entry")).find(|d| valid_partition(d)).expect("no partition on the attached image")
        }

        /// The whole disk this image is attached as now, if it is. Disk numbers are reused.
        fn whole(&self) -> Option<String> {
            let p = parse_plist(&run("/usr/bin/hdiutil", &["info", "-plist"]).1).ok()?;
            let img = self.dir.join("disk.img").to_string_lossy().into_owned();
            let mine = p.array("images").iter().find(|i| i.str("image-path").as_deref() == Some(img.as_str()))?;
            mine.array("system-entities").iter().filter_map(|e| e.str("dev-entry")).min_by_key(String::len)
        }

        fn cli(&self, args: &[&str]) -> Value {
            let o = Command::new(env!("CARGO_BIN_EXE_ntfs-ai")).arg("--json").args(args).env("HOME", &self.dir).env("NTFS_AI_NO_PROMPT", "1").env_remove("SUDO_USER").stdin(Stdio::null()).output().unwrap();
            let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&o.stderr)));
            assert_eq!(v["ok"] == true, o.status.success(), "{args:?}");
            v
        }

        fn ok(&self, args: &[&str]) -> Value {
            let v = self.cli(args);
            assert_eq!(v["ok"], true, "{args:?}: {v}");
            v
        }

        /// The one entry of an `admin` step.
        fn admin(&self, args: &[&str]) -> Value {
            let v = self.ok(&[&["admin"], args].concat());
            assert_eq!(v["entries"].as_array().map(Vec::len), Some(1), "{v}");
            v["entries"][0].clone()
        }

        fn refused(&self, args: &[&str], code: &str) -> Value {
            let v = self.cli(args);
            assert_eq!((&v["ok"], v["code"].as_str()), (&Value::Bool(false), Some(code)), "{args:?}: {v}");
            v
        }

        /// This image's own entry in `drives`.
        fn listed(&self) -> Value {
            let v = self.ok(&["drives"]);
            v["entries"].as_array().unwrap().iter().find(|e| e["device"] == self.dev.as_str()).expect("the test image is not listed").clone()
        }

        fn serial(&self) -> String {
            self.listed()["serial"].as_str().unwrap().to_string()
        }

        fn bytes(&self) -> Vec<u8> {
            fs::read(&self.dev).unwrap()
        }

        fn until(&self, what: &str, mut f: impl FnMut() -> bool) {
            let end = Instant::now() + Duration::from_secs(20);
            while !f() {
                assert!(Instant::now() < end, "waited 20 s: {what}");
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }

    impl Drop for Disk {
        fn drop(&mut self) {
            // Only mounts under this test's own folder.
            let root = self.dir.join("NTFS").to_string_lossy().into_owned();
            for l in run("/sbin/mount", &[]).1.lines() {
                if let Some(mp) = l.split_once(":/ on ").map(|(_, m)| m).filter(|m| m.starts_with(&root)).and_then(|m| m.rsplit_once(" (")) {
                    run("/sbin/umount", &["-f", mp.0]);
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
            // macOS may still be looking at a volume just written, so try for a while.
            let mut said = String::new();
            for _ in 0..20 {
                let Some(w) = self.whole() else {
                    let _ = fs::remove_dir_all(&self.dir);
                    return;
                };
                said = run("/usr/bin/hdiutil", &["detach", "-force", &w]).1;
                std::thread::sleep(Duration::from_millis(500));
            }
            eprintln!("LEFT ATTACHED: {}: {said}", self.dir.display());
        }
    }

    /// Set VOLUME_IS_DIRTY in $Volume, in both $MFT and $MFTMirr (as tests/ux.rs does).
    fn set_dirty_flag(img: &Path) {
        let mut f = File::options().read(true).write(true).open(img).unwrap();
        let mut boot = [0u8; 512];
        f.read_exact(&mut boot).unwrap();
        let cluster = u16::from_le_bytes([boot[11], boot[12]]) as u64 * boot[13] as u64;
        let rec_size = match boot[64] as i8 {
            n if n < 0 => 1u64 << -n,
            n => n as u64 * cluster,
        };
        for at in [48, 56] {
            let off = u64::from_le_bytes(boot[at..at + 8].try_into().unwrap()) * cluster + 3 * rec_size;
            let mut rec = vec![0u8; rec_size as usize];
            f.seek(SeekFrom::Start(off)).unwrap();
            f.read_exact(&mut rec).unwrap();
            let word = |r: &[u8], i: usize| u32::from_le_bytes(r[i..i + 4].try_into().unwrap());
            let mut a = u16::from_le_bytes([rec[20], rec[21]]) as usize;
            while word(&rec, a) != 0x70 {
                assert_ne!(word(&rec, a), u32::MAX, "no VOLUME_INFORMATION attribute");
                a += word(&rec, a + 4) as usize;
            }
            let flags = a + u16::from_le_bytes([rec[a + 20], rec[a + 21]]) as usize + 10;
            rec[flags] |= 1;
            f.seek(SeekFrom::Start(off)).unwrap();
            f.write_all(&rec).unwrap();
        }
    }

    #[test]
    fn health_clean_then_undo_a_batch() {
        let d = Disk::new("clean", "CLEAN", false);
        let before = d.bytes();
        let h = d.admin(&["health", &d.dev]);
        let s = d.serial();
        assert_eq!((h["action"].as_str(), h["device"].as_str(), h["label"].as_str(), h["serial"].as_str()), (Some("health"), Some(d.dev.as_str()), Some("CLEAN"), Some(s.as_str())));
        assert_eq!((h["state"].as_str(), &h["problems"], &h["windows_ready"], &h["undo_lines"]), (Some("ok"), &serde_json::json!([]), &Value::Bool(true), &serde_json::json!(0)));
        assert!(h["size_bytes"].as_u64().unwrap() > h["free_bytes"].as_u64().unwrap());
        assert_eq!(d.admin(&["identity", &d.dev]), serde_json::json!({"action": "identity", "device": d.dev, "label": "CLEAN", "serial": s}));
        assert!(d.bytes() == before, "health wrote to the volume");
        // Another drive under the same number is not ejected, and the right one is.
        d.refused(&["admin", "eject", &d.dev, "--expect-serial", "0000000000000001"], "serial_mismatch");
        assert!(d.whole().is_some());

        d.refused(&["admin", "undo", &d.dev, "--expect-serial", &s], "not_found"); // no batch yet
        let plan = d.dir.join("plan.txt");
        fs::write(&plan, "mkdir /A\nmkdir /A/B\nlabel NEWNAME\n").unwrap();
        d.ok(&["--allow-device", "--expect-serial", &s, "batch", &d.dev, plan.to_str().unwrap()]);
        let h = d.admin(&["health", &d.dev]);
        assert_eq!((h["undo_lines"].as_u64(), h["label"].as_str()), (Some(3), Some("NEWNAME")));

        let held = d.bytes();
        d.refused(&["admin", "undo", &d.dev], "invalid_args");
        d.refused(&["admin", "undo", &d.dev, "--expect-serial", "xyz"], "invalid_args");
        d.refused(&["admin", "undo", &d.dev, "--expect-serial", "0000000000000001"], "serial_mismatch");
        d.refused(&["--dry-run", "admin", "undo", &d.dev, "--expect-serial", &s], "invalid_args");
        d.refused(&["admin", "repair", &d.dev, "--expect-serial", "0000000000000001"], "serial_mismatch");
        d.refused(&["admin", "repair", &d.dev, "--expect-serial", &s], "unsupported_state");
        assert!(d.bytes() == held, "a refused step wrote to the volume");

        let u = d.admin(&["undo", &d.dev, "--expect-serial", &s]);
        assert_eq!(u, serde_json::json!({"action": "undo", "device": d.dev, "lines": 3}));
        let h = d.admin(&["health", &d.dev]);
        assert_eq!((h["undo_lines"].as_u64(), h["label"].as_str(), h["state"].as_str()), (Some(0), Some("CLEAN"), Some("ok")));
        assert_eq!(d.admin(&["eject", &d.dev, "--expect-serial", &s])["safe_to_unplug"], true);
    }

    #[test]
    fn dirty_volume_is_reported_and_not_touched() {
        let d = Disk::new("dirty", "DIRTYVOL", true);
        let before = d.bytes();
        let h = d.admin(&["health", &d.dev]);
        assert_eq!((h["state"].as_str(), &h["windows_ready"]), (Some("dirty"), &Value::Bool(false)));
        assert!(h["problems"][0].as_str().unwrap().contains("chkdsk /f"), "{h}");
        let s = d.serial();
        let r = d.refused(&["admin", "repair", &d.dev, "--expect-serial", &s], "dirty");
        assert!(r["message"].as_str().unwrap().contains("chkdsk /f"), "{r}");
        let r = d.refused(&["open", &d.dev, "--write"], "dirty");
        assert!(r["fix"].as_str().unwrap().contains("chkdsk /f"), "{r}");
        assert!(d.bytes() == before, "a dirty volume was written");
    }

    #[test]
    fn hibernated_and_bitlocker_states() {
        let d = Disk::new("hiber", "SLEEPING", false);
        let s = d.serial();
        let hiber = d.dir.join("hiberfil.sys");
        let mut data = vec![0u8; 8192];
        data[..4].copy_from_slice(b"hibr");
        fs::write(&hiber, data).unwrap();
        d.ok(&["--allow-device", "--expect-serial", &s, "put", &d.dev, hiber.to_str().unwrap(), "/h"]);
        d.ok(&["--allow-device", "--expect-serial", &s, "mv", &d.dev, "/h", "/hiberfil.sys"]);
        let h = d.admin(&["health", &d.dev]);
        assert_eq!(h["state"], "hibernated", "{h}");
        assert!(h["problems"][0].as_str().unwrap().contains("powercfg /h off"), "{h}");
        let r = d.refused(&["admin", "repair", &d.dev, "--expect-serial", &s], "unsupported_state");
        assert!(r["message"].as_str().unwrap().contains("powercfg /h off"), "{r}");

        // BitLocker: the boot sector's name is all that can be read
        let mut f = File::options().read(true).write(true).open(&d.dev).unwrap();
        let mut boot = [0u8; 4096];
        f.read_exact(&mut boot).unwrap();
        boot[3..11].copy_from_slice(b"-FVE-FS-");
        f.seek(SeekFrom::Start(0)).unwrap();
        f.write_all(&boot).unwrap();
        drop(f);
        let h = d.admin(&["health", &d.dev]);
        assert_eq!((h["state"].as_str(), &h["serial"], &h["free_bytes"], h["size_bytes"].as_u64()), (Some("bitlocker"), &Value::Null, &Value::Null, Some(64 << 20)));
        d.refused(&["admin", "undo", &d.dev, "--expect-serial", &s], "bitlocker");
    }

    /// The real osascript, without administrator rights, so there is no dialog.
    #[test]
    fn answers_survive_the_real_osascript() {
        let json = "{\"label\":\"A \\\"q\\\" \\\\ é 日本 🎒 'x'\"}";
        let shell = format!("printf '%s\\nmore\\n' {}", sh_quote(&encode_answer(json)));
        let (ok, out) = run("/usr/bin/osascript", &["-e", &format!("do shell script {}", applescript_str(&shell))]);
        assert!(ok && out.contains("more"), "{out}");
        assert_eq!(decode_answer(&out).as_deref(), Some(json), "{out:?}");
    }

    #[test]
    fn repair_replays_the_windows_journal_and_keeps_an_undo_file() {
        let dir = Disk::dir("repair");
        let vol = dir.join("vol.img");
        let gz = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/windows-interrupted-1.img.gz");
        assert!(Command::new("/usr/bin/gunzip").arg("-c").arg(gz).stdout(File::create(&vol).unwrap()).status().unwrap().success());
        let d = Disk::attach(dir, &vol, &[]);
        let before = d.bytes();
        let h = d.admin(&["health", &d.dev]);
        assert_eq!(h["state"], "journal_pending", "{h}");
        let s = h["serial"].as_str().unwrap().to_string();
        d.refused(&["admin", "repair", &d.dev], "invalid_args");
        assert!(d.bytes() == before);
        let r = d.admin(&["repair", &d.dev, "--expect-serial", &s]);
        assert_eq!((r["action"].as_str(), r["state"].as_str()), (Some("repair"), Some("ok")), "{r}");
        let undo = r["undo_file"].as_str().unwrap();
        assert!(undo.starts_with(d.dir.join("Library/Application Support/ntfs-ai/repairs").join(&s).to_str().unwrap()), "{undo}");
        assert_eq!(d.admin(&["health", &d.dev])["state"], "ok");
        d.refused(&["admin", "repair", &d.dev, "--expect-serial", &s], "unsupported_state");
        d.ok(&["--allow-device", "--expect-serial", &s, "undo-replay", &d.dev, undo]);
        assert!(d.bytes() == before, "the undo file did not bring the volume back");
    }

    /// Windows keeps an LFS 1.x log on USB sticks. The replay refuses it, so no repair is offered.
    #[test]
    fn an_older_windows_journal_is_sent_to_windows() {
        let dir = Disk::dir("old-journal");
        let vol = dir.join("vol.img");
        let gz = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/windows-interrupted-1.img.gz");
        let mut image = Command::new("/usr/bin/gunzip").arg("-c").arg(gz).output().unwrap().stdout;
        let pages: Vec<usize> = (0..image.len()).step_by(4096).filter(|&at| image[at..].starts_with(b"RSTR")).collect();
        assert_eq!(pages.len(), 2);
        for at in pages {
            assert_eq!(image[at + 0x1c], 2);
            image[at + 0x1a] = 1; // minor, then major
            image[at + 0x1c] = 1;
        }
        fs::write(&vol, image).unwrap();
        let d = Disk::attach(dir, &vol, &[]);
        let before = d.bytes();
        let h = d.admin(&["health", &d.dev]);
        assert_eq!(h["state"], "dirty", "{h}");
        assert!(h["problems"][0].as_str().unwrap().contains("Windows has to finish its last save"), "{h}");
        let s = h["serial"].as_str().unwrap().to_string();
        d.refused(&["admin", "repair", &d.dev, "--expect-serial", &s], "dirty");
        assert!(d.bytes() == before);
    }

    #[test]
    fn protected_and_password_refusals() {
        let d = Disk::new("protected", "Mamá's Drive", false);
        let s = d.serial();
        let list = d.dir.join(".config/ntfs-ai/protected-volumes");
        fs::create_dir_all(list.parent().unwrap()).unwrap();
        let before = d.bytes();
        for entry in ["label:mamá's drive".to_string(), format!("serial:{s}")] {
            fs::write(&list, entry).unwrap();
            assert_eq!(d.listed()["protected"], true);
            d.refused(&["admin", "health", &d.dev], "protected");
            d.refused(&["admin", "identity", &d.dev], "protected");
            d.refused(&["admin", "undo", &d.dev, "--expect-serial", &s], "protected");
            d.refused(&["admin", "repair", &d.dev, "--expect-serial", &s], "protected");
            d.refused(&["open", &d.dev], "protected");
        }
        fs::remove_file(&list).unwrap();

        // A device this user can't write needs the password; health and open only read.
        run("/usr/bin/hdiutil", &["detach", &d.whole().unwrap()]);
        let mut d = d;
        d.dev = d.attach_again(&["-readonly"]);
        for step in ["undo", "repair"] {
            d.refused(&["admin", step, &d.dev, "--expect-serial", &s], "needs_password");
        }
        d.refused(&["open", &d.dev, "--write"], "needs_password");
        assert_eq!(d.admin(&["health", &d.dev])["state"], "ok");
        assert!(d.bytes() == before);
        // The root side refuses to run as anyone else.
        let o = Command::new(env!("CARGO_BIN_EXE_ntfs-ai")).args(["admin", "--root-helper", "health", &d.dev, "--user", "root", "--uid", "0", "--gid", "0", "--home", "/"]).output().unwrap();
        assert!(decode_answer(&String::from_utf8_lossy(&o.stdout)).unwrap().contains("must run as root"));
    }

    #[test]
    fn open_shows_in_drives_until_the_eject() {
        for (name, label, write) in [("ro", "T \"q\" \\b é (x) on y", false), ("rw", "Trailing & 'sp", true), ("dots", "..", false)] {
            let d = Disk::new(name, label, false);
            let e = d.listed();
            assert_eq!((&e["opened_at"], &e["opened_writable"], e["label"].as_str()), (&Value::Null, &Value::Null, Some(label)));
            let mut args = vec!["open", &d.dev];
            if write {
                args.push("--write");
            }
            d.ok(&args);
            let e = d.listed();
            let mp = d.dir.join("NTFS").join(volume_dir_name(label));
            assert_eq!(e["opened_at"].as_str(), mp.to_str(), "{e}");
            assert_eq!((&e["opened_writable"], &e["mounted_at"], &e["read_only"], e["label"].as_str()), (&Value::Bool(write), &Value::Null, &Value::Null, Some(label)));
            d.refused(&["open", &d.dev], "busy");
            d.refused(&["admin", "health", &d.dev], "busy");
            if write {
                fs::write(mp.join("note.txt"), "hello").unwrap();
            }
            // In use: nothing is forced, and the volume stays open.
            let inside = File::open(if write { mp.join("note.txt") } else { mp.clone() }).unwrap();
            d.refused(&["admin", "eject", &d.dev], "busy");
            assert_eq!(d.listed()["opened_at"].as_str(), mp.to_str());
            drop(inside);

            // As the app does it: the serial number is read and compared while the drive is open.
            let s = d.serial();
            let x = d.admin(&["eject", &d.dev, "--expect-serial", &s]);
            assert_eq!(x, serde_json::json!({"action": "eject", "device": d.dev, "safe_to_unplug": true}));
            assert_eq!(d.whole(), None, "the disk is still attached");
            let mut d = d;
            d.dev = d.attach_again(&[]);
            assert_eq!(d.listed()["opened_at"], Value::Null);
            let h = d.admin(&["health", &d.dev]);
            assert_eq!(h["state"], "ok", "{h}");
            if write {
                assert!(d.ok(&["ls", &d.dev, "/"])["entries"].to_string().contains("note.txt"));
            }
        }
    }

    /// A mount started by the drive's name must be as visible as one started by its device:
    /// an eject that cannot see it says "safe to unplug" while the drive is still open.
    #[test]
    fn a_mount_started_by_name_is_seen_and_closed_by_the_eject() {
        let label = format!("BYNAME {}", std::process::id());
        let d = Disk::new("byname", &label, false);
        let mp = d.dir.join("NTFS").join("named");
        fs::create_dir_all(&mp).unwrap();
        let said = d.dir.join("said");
        let mut c = Command::new(env!("CARGO_BIN_EXE_ntfs-ai"))
            .args(["mount", &label.to_lowercase(), mp.to_str().unwrap()])
            .env("HOME", &d.dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&said).unwrap())
            .spawn()
            .unwrap();
        let mounted = || run("/sbin/mount", &[]).1.contains(&format!(" on {} (", mp.display()));
        d.until("the named mount", || {
            assert!(c.try_wait().unwrap().is_none(), "the mount ended: {}", fs::read_to_string(&said).unwrap());
            mounted()
        });
        let seen = d.listed()["opened_at"].clone();
        let x = d.cli(&["admin", "eject", &d.dev]);
        let left = mounted();
        let _ = c.kill();
        let _ = c.wait();
        assert_eq!(seen, mp.to_str().unwrap(), "the mount is invisible to drives");
        assert_eq!(x["entries"][0]["safe_to_unplug"], true, "{x}");
        assert!(!left, "eject said safe to unplug with the volume still mounted");
    }

    /// A link to a device is that device: it must not slip past the protected, mounted and
    /// serial checks as if it were an image file.
    #[test]
    fn a_link_to_a_device_does_not_skip_the_device_checks() {
        let d = Disk::new("link", "LINKED", false);
        let before = d.bytes();
        let link = d.dir.join("old-pc");
        std::os::unix::fs::symlink(&d.dev, &link).unwrap();
        d.refused(&["mkdir", link.to_str().unwrap(), "/X"], "invalid_args");
        assert!(d.bytes() == before, "wrote to a device through a link");
    }

    #[test]
    fn a_crash_clears_opened_at() {
        let d = Disk::new("crash", "CRASHED", false);
        d.ok(&["open", &d.dev]);
        assert!(d.listed()["opened_at"].is_string());
        let ps = run("/bin/ps", &["-axww", "-o", "pid=,uid=,command="]).1;
        let p = ps.lines().filter_map(parse_ps_line).find(|p| p.dev == d.dev && p.mount.as_deref().is_some_and(|m| m.starts_with(d.dir.to_str().unwrap()))).unwrap();
        run("/bin/kill", &["-9", &p.pid.to_string()]);
        d.until("opened_at back to null", || d.listed()["opened_at"].is_null());
    }

    /// macOS keeps the partition in /dev while it is held open, so that alone does not say it is still plugged in.
    #[test]
    fn a_drive_pulled_while_open_is_let_go() {
        let d = Disk::new("pulled", "PULLED", false);
        d.ok(&["open", &d.dev, "--write"]);
        let at = PathBuf::from(d.listed()["opened_at"].as_str().unwrap());
        fs::write(at.join("saved.txt"), "saved").unwrap();
        File::open(at.join("saved.txt")).unwrap().sync_all().unwrap();
        let mounted = || run("/sbin/mount", &[]).1.contains(&format!(" on {} ", at.display()));
        assert!(mounted());
        // A detach waits until nobody holds the disk. Ending the program behind this image takes it away at once.
        let all = run("/usr/bin/hdiutil", &["info"]).1;
        let about = all.split("image-path").find(|a| a.contains(d.dir.join("disk.img").to_str().unwrap())).unwrap();
        let pid = about.lines().find_map(|l| l.strip_prefix("process ID")).unwrap().trim_matches([' ', ':', '\t']);
        assert!(run("/bin/ps", &["-o", "command=", "-p", pid]).1.contains("diskimages"), "{about}");
        run("/bin/kill", &["-9", pid]);
        d.until("the mount of a pulled drive to go", || !mounted());
        d.until("its process to end", || !run("/bin/ps", &["-axww", "-o", "command="]).1.contains(&format!("mount {}", d.dev)));
        let said: String = fs::read_dir(d.dir.join("Library/Logs")).unwrap().flatten().filter_map(|f| fs::read_to_string(f.path()).ok()).collect();
        assert!(said.contains("went away") && said.contains("not finished cleanly") && !said.contains("safe to unplug"), "{said}");
    }

    /// Some Macs run a guard that refuses mounts it has not approved. Name its approve command
    /// in NTFS_AI_TEST_APPROVE ("<program> approve"); it gets the disk's name, before each mount.
    fn approve_mount(dev: &str) {
        if let Ok(cmd) = std::env::var("NTFS_AI_TEST_APPROVE") {
            let o = Command::new("/bin/sh").args(["-c", &format!("{cmd} \"$0\""), dev.trim_start_matches("/dev/")]).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }
    }

    /// macOS locks everyone out of a volume it has mounted, and it mounts every healthy NTFS
    /// drive: each step must get past that, and put the mount back.
    #[test]
    fn works_on_a_drive_macos_has_mounted() {
        let d = Disk::new("putback", "PUTBACK", false);
        let s = d.serial();
        approve_mount(&d.dev);
        let (mounted, said) = run("/usr/sbin/diskutil", &["mount", "readOnly", &d.dev]);
        if !mounted {
            eprintln!("NOT TESTED: macOS would not mount the test image: {said}");
            return;
        }
        let was = d.listed()["mounted_at"].clone();
        assert!(was.is_string());
        assert!(File::open(&d.dev).is_err(), "macOS no longer locks a mounted volume; this test proves nothing");

        // A protected drive is refused by serial alone, with macOS's mount left as it was.
        let list = d.dir.join(".config/ntfs-ai/protected-volumes");
        fs::create_dir_all(list.parent().unwrap()).unwrap();
        fs::write(&list, format!("serial:{s}\n")).unwrap();
        d.refused(&["open", &d.dev], "protected");
        d.refused(&["admin", "health", &d.dev], "protected");
        assert_eq!(d.listed()["mounted_at"], was);
        fs::remove_file(&list).unwrap();

        approve_mount(&d.dev);
        assert_eq!(d.admin(&["health", &d.dev])["state"], "ok");
        assert_eq!(d.listed()["mounted_at"], was);
        // A refused step puts it back too.
        approve_mount(&d.dev);
        d.refused(&["admin", "repair", &d.dev, "--expect-serial", &s], "unsupported_state");
        assert_eq!(d.listed()["mounted_at"], was);

        d.ok(&["open", &d.dev]);
        assert!(d.listed()["opened_at"].is_string());
        d.admin(&["eject", &d.dev]);
    }

    #[test]
    fn opens_a_nameless_drive_macos_has_mounted() {
        let d = Disk::new("nameless", "", false);
        approve_mount(&d.dev);
        let (mounted, said) = run("/usr/sbin/diskutil", &["mount", "readOnly", &d.dev]);
        if !mounted {
            eprintln!("NOT TESTED: macOS would not mount the test image: {said}");
            return;
        }
        d.ok(&["open", &d.dev]);
        d.admin(&["eject", &d.dev]);
    }
}
