//! End-to-end tests for label, attrib, touch, ln, stream and format.
//!
//! Each test formats a fresh image with mkntfs (or with `ntfs-ai format`), runs
//! the real `ntfs-ai` binary against it, then checks the change two ways:
//! ntfs-3g's `ntfsfix -n` must pass (it also fails on a dirty flag left set),
//! and the independent `ntfs` crate (no code shared with the engine or
//! libntfs-3g) must read the change back from disk.
//!
//! Needs the reference tools: run scripts/build-ntfsprogs.sh first.
//! All images live in a fresh temp directory and are deleted afterwards.

use ntfs::indexes::NtfsFileNameIndex;
use ntfs::{Ntfs, NtfsAttributeType, NtfsFile, NtfsReadSeek};
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::Command;

fn tools() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/ntfsprogs");
    assert!(
        p.join("mkntfs").exists() && p.join("ntfsfix").exists(),
        "reference tools missing: run scripts/build-ntfsprogs.sh"
    );
    p
}

/// A test's private temp folder, deleted when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let p = std::env::temp_dir().join(format!("ntfs-ai-xw-{}-{}", name, std::process::id()));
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

/// A sparse 64 MB image formatted by mkntfs, label TESTVOL.
fn make_image(s: &Scratch) -> PathBuf {
    let img = s.path("vol.img");
    File::create(&img).unwrap().set_len(64 << 20).unwrap();
    let out = Command::new(tools().join("mkntfs"))
        .args(["-F", "-Q", "-c", "4096", "-L", "TESTVOL"])
        .arg(&img)
        .output()
        .unwrap();
    assert!(out.status.success(), "mkntfs failed: {}", String::from_utf8_lossy(&out.stderr));
    img
}

struct Run {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn ntfs_ai(args: &[&str]) -> Run {
    let out = Command::new(env!("CARGO_BIN_EXE_ntfs-ai")).args(args).output().unwrap();
    Run {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn ok(args: &[&str]) -> String {
    let r = ntfs_ai(args);
    assert!(r.ok, "ntfs-ai {:?} failed: {}", args, r.stderr);
    r.stdout
}

/// Run with --json: one JSON object on stdout saying ok, naming the command.
fn ok_json(args: &[&str]) -> String {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    let out = ok(&all);
    assert!(
        out.starts_with(&format!("{{\"ok\":true,\"command\":\"{}\"", args[0])) && out.trim_end().ends_with('}') && out.lines().count() == 1,
        "ntfs-ai {all:?}: not one JSON object: {out}"
    );
    out
}

fn fails(args: &[&str], expect: &str) {
    let r = ntfs_ai(args);
    assert!(!r.ok, "ntfs-ai {:?} should have failed", args);
    assert!(r.stderr.contains(expect), "ntfs-ai {:?}: wanted {:?} in {:?}", args, expect, r.stderr);
}

fn put(s: &Scratch, img: &Path, data: &[u8], target: &str) {
    let src = s.path("src.bin");
    let _ = fs::remove_file(&src);
    fs::write(&src, data).unwrap();
    ok(&["put", img.to_str().unwrap(), src.to_str().unwrap(), target]);
}

/// ntfs-3g's own checker, in no-change mode.
fn ntfsfix_clean(img: &Path) {
    let out = Command::new(tools().join("ntfsfix")).arg("-n").arg(img).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("processed successfully"),
        "ntfsfix -n reported a problem:\n{}{}",
        text,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// ntfsresize --info rebuilds the cluster allocation from every run list and
/// compares it with $Bitmap (read-only).
fn allocation_consistent(img: &Path) {
    let out = Command::new(tools().join("ntfsresize")).args(["--info", "--no-progress-bar"]).arg(img).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && !text.contains("accounting failed"),
        "cluster allocation check failed:\n{}{}",
        text,
        String::from_utf8_lossy(&out.stderr)
    );
}

type Fs = BufReader<File>;

fn open_independent(img: &Path) -> (Ntfs, Fs) {
    let mut fs = BufReader::new(File::open(img).unwrap());
    let mut ntfs = Ntfs::new(&mut fs).expect("independent parser: bad boot sector");
    ntfs.read_upcase_table(&mut fs).unwrap();
    (ntfs, fs)
}

/// The file at `path`, through the independent parser's index search.
fn find<'n>(ntfs: &'n Ntfs, fs: &mut Fs, path: &str) -> Option<NtfsFile<'n>> {
    let mut f = ntfs.root_directory(fs).unwrap();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        let index = f.directory_index(fs).unwrap();
        let mut finder = index.finder();
        let e = NtfsFileNameIndex::find(&mut finder, ntfs, fs, part)?.unwrap();
        f = e.to_file(ntfs, fs).unwrap();
    }
    Some(f)
}

