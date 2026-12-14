//! Tests for the read-only extras: streams, xattrs, owner, changes, rescue.
//!
//! Each test formats a small image with mkntfs, makes the data with an
//! independent writer where one exists (ntfscp for named streams), runs the
//! real `ntfs-ai` binary, and checks the answer against an independent reader
//! (ntfscat, ntfsinfo, or a few lines of parsing in this file), never against
//! `ntfs-ai`'s own output. Needs scripts/build-ntfsprogs.sh run first.
//! Images live in a fresh temp directory and are deleted afterwards. Every
//! image is 16 MB, so nothing here writes more than a few tens of MB.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

fn tools() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/ntfsprogs");
    assert!(
        p.join("mkntfs").exists() && p.join("ntfscat").exists() && p.join("ntfscp").exists(),
        "reference tools missing: run scripts/build-ntfsprogs.sh"
    );
    p
}

/// A test's private temp folder, deleted when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let p = std::env::temp_dir().join(format!("ntfs-ai-extras-{}-{}", name, std::process::id()));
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

fn make_image(s: &Scratch, name: &str) -> PathBuf {
    let img = s.path(name);
    let f = File::create(&img).unwrap();
    f.set_len(16 << 20).unwrap(); // sparse
    drop(f);
    let out = Command::new(tools().join("mkntfs"))
        .args(["-F", "-Q", "-L", "EXTRAS"])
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

fn fails(args: &[&str], expect: &str) {
    let r = ntfs_ai(args);
    assert!(!r.ok, "ntfs-ai {:?} should have failed", args);
    assert!(r.stderr.contains(expect), "ntfs-ai {:?}: wanted {:?} in {:?}", args, expect, r.stderr);
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Copy `data` into the image as `target` with ntfs-ai, so the file exists.
fn put(sc: &Scratch, img: &Path, data: &[u8], target: &str) {
    let src = sc.path("put-src.bin");
    fs::write(&src, data).unwrap();
    ok(&["put", s(img), s(&src), target]);
}

/// ntfscp writes a named stream: an independent writer for the stream tests.
fn ntfscp_stream(sc: &Scratch, img: &Path, data: &[u8], file: &str, stream: &str) {
    let src = sc.path("stream-src.bin");
    fs::write(&src, data).unwrap();
    let out = Command::new(tools().join("ntfscp"))
        .args(["-f", "-N", stream])
        .args([s(img), s(&src), file])
        .output()
        .unwrap();
    assert!(out.status.success(), "ntfscp -N {stream} failed: {}", String::from_utf8_lossy(&out.stderr));
}

/// ntfscat: an independent reader of one attribute (hex type) and name.
fn ntfscat(img: &Path, file: &str, attr: &str, name: Option<&str>) -> Vec<u8> {
    let mut cmd = Command::new(tools().join("ntfscat"));
    cmd.args(["-q", "-f", "-a", attr]);
    if let Some(n) = name {
        cmd.args(["-n", n]);
    }
    let out = cmd.args([s(img), file]).output().unwrap();
    assert!(out.status.success(), "ntfscat {file} {attr} failed: {}", String::from_utf8_lossy(&out.stderr));
    out.stdout
}

// ---------------------------------------------------------------- streams

#[test]
fn streams_list_and_get() {
    let sc = Scratch::new("streams");
    let img = make_image(&sc, "v.img");
    put(&sc, &img, b"main data", "/file.txt");
    let zone = b"[ZoneTransfer]\r\nZoneId=3\r\n";
    let big = pseudo_random(20_000, 7); // non-resident
    ntfscp_stream(&sc, &img, zone, "/file.txt", "Zone.Identifier");
    ntfscp_stream(&sc, &img, &big, "/file.txt", "payload");
    let i = s(&img);

    let list = ok(&["streams", i, "/file.txt"]);
    assert!(list.contains(&format!("Zone.Identifier  {} bytes", zone.len())), "{list}");
    assert!(list.contains("payload  20000 bytes"), "{list}");
    assert_eq!(list.lines().count(), 2, "{list}");

    let json = ok(&["--json", "streams", i, "/file.txt"]);
    assert!(json.starts_with("{\"ok\":true,\"command\":\"streams\""), "{json}");
    assert!(json.contains("{\"name\":\"Zone.Identifier\",\"size\":26}"), "{json}");
    assert!(json.contains("{\"name\":\"payload\",\"size\":20000}"), "{json}");

    // both streams come out byte for byte, and agree with ntfscat's reading
    for (name, want) in [("Zone.Identifier", zone.to_vec()), ("payload", big.clone())] {
        let out = sc.path(&format!("out-{name}"));
        ok(&["stream", "get", i, "/file.txt", name, s(&out)]);
        assert_eq!(fs::read(&out).unwrap(), want, "{name}");
        assert_eq!(ntfscat(&img, "/file.txt", "0x80", Some(name)), want, "ntfscat {name}");
        // a second copy to the same place is refused, and the file is untouched
        fails(&["stream", "get", i, "/file.txt", name, s(&out)], "File exists");
        assert_eq!(fs::read(&out).unwrap(), want);
    }
    // the main data is not a named stream
    assert_eq!(ntfscat(&img, "/file.txt", "0x80", None), b"main data");

    // errors say what is wrong
    fails(&["stream", "get", i, "/file.txt", "nope", s(&sc.path("x"))], "no stream named nope");
    assert!(!sc.path("x").exists(), "a refused copy leaves no file");
    fails(&["streams", i, "/missing.txt"], "No such file or directory");
    put(&sc, &img, b"plain", "/plain.txt");
    assert!(ok(&["streams", i, "/plain.txt"]).contains("no named data streams"));
    let json = ok(&["--json", "streams", i, "/plain.txt"]);
    assert!(json.contains("\"entries\":[]"), "{json}");
}

// ----------------------------------------------------------------- xattrs

/// Parse a raw `$EA` value (FILE_FULL_EA_INFORMATION entries) independently
/// of the engine: (name, value length).
fn parse_ea(raw: &[u8]) -> Vec<(String, usize)> {
    let mut v = Vec::new();
    let mut at = 0;
    while at + 8 <= raw.len() {
        let next = u32::from_le_bytes(raw[at..at + 4].try_into().unwrap()) as usize;
        let (nlen, vlen) = (raw[at + 5] as usize, u16::from_le_bytes([raw[at + 6], raw[at + 7]]) as usize);
        v.push((String::from_utf8_lossy(&raw[at + 8..at + 8 + nlen]).into_owned(), vlen));
        if next == 0 {
            break;
        }
        at += next;
    }
    v
}

#[test]
fn xattrs_list() {
    let sc = Scratch::new("xattrs");
    let img = make_image(&sc, "v.img");
    put(&sc, &img, b"x", "/file.txt");
    put(&sc, &img, b"y", "/none.txt");
    let i = s(&img);
    assert!(ok(&["xattrs", i, "/none.txt"]).contains("no extended attributes"));

    fs_ntfs::write::write_ea(&img, "/file.txt", b"user.color", b"blue", 0).unwrap();
    fs_ntfs::write::write_ea(&img, "/file.txt", b"user.note", &[7u8; 300], 0).unwrap();
    // what is on disk, read by ntfscat and parsed here
    let on_disk = parse_ea(&ntfscat(&img, "/file.txt", "0xe0", None));
    assert_eq!(on_disk.len(), 2, "{on_disk:?}");

    let list = ok(&["xattrs", i, "/file.txt"]);
    for (name, size) in &on_disk {
        assert!(list.contains(&format!("{name}  {size} bytes")), "{name} {size} in {list}");
    }
    // NTFS keeps EA names in upper case
    assert!(list.contains("USER.COLOR  4 bytes") && list.contains("USER.NOTE  300 bytes"), "{list}");
    let json = ok(&["--json", "xattrs", i, "/file.txt"]);
    assert!(json.contains("{\"name\":\"USER.NOTE\",\"size\":300,\"flags\":0}"), "{json}");
    fails(&["xattrs", i, "/missing.txt"], "No such file or directory");
}

// ------------------------------------------------------------------ owner

/// Owner and group SIDs of a self-relative security descriptor, parsed here
/// (header: revision, control, then the owner and group offsets).
fn sd_owner_group(d: &[u8]) -> (String, String) {
    let sid_at = |off: usize| -> String {
        let o = u32::from_le_bytes(d[off..off + 4].try_into().unwrap()) as usize;
        let n = d[o + 1] as usize;
        let auth = d[o + 2..o + 8].iter().fold(0u64, |a, b| (a << 8) | *b as u64);
        let mut t = format!("S-{}-{}", d[o], auth);
        for k in 0..n {
            t.push_str(&format!("-{}", u32::from_le_bytes(d[o + 8 + 4 * k..o + 12 + 4 * k].try_into().unwrap())));
        }
        t
    };
    (sid_at(4), sid_at(8))
}

/// The owner and group of `file`, found without ntfs-ai: the security id
/// ntfsinfo reports, looked up in `$Secure:$SDS` (entry header: hash, id,
/// offset, length); or, for a file that carries its own descriptor, the
/// `$SECURITY_DESCRIPTOR` attribute ntfscat prints.
fn independent_owner_group(img: &Path, file: &str) -> (String, String) {
    let out = Command::new(tools().join("ntfsinfo")).args(["-v", "-F", file, s(img)]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let Some(line) = text.lines().find(|l| l.contains("Security ID:")) else {
        return sd_owner_group(&ntfscat(img, file, "0x50", None));
    };
    let id: u32 = line.split(':').nth(1).unwrap().trim().split_whitespace().next().unwrap().parse().unwrap();
    let sds = ntfscat(img, "/$Secure", "0x80", Some("$SDS"));
    let mut at = 0usize;
    while at + 20 <= sds.len() {
        let len = u32::from_le_bytes(sds[at + 16..at + 20].try_into().unwrap()) as usize;
        if len < 20 {
            at = (at / 0x40000 + 1) * 0x40000; // entries never cross a 256 KiB block
            continue;
        }
        if u32::from_le_bytes(sds[at + 4..at + 8].try_into().unwrap()) == id {
            return sd_owner_group(&sds[at + 20..at + len]);
        }
        at += len.div_ceil(16) * 16;
    }
    panic!("security id {id} not in $SDS");
}

#[test]
fn owner_matches_the_secure_stream() {
    let sc = Scratch::new("owner");
    let img = make_image(&sc, "v.img");
    put(&sc, &img, b"x", "/file.txt");
    let i = s(&img);
    let mut owners = Vec::new();
    for path in ["/file.txt", "/"] {
        let (owner, group) = independent_owner_group(&img, path);
        let text = ok(&["owner", i, path]);
        assert!(text.contains(&format!("owner: {owner}")), "{path}: wanted owner {owner} in {text}");
        assert!(text.contains(&format!("group: {group}")), "{path}: wanted group {group} in {text}");
        let json = ok(&["--json", "owner", i, path]);
        assert!(json.contains(&format!("\"owner\":{{\"sid\":\"{owner}\"")), "{json}");
        assert!(json.contains("\"aces\":[{"), "{json}");
        owners.push(owner);
    }
    // the two files really differ, so a command that always answered one
    // owner would fail here
    assert_ne!(owners[0], owners[1], "the test needs two different owners");
    assert!(ok(&["owner", i, "/file.txt"]).contains("BUILTIN\\Administrators"));
    assert!(ok(&["owner", i, "/"]).contains("allow"), "permissions are listed");
    fails(&["owner", i, "/missing.txt"], "No such file or directory");
}

// ---------------------------------------------------------------- changes

const T0: i64 = 1_767_323_045; // 2026-01-02 03:04:05 UTC

fn filetime(unix: i64) -> i64 {
    (unix + 11_644_473_600) * 10_000_000
}

/// A USN_RECORD_V2 at `usn`, laid out as Microsoft documents it.
fn usn_record(name: &str, usn: i64, unix: i64, reason: u32, file: u64, parent: u64) -> Vec<u8> {
    let name: Vec<u16> = name.encode_utf16().collect();
    let len = (60 + name.len() * 2).next_multiple_of(8);
    let mut b = vec![0u8; len];
    b[0..4].copy_from_slice(&(len as u32).to_le_bytes());
    b[4..6].copy_from_slice(&2u16.to_le_bytes());
    b[8..16].copy_from_slice(&(file | 1 << 48).to_le_bytes());
    b[16..24].copy_from_slice(&(parent | 1 << 48).to_le_bytes());
    b[24..32].copy_from_slice(&usn.to_le_bytes());
    b[32..40].copy_from_slice(&filetime(unix).to_le_bytes());
    b[40..44].copy_from_slice(&reason.to_le_bytes());
    b[56..58].copy_from_slice(&((name.len() * 2) as u16).to_le_bytes());
    b[58..60].copy_from_slice(&60u16.to_le_bytes());
    for (k, u) in name.iter().enumerate() {
        b[60 + k * 2..62 + k * 2].copy_from_slice(&u.to_le_bytes());
    }
    b
}

/// Give the image a change journal holding three records; returns their USNs.
///
/// The engine will not create files inside `$Extend` (they are volume
/// metafiles), so the journal is a file made in the root, given the journal's
/// two streams, and then entered by hand into `$Extend`'s index. Nothing may
/// write to the image after this: a write retires the journal.
fn add_journal(img: &Path) -> Vec<i64> {
    let fs = fs_ntfs::facade::Filesystem::mount_rw(img).unwrap();
    let rec_no = fs.create_file("/", "jrnl.tmp").unwrap();
    let mut max = Vec::new();
    for v in [0x80_0000u64, 0x10_0000, 0xABCD_0001, 0] {
        max.extend_from_slice(&v.to_le_bytes()); // MaximumSize, AllocationDelta, UsnJournalID, LowestValidUsn
    }
    fs.write_named_stream("/jrnl.tmp", "$Max", &max).unwrap();
    let recs = [
        ("report.txt", T0, 0x100u32),
        ("report.txt", T0 + 1, 0x8000_0002),
        ("old.txt", T0 + 2, 0x8000_0200),
    ];
    let (mut j, mut usns) = (Vec::new(), Vec::new());
    for (name, t, reason) in recs {
        usns.push(j.len() as i64);
        j.extend(usn_record(name, j.len() as i64, t, reason, 40, 5));
    }
    fs.write_named_stream("/jrnl.tmp", "$J", &j).unwrap();
    let (_, record) = fs_ntfs::mft_io::read_mft_record(img, rec_no).unwrap();
    let file_ref = rec_no | u64::from(fs_ntfs::mft_io::record_sequence(&record)) << 48;
    let entry = fs_ntfs::index_io::build_file_name_index_entry(file_ref, 11 | 1 << 48, "$UsnJrnl", filetime(T0) as u64, false).unwrap();
    fs_ntfs::mft_io::update_mft_record(img, 11, |r| fs_ntfs::index_io::insert_entry_into_index_root(r, &entry, "$UsnJrnl")).unwrap();
    // an independent reader (ntfs-3g) finds the journal by its path and sees exactly the bytes written
    assert_eq!(ntfscat(img, "/$Extend/$UsnJrnl", "0x80", Some("$J")), j, "ntfscat reads $J back");
    assert_eq!(ntfscat(img, "/$Extend/$UsnJrnl", "0x80", Some("$Max")), max, "ntfscat reads $Max back");
    usns
}

#[test]
fn changes_reads_the_journal() {
    let sc = Scratch::new("changes");
    let img = make_image(&sc, "v.img");
    let i = s(&img);
    // a fresh volume has no journal, and says so plainly
    let none = ok(&["changes", i]);
    assert!(none.contains("no change journal"), "{none}");
    let json = ok(&["--json", "changes", i]);
    assert!(json.contains("\"ok\":true") && json.contains("\"entries\":[]") && json.contains("no change journal"), "{json}");

    let usns = add_journal(&img);
    let all = ok(&["changes", i]);
    let lines: Vec<&str> = all.lines().filter(|l| l.contains(" usn ")).collect();
    assert_eq!(lines.len(), 3, "{all}");
    assert_eq!(lines[0], format!("2026-01-02 03:04:05Z  usn {}  report.txt  FILE_CREATE", usns[0]));
    assert_eq!(lines[1], format!("2026-01-02 03:04:06Z  usn {}  report.txt  DATA_EXTEND|CLOSE", usns[1]));
    assert_eq!(lines[2], format!("2026-01-02 03:04:07Z  usn {}  old.txt  FILE_DELETE|CLOSE", usns[2]));
    assert!(all.contains("3 change record(s) shown") && !all.contains("MORE"), "{all}");

    // --since starts at a record
    let since = ok(&["changes", i, "--since", &usns[1].to_string()]);
    assert!(since.contains("old.txt") && since.contains("DATA_EXTEND") && !since.contains("FILE_CREATE"), "{since}");
    // --limit cuts the list and says so, with the USN to continue from
    let cut = ok(&["changes", i, "--limit", "2"]);
    assert_eq!(cut.lines().filter(|l| l.contains(" usn ")).count(), 2, "{cut}");
    assert!(cut.contains(&format!("MORE records follow (limit 2 reached): continue with --since {}", usns[2])), "{cut}");
    let rest = ok(&["changes", i, "--since", &usns[2].to_string()]);
    assert!(rest.contains("old.txt") && !rest.contains("report.txt") && !rest.contains("MORE"), "{rest}");
    // a limit that exactly fits is not a truncation
    assert!(!ok(&["changes", i, "--limit", "3"]).contains("MORE"));

    // JSON: one object, entries with the fields
    let json = ok(&["--json", "changes", i]);
    assert_eq!(json.trim().lines().count(), 1, "{json}");
    assert!(json.contains(&format!(
        "{{\"usn\":{},\"time\":\"2026-01-02 03:04:07Z\",\"name\":\"old.txt\",\"reasons\":[\"FILE_DELETE\",\"CLOSE\"],\"reason_flags\":{},\"file_record\":40,\"parent_record\":5}}",
        usns[2],
        0x8000_0200u32
    )), "{json}");

    // a USN that starts no record, or lies past the end, is refused in words
    fails(&["changes", i, "--since", &(usns[1] + 8).to_string()], "does not start a journal record");
    fails(&["changes", i, "--since", "99999999"], "past the end of the journal");
    fails(&["changes", i, "--since", "abc"], "--since takes a USN");
    fails(&["changes", i, "--limit", "0"], "--limit takes");
}

// ----------------------------------------------------------------- rescue

#[test]
fn rescue_copies_an_image_byte_for_byte() {
    let sc = Scratch::new("rescue");
    let img = make_image(&sc, "v.img");
    put(&sc, &img, &pseudo_random(300_000, 3), "/data.bin");
    let before = fs::read(&img).unwrap();
    let (out, map) = (sc.path("copy.img"), sc.path("copy.map"));
    let text = ok(&["rescue", s(&img), s(&out), "--map", s(&map)]);
    assert!(text.contains("complete: every byte of the source was read"), "{text}");
    assert_eq!(fs::read(&out).unwrap(), before, "the image equals the source byte for byte");
    assert_eq!(fs::read(&img).unwrap(), before, "the source is untouched");
    // a complete rescue lists no ranges and leaves no archive
    let map_text = fs::read_to_string(&map).unwrap();
    assert!(map_text.lines().all(|l| l.starts_with('#')), "{map_text}");
    assert!(!sc.path("copy.img.rescue").exists());
    // and the copy is an NTFS volume ntfs-ai reads
    let ls = ok(&["ls", s(&out)]);
    assert!(ls.contains("data.bin"), "{ls}");

    // nothing is overwritten
    fails(&["rescue", s(&img), s(&out)], "already exists");
    fails(&["rescue", s(&img), s(&sc.path("two.img")), "--map", s(&map)], "already exists");
    assert!(!sc.path("two.img").exists(), "a refused rescue creates nothing");
    fails(&["rescue", s(&img), s(&img)], "the output is the source");
    fails(&["rescue", s(&sc.path("absent.img")), s(&sc.path("three.img"))], "absent.img");
    let json = ok(&["--json", "rescue", s(&img), s(&sc.path("json.img"))]);
    assert!(json.starts_with("{\"ok\":true,\"command\":\"rescue\"") && json.contains("complete"), "{json}");
    assert_eq!(fs::read(sc.path("json.img")).unwrap(), before);
}

/// A source that cannot read one sector, as a failing drive would not.
struct BadSector {
    file: File,
    size: u64,
    bad: u64,
}

impl fs_ntfs::rescue::RescueSource for BadSector {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), fs_ntfs::rescue::ReadFailure> {
        use std::io::{Read, Seek, SeekFrom};
        if offset <= self.bad && self.bad < offset + buf.len() as u64 {
            return Err(fs_ntfs::rescue::ReadFailure::Unreadable("test sector".into()));
        }
        self.file.seek(SeekFrom::Start(offset)).unwrap();
        self.file.read_exact(buf).map_err(|e| fs_ntfs::rescue::ReadFailure::Failed(e.to_string()))
    }
}

#[test]
fn rescue_resume_finishes_an_interrupted_or_gappy_archive() {
    let sc = Scratch::new("resume");
    let img = make_image(&sc, "v.img");
    put(&sc, &img, &pseudo_random(300_000, 5), "/data.bin");
    let before = fs::read(&img).unwrap();
    let i = s(&img);

    // 1. an archive cut off in the middle of a record: --resume finishes it
    let out = sc.path("a.img");
    let archive = sc.path("a.img.rescue");
    fs_ntfs::rescue::scan_to_path(&img, &archive, Default::default()).unwrap();
    let len = fs::metadata(&archive).unwrap().len();
    File::options().write(true).open(&archive).unwrap().set_len(len - 100_000).unwrap();
    fails(&["rescue", i, s(&out)], "exists from an earlier rescue");
    assert!(!out.exists());
    let text = ok(&["rescue", i, s(&out), "--resume"]);
    assert!(text.contains("complete"), "{text}");
    assert_eq!(fs::read(&out).unwrap(), before, "a resumed rescue equals the source");
    assert!(!archive.exists());

    // 2. an archive that recorded one sector as unreadable: the drive reads
    // now, so --resume fills the gap in
    let out = sc.path("b.img");
    let archive = sc.path("b.img.rescue");
    let mut src = BadSector { file: File::open(&img).unwrap(), size: before.len() as u64, bad: 100 * 512 };
    let report = fs_ntfs::rescue::scan_to_new_archive(&mut src, &archive, Default::default()).unwrap();
    assert_eq!(report.unreadable_bytes, 512, "the fake drive lost one sector");
    let text = ok(&["rescue", i, s(&out), "--resume"]);
    assert!(text.contains("complete"), "{text}");
    assert_eq!(fs::read(&out).unwrap(), before);

    // --resume with nothing to resume, or over an existing image, is refused
    fails(&["rescue", i, s(&sc.path("c.img")), "--resume"], "none found");
    fails(&["rescue", i, s(&out), "--resume"], "exists; --resume rebuilds");
}
