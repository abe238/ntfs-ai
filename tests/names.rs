//! Tests for using a drive's name in place of its /dev path. The matching rules run on made-up
//! lists, so two drives with one name need no hardware. The macOS tests attach small images
//! with `hdiutil attach -nomount`, act only on the device hdiutil printed for them, and detach
//! it when they end. No test runs `open` on a real device: it would ask for a password.

#[path = "../src/names_resolve.rs"]
mod names_resolve;
#[path = "../src/ux.rs"]
#[allow(dead_code)]
mod ux;

use names_resolve::{may_be_name, pick, volume_index, Named};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let p = std::env::temp_dir().join(format!("ntfs-ai-names-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(p.join("home")).unwrap();
        Scratch(p)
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

/// Run ntfs-ai in the scratch folder, with a home of its own.
fn run(s: &Scratch, args: &[&str]) -> Run {
    let o = Command::new(env!("CARGO_BIN_EXE_ntfs-ai"))
        .args(args)
        .current_dir(&s.0)
        .env("HOME", s.0.join("home"))
        .env("NTFS_AI_NO_PROMPT", "1")
        .env_remove("SUDO_USER")
        .output()
        .unwrap();
    Run { ok: o.status.success(), stdout: String::from_utf8_lossy(&o.stdout).into(), stderr: String::from_utf8_lossy(&o.stderr).into() }
}

fn ok(s: &Scratch, args: &[&str]) -> String {
    let r = run(s, args);
    assert!(r.ok, "{args:?}: {}", r.stderr);
    r.stdout
}

/// The `--json` code and message of a command that must fail.
fn refused(s: &Scratch, args: &[&str]) -> (String, String) {
    let r = run(s, &[&["--json"], args].concat());
    assert!(!r.ok, "{args:?} should fail");
    let v: serde_json::Value = serde_json::from_str(&r.stdout).unwrap();
    (v["code"].as_str().unwrap().into(), v["message"].as_str().unwrap().into())
}

fn words(line: &str) -> Vec<String> {
    line.split(' ').map(String::from).collect()
}

fn drive(device: &str, label: &str) -> Named {
    Named { device: device.into(), label: label.into(), size_text: "1.0 GB".into() }
}

#[test]
fn the_volume_is_found_in_every_command() {
    for (line, want) in [
        ("info V", Some(1)),
        ("put V x /x", Some(1)),
        ("ln V -s /t /n", Some(1)),
        ("stream get V /p n x", Some(2)),
        ("stream V put /p n x", Some(1)),
        ("stream V rm /p n", Some(1)),
        ("stream get V", None),
        ("stream put", None),
        ("stream frob V", None),
        ("open V", Some(1)),
        ("open disk4s1", None),
        ("open rdisk4s1", None),
        ("open --root-helper V", None),
        ("format V", None),
        ("drives", None),
        ("autostart install", None),
        ("admin health V", None),
        ("demo V", None),
        ("frob V", None),
        ("info", None),
    ] {
        assert_eq!(volume_index(&words(line)), want, "{line}");
    }
}

/// A new command that takes a volume must be added to `volume_index` too.
#[test]
fn every_documented_volume_command_takes_a_name() {
    let s = Scratch::new("help");
    let doc: serde_json::Value = serde_json::from_str(&ok(&s, &["help", "--json"])).unwrap();
    let mut seen = 0;
    for e in doc["entries"].as_array().unwrap() {
        let (name, args) = (e["name"].as_str().unwrap(), e["args"].as_str().unwrap());
        if name != "stream" && args.starts_with("<volume>") {
            assert_eq!(volume_index(&words(&format!("{name} V"))), Some(1), "{name}");
            seen += 1;
        }
    }
    assert!(seen > 18, "only {seen} commands checked");
}

#[test]
fn what_counts_as_a_name() {
    let s = Scratch::new("maybe");
    let file = s.0.join("f");
    fs::write(&file, "").unwrap();
    std::os::unix::fs::symlink("/no/such/target", s.0.join("dangling")).unwrap();
    for path in ["/dev/disk99s1", "/no/such", "", "  ", "-s", "--root-helper", "Cargo.toml", "src"] {
        assert!(!may_be_name(path), "{path:?}");
    }
    assert!(!may_be_name(s.0.join("dangling").to_str().unwrap()));
    assert!(may_be_name("OLD PC") && may_be_name("no-such.img"));
}

#[test]
fn one_match_in_any_case_and_never_a_guess() {
    let drives = [drive("/dev/disk4s1", "OLD PC"), drive("/dev/disk5s1", "Mam\u{e1}"), drive("/dev/disk6s1", ""), drive("/dev/disk7s1", "Twin"), drive("/dev/disk8s1", "TWIN")];
    let dev = |n: &str| pick(n, &drives, &[], false).map(|d| d.device.as_str());
    assert_eq!(dev("old pc"), Ok("/dev/disk4s1"));
    assert_eq!(dev("MAMA\u{301}"), Ok("/dev/disk5s1"), "accents composed or not");
    for not in ["OLD", "OLD PC ", "OLD PC 2", "", "Mama"] {
        assert_eq!(dev(not).unwrap_err().0, "not_found", "{not:?}");
    }
    // Two with one name: refused even when one matches the case exactly.
    let (code, msg) = dev("Twin").unwrap_err();
    assert_eq!(code, "ambiguous_name");
    assert!(msg.contains("/dev/disk7s1 (1.0 GB), /dev/disk8s1 (1.0 GB)") && !msg.contains("disk4s1"), "{msg}");
    let plain: Box<dyn std::error::Error> = msg.into();
    assert_eq!(ux::error_code(plain.as_ref()), "ambiguous_name");
    // Not found: what is attached, and what could not be read.
    let (_, msg) = dev("nope").unwrap_err();
    assert!(msg.contains("\"OLD PC\" (/dev/disk4s1, 1.0 GB)") && msg.contains("/dev/disk6s1 (no name)") && !msg.contains("sudo"), "{msg}");
    let (_, msg) = pick("nope", &drives, &["/dev/disk6s1".into()], false).unwrap_err();
    assert!(msg.ends_with("Could not read the name of /dev/disk6s1; try again with sudo"), "{msg}");
    assert!(!pick("nope", &drives, &["/dev/disk6s1".into()], true).unwrap_err().1.contains("sudo"));
    // A label that reads as another drive's device is never used.
    let odd = [drive("/dev/disk9s1", "disk4s1")];
    assert!(pick("disk4s1", &odd, &[], false).unwrap_err().1.contains("write /dev/disk4s1"));
}

#[test]
fn files_win_over_names_and_a_missing_file_is_not_found() {
    let s = Scratch::new("files");
    ok(&s, &["demo", "LOCAL FILE"]);
    let r = run(&s, &["info", "LOCAL FILE"]);
    assert!(r.ok && r.stdout.starts_with("label \"DEMO\"") && r.stderr.is_empty(), "{} {}", r.stdout, r.stderr);
    for args in [&["info", "no-such-drive"][..], &["rm", "no-such-drive", "/x"], &["stream", "get", "no-such-drive", "/x", "n", "out"], &["stream", "rm", "no-such-drive", "/x", "n"]] {
        let (code, msg) = refused(&s, args);
        assert!(code == "not_found" && msg.starts_with("no-such-drive: no such file"), "{args:?}: {code}");
    }
    assert!(Path::new(&s.0.join("LOCAL FILE")).exists());
}

#[cfg(target_os = "macos")]
mod attached {
    use super::*;

    const START: u64 = 2048 * 512;
    const SIZE: u64 = 16 << 20;

    /// An image attached without mounting; `dev` is its one partition. Detached on drop.
    struct Disk {
        whole: String,
        dev: String,
    }

    impl Drop for Disk {
        fn drop(&mut self) {
            let _ = Command::new("/usr/bin/hdiutil").args(["detach", "-force", &self.whole]).output();
        }
    }

    /// A 16 MB NTFS volume labeled `label` in an MBR partition, as on a USB stick: macOS lists
    /// a volume with no partition map without a content type, so it would not be found.
    fn attach(s: &Scratch, file: &str, label: &str) -> Disk {
        use std::os::unix::fs::FileExt;
        let vol = s.0.join(format!("{file}.vol"));
        fs::File::create(&vol).unwrap().set_len(SIZE).unwrap();
        let v = vol.to_str().unwrap();
        ok(s, &["format", v, "--label", label]);
        let src = s.0.join(format!("{file}.txt"));
        fs::write(&src, "main\n").unwrap();
        ok(s, &["put", v, src.to_str().unwrap(), "/a.txt"]);
        ok(s, &["stream", "put", v, "/a.txt", "note", src.to_str().unwrap()]);

        let img = s.0.join(file);
        let f = fs::File::create(&img).unwrap();
        f.set_len(START + SIZE + START).unwrap();
        let mut mbr = [0u8; 512];
        mbr[446..454].copy_from_slice(&[0, 0xfe, 0xff, 0xff, 7, 0xfe, 0xff, 0xff]);
        mbr[454..458].copy_from_slice(&2048u32.to_le_bytes());
        mbr[458..462].copy_from_slice(&((SIZE / 512) as u32).to_le_bytes());
        mbr[510..].copy_from_slice(&[0x55, 0xaa]);
        f.write_all_at(&mbr, 0).unwrap();
        f.write_all_at(&fs::read(&vol).unwrap(), START).unwrap();
        drop(f);
        let o = Command::new("/usr/bin/hdiutil").args(["attach", "-nomount", "-imagekey", "diskimage-class=CRawDiskImage"]).arg(&img).output().unwrap();
        let text = String::from_utf8_lossy(&o.stdout).into_owned();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let mut devs = text.lines().filter_map(|l| l.split_whitespace().next()).filter(|d| d.starts_with("/dev/disk"));
        let disk = Disk { whole: devs.next().unwrap().into(), dev: devs.next().unwrap_or_default().into() };
        assert_eq!(disk.dev, format!("{}s1", disk.whole), "{text}");
        disk
    }

    fn label(tag: &str) -> String {
        format!("NT {tag} {}", std::process::id())
    }

    fn serial(s: &Scratch, vol: &str) -> String {
        ok(s, &["info", vol]).lines().find_map(|l| l.strip_prefix("serial ").map(String::from)).unwrap()
    }

    #[test]
    fn reads_and_guarded_writes_by_name() {
        let s = Scratch::new("guards");
        let name = label("Guards");
        let d = attach(&s, "g.img", &name);
        let lower = name.to_lowercase();

        // Any case; one line says which device; stdout stays clean.
        let r = run(&s, &["info", &lower]);
        assert!(r.ok && r.stdout == ok(&s, &["info", &d.dev]), "{}", r.stderr);
        assert_eq!(r.stderr.trim_end().lines().next(), Some(format!("\"{name}\" is {}", d.dev).as_str()));
        let v: serde_json::Value = serde_json::from_str(&ok(&s, &["--json", "ls", &lower])).unwrap();
        assert_eq!(v["messages"][0], format!("\"{name}\" is {}", d.dev));
        assert!(v["entries"].to_string().contains("a.txt"));

        // `stream get`, where the volume is the second word.
        ok(&s, &["stream", "get", &lower, "/a.txt", "note", "out.txt"]);
        assert_eq!(fs::read_to_string(s.0.join("out.txt")).unwrap(), "main\n");

        // Every write guard sees the device: --allow-device, the serial, its value.
        let ser = serial(&s, &d.dev);
        let (code, msg) = refused(&s, &["mkdir", &lower, "/new"]);
        assert!(code != "not_found" && msg.contains("--allow-device"), "{msg}");
        assert!(refused(&s, &["--allow-device", "mkdir", &lower, "/new"]).1.contains("needs --expect-serial"));
        assert_eq!(refused(&s, &["--allow-device", "--expect-serial", "0000000000000001", "mkdir", &lower, "/new"]).0, "serial_mismatch");
        assert_eq!(refused(&s, &["--allow-device", "--expect-serial", "0000000000000001", "stream", "rm", &lower, "/a.txt", "note"]).0, "serial_mismatch");
        assert!(!ok(&s, &["ls", &d.dev]).contains("new"));

        // format takes no name, whatever else it is given.
        for args in [vec!["format", &name, "--force"], vec!["--allow-device", "format", &name, "--erase", &name], vec!["--allow-device", "format", &name, "--erase", &d.dev]] {
            assert!(!run(&s, &args).ok, "{args:?}");
        }
        assert_eq!(serial(&s, &d.dev), ser, "the volume is the same one");

        // With the right serial the write lands on this drive.
        let write = ["--allow-device", "--expect-serial", ser.as_str()];
        ok(&s, &[&write[..], &["mkdir", &lower, "/new"]].concat());
        ok(&s, &[&write[..], &["stream", "rm", &lower, "/a.txt", "note"]].concat());
        assert!(ok(&s, &["ls", &d.dev]).contains("new"));

        // A protected drive stays protected by name.
        let conf = s.0.join("home/.config/ntfs-ai");
        fs::create_dir_all(&conf).unwrap();
        fs::write(conf.join("protected-volumes"), format!("serial:{ser}\n")).unwrap();
        assert_eq!(refused(&s, &[&write[..], &["mkdir", &lower, "/two"]].concat()).0, "protected");

        // A local file with the drive's name is used, not the drive.
        fs::write(s.0.join(&name), "not a volume").unwrap();
        let r = run(&s, &["info", &name]);
        assert!(!r.ok && !r.stderr.contains(&d.dev), "{}", r.stderr);
    }

    /// diskutil keeps the label it saw when the drive was attached. The new name must work and
    /// the old one must not.
    #[test]
    fn a_relabeled_drive_goes_by_its_new_name() {
        let s = Scratch::new("relabel");
        let (old, new) = (label("Before"), label("After"));
        let d = attach(&s, "r.img", &old);
        let ser = serial(&s, &old);
        ok(&s, &["--allow-device", "--expect-serial", &ser, "label", &old, &new]);
        assert_eq!(serial(&s, &new), ser);
        assert_eq!(refused(&s, &["info", &old]).0, "not_found");
        drop(d);
        assert_eq!(refused(&s, &["info", &new]).0, "not_found", "detached");
    }

    #[test]
    fn two_drives_with_one_name_are_refused() {
        let s = Scratch::new("twins");
        let name = label("Twin");
        let (a, b) = (attach(&s, "a.img", &name), attach(&s, "b.img", &name.to_uppercase()));
        let ser = serial(&s, &a.dev);
        for args in [vec!["info", &name], vec!["--allow-device", "--expect-serial", &ser, "rm", &name, "/a.txt"]] {
            let (code, msg) = refused(&s, &args);
            assert!(code == "ambiguous_name" && msg.contains(&a.dev) && msg.contains(&b.dev), "{code}");
        }
        for d in [&a, &b] {
            assert!(ok(&s, &["ls", &d.dev]).contains("a.txt"));
        }
    }
}