fn read_value<T: Read + Seek>(fs: &mut T, attr: &ntfs::NtfsAttribute) -> Vec<u8> {
    let mut value = attr.value(fs).unwrap();
    let mut bytes = Vec::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = value.read(fs, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n]);
    }
    bytes
}

/// What the independent parser sees of one file.
struct Seen {
    record: u64,
    attributes: u32,
    modified: u64,
    created: u64,
    links: u16,
    /// The named stream asked for, if the file has it.
    stream: Option<Vec<u8>>,
    reparse: Option<Vec<u8>>,
}

fn seen(img: &Path, path: &str, stream: &str) -> Option<Seen> {
    let (ntfs, mut fs) = open_independent(img);
    let f = find(&ntfs, &mut fs, path)?;
    let info = f.info().unwrap();
    let stream = if stream.is_empty() {
        None
    } else {
        f.data(&mut fs, stream).map(|item| {
            let item = item.unwrap();
            let attr = item.to_attribute().unwrap();
            read_value(&mut fs, &attr)
        })
    };
    let mut reparse = None;
    let mut it = f.attributes();
    while let Some(item) = it.next(&mut fs) {
        let item = item.unwrap();
        let attr = item.to_attribute().unwrap();
        if attr.ty().unwrap() == NtfsAttributeType::ReparsePoint {
            reparse = Some(read_value(&mut fs, &attr));
        }
    }
    Some(Seen {
        record: f.file_record_number(),
        attributes: info.file_attributes().bits(),
        modified: info.modification_time().nt_timestamp(),
        created: info.creation_time().nt_timestamp(),
        links: f.hard_link_count(),
        stream,
        reparse,
    })
}

fn independent_label(img: &Path) -> String {
    let (ntfs, mut fs) = open_independent(img);
    match ntfs.volume_name(&mut fs) {
        Some(n) => n.unwrap().name().to_string_lossy(),
        None => String::new(),
    }
}

fn file_bytes(img: &Path, path: &str) -> Vec<u8> {
    let (ntfs, mut fs) = open_independent(img);
    let f = find(&ntfs, &mut fs, path).unwrap_or_else(|| panic!("{path} not found"));
    let item = f.data(&mut fs, "").unwrap().unwrap();
    read_value(&mut fs, &item.to_attribute().unwrap())
}

fn nt(unix: i64) -> u64 {
    (unix + 11_644_473_600) as u64 * 10_000_000
}

const HIDDEN: u32 = 0x2;
const READONLY: u32 = 0x1;
const SYSTEM: u32 = 0x4;

#[test]
fn label_sets_the_volume_name() {
    let s = Scratch::new("label");
    let img = make_image(&s);
    let v = img.to_str().unwrap();
    assert_eq!(independent_label(&img), "TESTVOL");

    // a dry run changes nothing
    assert!(ok(&["--dry-run", "label", v, "Nope"]).contains("would set the label"));
    assert_eq!(independent_label(&img), "TESTVOL");

    ok(&["label", v, "Backup Ü"]);
    assert_eq!(independent_label(&img), "Backup Ü");
    assert!(ok(&["info", v]).contains("label \"Backup Ü\""));
    ntfsfix_clean(&img);

    ok_json(&["label", v, "J"]);
    assert_eq!(independent_label(&img), "J");
    ntfsfix_clean(&img);

    fails(&["label", v, &"x".repeat(33)], "UTF-16 units");
    assert_eq!(independent_label(&img), "J");
    ntfsfix_clean(&img);
}

