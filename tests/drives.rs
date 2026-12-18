//! Tests for drive detection and the open/autostart text builders. They parse captured
//! (synthetic) diskutil and lsblk output and never run diskutil, osascript or launchctl;
//! the one binary test writes only into a temp directory.

#[path = "../src/drives_parse.rs"]
mod parse;
use parse::*;
use std::path::Path;

fn fixture(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)).unwrap()
}

#[test]
fn disk_list_finds_ntfs_content_only() {
    let list = parse_disk_list(&parse_plist(&fixture("diskutil-list.plist")).unwrap());
    let ids: Vec<_> = list.iter().map(|p| p.device.as_str()).collect();
    assert_eq!(ids, ["/dev/disk4s1", "/dev/disk6s1", "/dev/disk7s1"]); // APFS skipped
    assert_eq!(list[0].label.as_deref(), Some("Test & Backup")); // entity decoded
    assert_eq!(list[0].mount_point.as_deref(), Some("/Volumes/Test & Backup"));
    assert_eq!(list[0].size, 2000396746752);
    assert_eq!(list[1].mount_point, None);
}

#[test]
fn classify_separates_ntfs_unmounted_and_exfat() {
    let list = parse_disk_list(&parse_plist(&fixture("diskutil-list.plist")).unwrap());
    let info = |f: &str| parse_disk_info(&parse_plist(&fixture(f)).unwrap());
    let ntfs = info("diskutil-info-ntfs.plist");
    assert_eq!(ntfs.fs_type.as_deref(), Some("ntfs"));
    assert_eq!(ntfs.writable, Some(false));
    assert_eq!(ntfs.uuid.as_deref(), Some("11111111-2222-3333-4444-555555555555"));
    assert_eq!(classify(&list[0], &ntfs), Some(FsVerdict::Ntfs));
    let unmounted = info("diskutil-info-unmounted.plist");
    assert_eq!(unmounted.volume_name, None);
    assert_eq!(classify(&list[1], &unmounted), Some(FsVerdict::Unverified));
    // exFAT shares the Windows_NTFS partition type: the filesystem type must exclude it
    assert_eq!(classify(&list[2], &info("diskutil-info-exfat.plist")), None);
}

#[test]
fn lsblk_keeps_nested_ntfs_partitions() {
    let parts = parse_lsblk(&fixture("lsblk.json")).unwrap();
    let ids: Vec<_> = parts.iter().map(|p| p.device.as_str()).collect();
    assert_eq!(ids, ["/dev/sda1", "/dev/sdb1"]);
    assert_eq!(parts[0].label.as_deref(), Some("Data \"Old\""));
    assert_eq!(parts[0].mount_point.as_deref(), Some("/mnt/data"));
    assert_eq!(parts[1].label, None);
    assert!(parse_lsblk("{\"x\":1}").is_err());
    assert!(parse_lsblk("{\"blockdevices\": [").is_err());
}

#[test]
fn device_names_are_validated_and_normalized() {
    for ok in ["/dev/disk4s1", "/dev/disk12s10"] {
        assert!(valid_partition(ok), "{ok}");
    }
    for bad in ["/dev/disk4", "/dev/rdisk4s1", "/dev/disk4s1; rm -rf /", "/dev/disk4s", "disk4s1", "/dev/diskXs1", "/dev/disk4s1 ", "/dev/disk4s1\n"] {
        assert!(!valid_partition(bad), "{bad:?}");
    }
    assert_eq!(normalize_partition("disk4s1"), "/dev/disk4s1");
    assert_eq!(normalize_partition("/dev/rdisk4s1"), "/dev/disk4s1");
}

