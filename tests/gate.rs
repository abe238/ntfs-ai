//! The checks before a write to a device, and `open`'s own arguments, run through the real binary.
//!
//! No device is used. `/dev/../<folder>/x.img` is an image file whose name starts with /dev/, so
//! ntfs-ai holds it to every rule for devices. Each test has its own temp folder as HOME, and the
//! protected list in it is the test's own.

use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Home {
        let p = std::env::temp_dir().canonicalize().unwrap().join(format!("ntfs-ai-gate-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Home(p)
    }
    fn run(&self, args: &[&str]) -> Value {
        self.run_after("", args)
    }
    /// As a step runs a command after it unmounted the volume: `seen` is "<serial> <uuid>".
    fn run_after(&self, seen: &str, args: &[&str]) -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_ntfs-ai"))
            .arg("--json")
            .args(args)
            .env("HOME", &self.0)
            .env("NTFS_AI_NO_PROMPT", "1")
            .env("NTFS_AI_SEEN_UUID", seen)
            .env_remove("SUDO_USER")
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {}", String::from_utf8_lossy(&out.stderr)))
    }
    fn ok(&self, args: &[&str]) -> Value {
        let v = self.run(args);
        assert_eq!(v["ok"], true, "{args:?}: {v}");
        v
    }
    fn refused(&self, args: &[&str], code: &str) -> Value {
        let v = self.run(args);
        assert!(v["ok"] == false && v["code"] == code, "{args:?} should be refused as {code}: {v}");
        v
    }
    /// A new 16 MB volume: its name as a device, and its serial number.
    fn volume(&self, name: &str) -> (String, String) {
        let img = self.0.join(name);
        std::fs::File::create(&img).unwrap().set_len(16 << 20).unwrap();
        self.ok(&["format", img.to_str().unwrap(), "--label", "OLD PC"]);
        let info = self.ok(&["info", img.to_str().unwrap()]);
        let serial = info["messages"].as_array().unwrap().iter().find_map(|m| m.as_str().unwrap().strip_prefix("serial ").map(String::from)).unwrap();
        (format!("/dev/..{}", img.display()), serial)
    }
    fn protect(&self, list: &str) {
        let dir = self.0.join(".config/ntfs-ai");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("protected-volumes"), list).unwrap();
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_uuid_entry_that_cannot_be_compared_stops_writes_only() {
    let h = Home::new("uuid");
    let (dev, serial) = h.volume("a.img");
    let mkdir = |name: &str| h.run(&["--allow-device", "--expect-serial", &serial, "mkdir", &dev, name]);

    // Entries that can be compared work as they always did.
    h.protect("# mine\nlabel:Someone else\nserial:0000000000000001\n");
    assert_eq!(mkdir("/A")["ok"], true);
    for list in ["label:old pc\n".to_string(), format!("serial:{}\n", serial.to_lowercase())] {
        h.protect(&list);
        let v = mkdir("/B");
        assert!(v["code"] == "protected" && v.get("fix").is_none() && v["message"].as_str().unwrap().ends_with("; refusing to write"), "{v}");
    }

    h.protect("0F0F0F0F-0000-4000-8000-000000000001\n");
    for v in [mkdir("/C"), h.run(&["--dry-run", "mkdir", &dev, "/C"])] {
        assert_eq!(v["code"], "protected", "a UUID entry was skipped in silence: {v}");
        assert!(v["fix"].as_str().unwrap().contains("serial:") && !v["message"].as_str().unwrap().contains("To fix"), "{v}");
    }
    // The step that unmounted the volume saw its UUID, and passes it on with the serial number.
    for (seen, code) in [("2", Value::Null), ("1", "protected".into())] {
        let v = h.run_after(&format!("{serial} 0F0F0F0F-0000-4000-8000-00000000000{seen}"), &["--dry-run", "mkdir", &dev, "/C"]);
        assert_eq!(v["code"], code, "{v}");
        assert!(v.get("fix").is_none(), "{v}");
    }
    let none = h.run_after(&serial, &["--dry-run", "mkdir", &dev, "/C"]);
    assert_eq!(none["code"], "protected", "no UUID was taken for another UUID: {none}");
    let other = h.run_after("1A2B3C4D5E6F7081 0F0F0F0F-0000-4000-8000-000000000002", &["--dry-run", "mkdir", &dev, "/C"]);
    assert_eq!(other["code"], "protected", "another volume's UUID was believed: {other}");
    h.refused(&["--allow-device", "format", &dev, "--erase", &dev], "protected");
    // Reading, and images, are never held up.
    assert_eq!(h.ok(&["ls", &dev])["entries"].as_array().unwrap().len(), 1, "something was written");
    h.ok(&["mkdir", dev.strip_prefix("/dev/..").unwrap(), "/D"]);
    // A drive that is listed for certain says so, whatever else the list holds.
    h.protect("0F0F0F0F-0000-4000-8000-000000000001\nlabel:OLD PC\n");
    assert!(mkdir("/E").get("fix").is_none());
}

/// The image stands in for a partition only as far as its name, so `open` never gets past it.
#[cfg(target_os = "macos")]
#[test]
fn open_takes_the_serial_and_never_ignores_a_dry_run() {
    let h = Home::new("open");
    let img = h.0.join("x.img");
    std::fs::write(&img, "x").unwrap();
    let img = img.to_str().unwrap();
    let v = h.refused(&["open", img, "--write", "--dry-run"], "invalid_args");
    assert!(v["message"].as_str().unwrap().contains("nothing was opened"), "{v}");
    h.refused(&["open", img, "--write", "--expect-serial", "12"], "invalid_args");
    h.refused(&["open", img, "--expect-serial", "'; rm -rf /; echo '"], "invalid_args");
    // A serial of the right shape is fine: then it is the file that is not a partition.
    let v = h.refused(&["open", img, "--write", "--expect-serial", "1A2B3C4D5E6F7081"], "other");
    assert!(v["message"].as_str().unwrap().contains("is not a partition"), "{v}");
}