#[test]
fn attrib_sets_and_clears_flags() {
    let s = Scratch::new("attrib");
    let img = make_image(&s);
    let v = img.to_str().unwrap();
    put(&s, &img, b"hello", "/a.txt");
    let before = seen(&img, "/a.txt", "").unwrap().attributes;
    assert_eq!(before & (HIDDEN | READONLY | SYSTEM), 0);

    // no flags: print only
    assert!(ok(&["attrib", v, "/a.txt"]).contains("/a.txt: archive"));

    ok(&["attrib", v, "/a.txt", "+h", "+r", "+s"]);
    let a = seen(&img, "/a.txt", "").unwrap().attributes;
    assert_eq!(a & (HIDDEN | READONLY | SYSTEM), HIDDEN | READONLY | SYSTEM, "attributes {a:#x}");
    ntfsfix_clean(&img);

    let out = ok_json(&["attrib", v, "/a.txt", "-r", "-s"]);
    assert!(out.contains("hidden"), "{out}");
    let a = seen(&img, "/a.txt", "").unwrap().attributes;
    assert_eq!(a & (HIDDEN | READONLY | SYSTEM), HIDDEN, "attributes {a:#x}");
    ntfsfix_clean(&img);

    ok_json(&["attrib", v, "/a.txt"]);
    fails(&["attrib", v, "/a.txt", "+x"], "not one of");
    fails(&["attrib", v, "/a.txt", "+h", "-h"], "both set and cleared");
    fails(&["attrib", v, "/missing", "+h"], "No such file");
    ntfsfix_clean(&img);
}

#[test]
fn touch_sets_times_and_put_keeps_mtime() {
    let s = Scratch::new("touch");
    let img = make_image(&s);
    let v = img.to_str().unwrap();

    // put keeps the source's modification time (creation time is not kept)
    let src = s.path("old.txt");
    fs::write(&src, b"old").unwrap();
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_234_567_890);
    File::options().write(true).open(&src).unwrap().set_modified(old).unwrap();
    ok(&["put", v, src.to_str().unwrap(), "/old.txt"]);
    assert_eq!(seen(&img, "/old.txt", "").unwrap().modified, nt(1_234_567_890));

    ok(&["touch", v, "/old.txt", "--mtime", "1000000000", "--ctime-created", "900000000"]);
    let t = seen(&img, "/old.txt", "").unwrap();
    assert_eq!(t.modified, nt(1_000_000_000));
    assert_eq!(t.created, nt(900_000_000));
    ntfsfix_clean(&img);

    ok_json(&["touch", v, "/old.txt", "--mtime", "1700000000"]);
    let t = seen(&img, "/old.txt", "").unwrap();
    assert_eq!(t.modified, nt(1_700_000_000));
    assert_eq!(t.created, nt(900_000_000), "--ctime-created not given: creation time kept");
    ntfsfix_clean(&img);

    ok(&["touch", v, "/old.txt", "--created", "800000000"]);
    assert_eq!(seen(&img, "/old.txt", "").unwrap().created, nt(800_000_000));
    ntfsfix_clean(&img);

    fails(&["touch", v, "/old.txt"], "needs --mtime");
    fails(&["touch", v, "/old.txt", "--mtime", "soon"], "whole Unix seconds");
    fails(&["touch", v, "/nope", "--mtime", "1"], "No such file");
    ntfsfix_clean(&img);
}