#[test]
fn osascript_text_survives_hostile_paths_and_labels() {
    let exe = "/Users/o'brien/My \"Tools\"/ntfs-ai";
    let cmd = helper_command(&HelperArgs { exe, dev: "/dev/disk4s1", user: "o.brien", uid: 501, gid: 20, home: "/Users/o'brien", write: true }, Some("1A2B3C4D5E6F7081")).unwrap();
    assert_eq!(
        cmd,
        "'/Users/o'\\''brien/My \"Tools\"/ntfs-ai' open --root-helper '/dev/disk4s1' --user 'o.brien' --uid 501 --gid 20 --home '/Users/o'\\''brien' --write --serial 1A2B3C4D5E6F7081"
    );
    let script = admin_osascript(&cmd, "ntfs-ai needs your password to open the Windows drive \"A\\B\" in Finder.");
    assert!(script.starts_with(r#"do shell script "'/Users/o'\\''brien/My"#), "{script}");
    assert!(script.contains("My \\\"Tools\\\""));
    assert!(script.contains("with prompt \"ntfs-ai needs your password to open the Windows drive \\\"A\\\\B\\\" in Finder.\" with administrator privileges"));
    // refuses anything that is not a plain partition or user name
    let mk = |dev: &str, user: &str| helper_command(&HelperArgs { exe, dev, user, uid: 1, gid: 1, home: "/", write: false }, None);
    assert!(helper_command(&HelperArgs { exe, dev: "/dev/disk4s1", user: "u", uid: 1, gid: 1, home: "/", write: false }, Some("1; id")).is_err());
    assert!(mk("/dev/disk4s1", "u").unwrap().ends_with("--home '/'"));
    assert!(mk("/dev/disk4s1; reboot", "u").is_err());
    assert!(mk("/dev/disk4s1", "u; reboot").is_err());
    assert_eq!(sh_quote("a b"), "'a b'");
    assert_eq!(applescript_str("a\nb"), "\"a b\"");
}

#[test]
fn helper_output_and_mount_folder_names() {
    assert_eq!(parse_helper_output("noise\nMOUNTED /Volumes/Test & Backup\n").as_deref(), Some("/Volumes/Test & Backup"));
    assert_eq!(parse_helper_output("nothing here"), None);
    assert_eq!(volume_dir_name("a/b"), "ab");
    assert_eq!(volume_dir_name("  "), "NTFS");
}

#[test]
fn a_mount_point_that_ends_like_a_flag_is_kept_whole() {
    let mount = |rest: &str| parse_ps_line(&format!("77 501 /usr/local/bin/ntfs-ai mount /dev/disk4s1{rest}")).unwrap().mount.unwrap();
    assert_eq!(mount(" /Volumes/OLD PC --write"), "/Volumes/OLD PC");
    assert_eq!(mount(" /Volumes/OLD PC --write --json"), "/Volumes/OLD PC");
    assert_eq!(mount(" /Volumes/a--write --json"), "/Volumes/a--write");
    assert_eq!(mount(" --write"), "");
    assert_eq!(mount(""), "");
}

#[test]
fn only_mounts_of_our_own_are_ours() {
    let hex = "0123456789abcdef";
    for ours in [
        "localhost:/".to_string(), // before the socket
        format!("</private/var/run/ntfs-ai-mount.{hex}/nfs>:/"),
        format!("</private/var/folders/ab/cdefgh0000gn/C/ntfs-ai-mount.{hex}/nfs>:/"),
    ] {
        assert!(is_our_mount(&ours), "{ours}");
    }
    for other in [
        "".to_string(),
        "<>:/".into(),
        "</tmp/s>:/".into(),
        "server:/".into(),
        "localhost:/x".into(),
        format!("/private/var/run/ntfs-ai-mount.{hex}/nfs"),
        format!("</private/var/run/ntfs-ai-mount.{hex}/nfs>:/x"),
        format!("</private/var/run/ntfs-ai-mount.{hex}/other>:/"),
        format!("</private/var/run/ntfs-ai-mount.{hex}0/nfs>:/"),
        format!("</private/var/run/ntfs-ai-mount.{}/nfs>:/", hex.to_uppercase()),
        format!("</private/var/run/x/ntfs-ai-mount.{hex}/nfs>:/"),
        format!("</private/tmp/ntfs-ai-mount.{hex}/nfs>:/"),
        format!("</private/var/folders/ab/cdefgh0000gn/T/ntfs-ai-mount.{hex}/nfs>:/"),
        format!("</private/var/folders/ab/../../x/C/ntfs-ai-mount.{hex}/nfs>:/"),
    ] {
        assert!(!is_our_mount(&other), "{other}");
    }
}

#[test]
fn launch_agent_plist_content() {
    let text = launch_agent_plist("/Users/a&b/ntfs-ai", "/Users/a&b/Library/Logs/ntfs-ai-autostart.log");
    let p = parse_plist(&text).unwrap();
    assert_eq!(p.str("Label").as_deref(), Some("com.ntfs-ai.autostart"));
    assert_eq!(p.bool("StartOnMount"), Some(true));
    assert_eq!(p.bool("RunAtLoad"), Some(false));
    assert_eq!(p.bool("KeepAlive"), None); // no resident process
    let args: Vec<_> = p.array("ProgramArguments").iter().map(|a| if let Pv::Str(s) = a { s.as_str() } else { "" }).collect();
    assert_eq!(args, ["/Users/a&b/ntfs-ai", "autostart", "run"]);
}

#[test]
fn notification_and_state_helpers() {
    assert_eq!(
        notification_script("ntfs-ai", "X \"y\": run `ntfs-ai open /dev/disk4s1`"),
        "display notification \"X \\\"y\\\": run `ntfs-ai open /dev/disk4s1`\" with title \"ntfs-ai\""
    );
    assert_eq!(parse_boottime("{ sec = 1765000000, usec = 123456 } Sat Dec  6 00:00:00 2025"), Some(1765000000));
    assert_eq!(parse_boottime("garbage"), None);
    let keys = vec!["k1".to_string(), "k 2".to_string()];
    let text = format_notified(100, &keys);
    assert_eq!(parse_notified(&text, 100), keys);
    assert!(parse_notified(&text, 101).is_empty()); // a new boot starts fresh
    assert!(parse_notified("", 100).is_empty());
}

#[test]
#[cfg(target_os = "macos")] // autostart is a LaunchAgent; Linux refuses the command
fn autostart_install_writes_only_to_the_override_dir() {
    use std::process::Command;
    let tmp = std::env::temp_dir().join(format!("ntfs-ai-drives-test-{}", std::process::id()));
    let agents = tmp.join("LaunchAgents");
    let ntfs_ai = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_ntfs-ai"))
            .args(args)
            .env("NTFSW_LAUNCHAGENTS_DIR", &agents)
            .env("HOME", &tmp)
            .output()
            .unwrap()
    };
    let st = String::from_utf8_lossy(&ntfs_ai(&["autostart", "status"]).stdout).into_owned();
    assert!(st.contains("not installed"), "{st}");
    let o = ntfs_ai(&["autostart", "install"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let plist = agents.join("com.ntfs-ai.autostart.plist");
    let p = parse_plist(&std::fs::read_to_string(&plist).unwrap()).unwrap();
    assert_eq!(p.bool("StartOnMount"), Some(true));
    let st = String::from_utf8_lossy(&ntfs_ai(&["autostart", "status"]).stdout).into_owned();
    assert!(st.contains("installed at") && st.contains("autostart run") && st.contains("not checked"), "{st}");
    assert!(ntfs_ai(&["autostart", "uninstall"]).status.success());
    assert!(!plist.exists());
    let _ = std::fs::remove_dir_all(&tmp);
}