#[test]
fn ln_makes_hard_and_symbolic_links() {
    let s = Scratch::new("ln");
    let img = make_image(&s);
    let v = img.to_str().unwrap();
    put(&s, &img, b"linked data", "/a.txt");
    ok(&["mkdir", v, "/d"]);

    ok(&["ln", v, "/a.txt", "/d/b.txt"]);
    let a = seen(&img, "/a.txt", "").unwrap();
    let b = seen(&img, "/d/b.txt", "").unwrap();
    assert_eq!(a.record, b.record, "both names reach one record");
    assert_eq!(a.links, 2);
    assert_eq!(file_bytes(&img, "/d/b.txt"), b"linked data");
    ntfsfix_clean(&img);
    allocation_consistent(&img);

    fails(&["ln", v, "/a.txt", "/d/b.txt"], "File exists");
    fails(&["ln", v, "/nope", "/c.txt"], "No such file");

    ok_json(&["ln", "-s", v, "/a.txt", "/sym"]);
    let l = seen(&img, "/sym", "").unwrap();
    let rp = l.reparse.expect("symlink has no $REPARSE_POINT");
    assert_eq!(u32::from_le_bytes(rp[..4].try_into().unwrap()), 0xA000_000C, "not a symlink tag");
    let text: Vec<u16> = rp[20..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    assert!(String::from_utf16_lossy(&text).contains("a.txt"), "target missing from the reparse data");
    ntfsfix_clean(&img);
    allocation_consistent(&img);

    ok_json(&["ln", v, "/a.txt", "/c.txt"]);
    assert_eq!(seen(&img, "/a.txt", "").unwrap().links, 3);
    ntfsfix_clean(&img);

    // rm one name of a linked file: the others still read, one fewer link
    ok(&["rm", v, "/a.txt"]);
    assert!(seen(&img, "/a.txt", "").is_none());
    assert_eq!(seen(&img, "/c.txt", "").unwrap().links, 2);
    assert_eq!(file_bytes(&img, "/d/b.txt"), b"linked data");
    ok(&["rm", v, "/sym"]);
    ntfsfix_clean(&img);
    allocation_consistent(&img);
}

#[test]
fn stream_put_and_rm() {
    let s = Scratch::new("stream");
    let img = make_image(&s);
    let v = img.to_str().unwrap();
    put(&s, &img, b"main", "/a.txt");
    let small = s.path("zone");
    fs::write(&small, b"[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
    // big enough to leave the MFT record
    let big = s.path("big");
    let big_data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 % 251) as u8).collect();
    fs::write(&big, &big_data).unwrap();

    ok(&["stream", "put", v, "/a.txt", "Zone.Identifier", small.to_str().unwrap()]);
    assert_eq!(seen(&img, "/a.txt", "Zone.Identifier").unwrap().stream.as_deref(), Some(&b"[ZoneTransfer]\r\nZoneId=3\r\n"[..]));
    assert_eq!(file_bytes(&img, "/a.txt"), b"main", "the main stream is untouched");
    ntfsfix_clean(&img);

    ok_json(&["stream", "put", v, "/a.txt", "big", big.to_str().unwrap()]);
    assert_eq!(seen(&img, "/a.txt", "big").unwrap().stream.as_deref(), Some(&big_data[..]));
    ntfsfix_clean(&img);
    allocation_consistent(&img);

    ok(&["stream", "rm", v, "/a.txt", "Zone.Identifier"]);
    assert!(seen(&img, "/a.txt", "Zone.Identifier").unwrap().stream.is_none());
    ok_json(&["stream", "rm", v, "/a.txt", "big"]);
    assert!(seen(&img, "/a.txt", "big").unwrap().stream.is_none());
    assert_eq!(file_bytes(&img, "/a.txt"), b"main");
    ntfsfix_clean(&img);
    allocation_consistent(&img);

    fails(&["stream", "rm", v, "/a.txt", "big"], "");
    fails(&["stream", "put", v, "/nope", "x", small.to_str().unwrap()], "No such file");
    ntfsfix_clean(&img);

    // rm a file that holds a non-resident stream frees the stream's clusters
    ok(&["stream", "put", v, "/a.txt", "big", big.to_str().unwrap()]);
    ok(&["rm", v, "/a.txt"]);
    ntfsfix_clean(&img);
    allocation_consistent(&img);
}

#[test]
fn format_makes_a_clean_volume_and_refuses_without_consent() {
    let s = Scratch::new("format");
    let img = s.path("new.img");
    File::create(&img).unwrap().set_len(48 << 20).unwrap();
    let v = img.to_str().unwrap();

    // a dry run writes nothing
    assert!(ok(&["--dry-run", "format", v, "--label", "X"]).contains("would format"));
    assert!(fs::read(&img).unwrap().iter().all(|&b| b == 0), "dry run wrote to the image");

    let out = ok(&["format", "--label", "Fresh", v, "--cluster", "8192"]);
    assert!(out.contains("formatted"), "{out}");
    ntfsfix_clean(&img);
    allocation_consistent(&img);
    let (ntfs, _) = open_independent(&img);
    assert_eq!(ntfs.cluster_size(), 8192);
    assert_eq!(independent_label(&img), "Fresh");
    // usable: a file written to it reads back through the independent parser
    put(&s, &img, b"on the new volume", "/f.txt");
    assert_eq!(file_bytes(&img, "/f.txt"), b"on the new volume");
    ntfsfix_clean(&img);

    // an image holding a volume needs --force
    fails(&["format", v], "already holds an NTFS volume");
    assert_eq!(file_bytes(&img, "/f.txt"), b"on the new volume");
    ok_json(&["format", v, "--force", "--label", "Again"]);
    assert_eq!(independent_label(&img), "Again");
    let (ntfs, mut fs) = open_independent(&img);
    assert!(find(&ntfs, &mut fs, "/f.txt").is_none(), "old file survived a format");
    ntfsfix_clean(&img);

    // a first sector that cannot be read may belong to a drive that must not be touched
    let short = s.path("short.img");
    fs::write(&short, [0u8; 100]).unwrap();
    fails(&["format", short.to_str().unwrap(), "--force"], "its first sector cannot be read");

    // devices: refused before anything is opened (this one does not exist)
    fails(&["format", "/dev/disk987s9"], "--allow-device");
    fails(&["--allow-device", "format", "/dev/disk987s9"], "--erase /dev/disk987s9");
    fails(&["--allow-device", "format", "/dev/disk987s9", "--erase", "/dev/disk987s8"], "--erase /dev/disk987s9");
    fails(&["--allow-device", "--expect-serial", "00", "format", "/dev/disk987s9", "--erase", "/dev/disk987s9"], "does not take --expect-serial");
    fails(&["format", v, "--erase", v], "--erase is for devices");
    fails(&["format", &s.path("absent.img").to_string_lossy()], "create it first");
}

/// 0.3.0 gave the root, folders and files the permissions Windows keeps for
/// its own system files, so that only an administrator could open them.
#[test]
fn fix_permissions_corrects_what_0_3_0_made() {
    let s = Scratch::new("fix-permissions");
    let img = s.path("old.img");
    let gz = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/made-by-0.3.0.img.gz");
    let out = Command::new("gzip").arg("-dc").arg(gz).output().unwrap();
    assert!(out.status.success());
    fs::write(&img, out.stdout).unwrap();
    let v = img.to_str().unwrap();

    let before = fs::read(&img).unwrap();
    assert!(ok(&["windows-ready", v]).contains("only a Windows administrator can open: 4"));
    assert!(ok(&["--dry-run", "fix-permissions", v]).contains("4 files and folders have permissions to change"));
    assert!(fs::read(&img).unwrap() == before, "a dry run writes nothing");

    assert!(ok(&["fix-permissions", v]).contains("4 files and folders now have the usual permissions"));
    assert!(ok(&["windows-ready", v]).contains("Windows-ready: yes"));
    for p in ["/", "/Photos", "/a.txt", "/Photos/b.txt"] {
        assert!(ok(&["owner", v, p]).contains("Authenticated Users): Modify"), "{p}");
    }
    // As on a drive this version makes, file for file.
    let new = s.path("new.img");
    File::create(&new).unwrap().set_len(16 << 20).unwrap();
    let n = new.to_str().unwrap();
    ok(&["format", n]);
    ok(&["mkdir", n, "/Photos"]);
    assert_eq!(ok(&["owner", v, "/Photos"]), ok(&["owner", n, "/Photos"]));
    assert_eq!(ok(&["owner", v, "/"]), ok(&["owner", n, "/"]));

    assert!(ok(&["check", v]).contains("problems found: 0"));
    ntfsfix_clean(&img);
    assert!(ok(&["fix-permissions", v]).contains("0 files and folders"), "a second run finds nothing");
}

/// On a drive Windows formatted, the root's own permissions are what counts,
/// and what 0.3.0 saved there got the security id of `$MFT`. A file added to
/// such a folder before the correction has the right permissions already.
#[test]
fn fix_permissions_follows_the_root_windows_made() {
    let s = Scratch::new("fix-permissions-windows");
    let img = s.path("win.img");
    let gz = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/windows-interrupted-1.img.gz");
    let out = Command::new("gzip").arg("-dc").arg(gz).output().unwrap();
    assert!(out.status.success());
    fs::write(&img, out.stdout).unwrap();
    let v = img.to_str().unwrap();
    ok(&["replay-log", v, "--undo", s.path("undo").to_str().unwrap()]);
    ok(&["mkdir", v, "/new"]);
    ok(&["mkdir", v, "/old"]);
    let want = ok(&["owner", v, "/new"]).replace("/new", "/old");
    assert!(want.contains("Users): Read and execute"));

    // As 0.3.0 left it.
    fs_ntfs::write::set_security_id(&img, "/old", 0x100).unwrap();
    assert!(ok(&["windows-ready", v]).contains("only a Windows administrator can open: 1\n  /old"));
    let local = s.path("f");
    fs::write(&local, b"x").unwrap();
    for d in ["/old/f", "/new/f"] {
        ok(&["put", v, local.to_str().unwrap(), d]);
    }
    assert_eq!(ok(&["owner", v, "/old/f"]).replace("/old", "/new"), ok(&["owner", v, "/new/f"]));

    assert!(ok(&["fix-permissions", v]).contains("1 files and folders now"));
    assert_eq!(ok(&["owner", v, "/old"]), want);
    assert!(ok(&["check", v]).contains("problems found: 0"));
}
