//! End-to-end tests on NTFS disk images.
//!
//! Each test formats a fresh image with mkntfs, runs the real `ntfs-ai` binary
//! against it, and after every phase checks the image two ways:
//!   1. `ntfsfix -n` (ntfs-3g's checker, no changes made) must pass;
//!   2. an independent NTFS parser (the pure-Rust `ntfs` crate, which shares
//!      no code with libntfs-3g) walks every directory and reads every file,
//!      and the result must equal the model the test expects.
//!
//! Needs the reference tools: run scripts/build-ntfsprogs.sh first.
//! All images live in a fresh temp directory and are deleted afterwards.

use ntfs::indexes::NtfsFileNameIndex;
use ntfs::{Ntfs, NtfsFile, NtfsReadSeek};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

type Model = BTreeMap<String, Option<Vec<u8>>>; // path -> file bytes, or None for a directory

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

/// Free space the tests always leave on the disk that holds their scratch
/// folder: 5% of that disk, or `NTFSW_TEST_FREE_PCT` percent (0 turns the
/// floor off). A full system disk can stall macOS until its watchdog panics,
/// so no test starts below this.
fn free_floor(p: &Path) -> u64 {
    let pct = std::env::var("NTFSW_TEST_FREE_PCT").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(5);
    disk_bytes(p).1 / 100 * pct.min(100)
}

/// (bytes free to an ordinary user, total bytes) on the file system holding `p`.
fn disk_bytes(p: &Path) -> (u64, u64) {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statvfs(c.as_ptr(), &mut st) }, 0, "statvfs {}", p.display());
    let f = st.f_frsize as u64;
    (st.f_bavail as u64 * f, st.f_blocks as u64 * f)
}

impl Scratch {
    fn new(name: &str) -> Scratch {
        let p = std::env::temp_dir().join(format!("ntfs-ai-test-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        let (free, floor) = (disk_bytes(&p).0, free_floor(&p));
        assert!(
            free >= floor,
            "only {} GB free under {}: the tests keep {} GB free (NTFSW_TEST_FREE_PCT, default 5%)",
            free >> 30, p.display(), floor >> 30
        );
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

fn make_image(s: &Scratch, mb: u64, cluster: u32) -> PathBuf {
    make_image_named(s, "vol.img", mb, cluster)
}

fn make_image_named(s: &Scratch, name: &str, mb: u64, cluster: u32) -> PathBuf {
    let img = s.path(name);
    let f = File::create(&img).unwrap();
    f.set_len(mb << 20).unwrap(); // sparse
    drop(f);
    let out = Command::new(tools().join("mkntfs"))
        .args(["-F", "-Q", "-c", &cluster.to_string(), "-L", "TESTVOL"])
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

fn put_bytes(s: &Scratch, img: &Path, data: &[u8], target: &str, model: &mut Model) {
    let src = s.path("src.bin");
    fs::write(&src, data).unwrap();
    ok(&["put", img.to_str().unwrap(), src.to_str().unwrap(), target]);
    model.insert(target.to_string(), Some(data.to_vec()));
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

/// ntfsresize --info rebuilds the cluster allocation from every file's run
/// list and compares it with $Bitmap (read-only). ntfsfix -n does not check this.
fn allocation_consistent(img: &Path) {
    let out = Command::new(tools().join("ntfsresize"))
        .args(["--info", "--no-progress-bar"])
        .arg(img)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && !text.contains("accounting failed"),
        "cluster allocation check failed:\n{}{}",
        text,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Walk the whole volume with the independent parser.
fn independent_tree(img: &Path) -> Model {
    let mut fs = BufReader::new(File::open(img).unwrap());
    let mut ntfs = Ntfs::new(&mut fs).expect("independent parser: bad boot sector");
    ntfs.read_upcase_table(&mut fs).unwrap();
    let root = ntfs.root_directory(&mut fs).unwrap();
    let mut out = Model::new();
    walk(&ntfs, &mut fs, &root, "", &mut out);
    out
}

fn walk<T: Read + Seek>(ntfs: &Ntfs, fs: &mut T, dir: &NtfsFile, prefix: &str, out: &mut Model) {
    let index = dir.directory_index(fs).unwrap();
    let mut iter = index.entries();
    while let Some(entry) = iter.next(fs) {
        let entry = entry.unwrap();
        let key = entry.key().unwrap().unwrap();
        // skip DOS 8.3 aliases and the NTFS metadata files in the root
        if key.namespace() == ntfs::structured_values::NtfsFileNamespace::Dos {
            continue;
        }
        let name = key.name().to_string_lossy();
        let rec = entry.file_reference().file_record_number();
        if rec < 24 && prefix.is_empty() {
            continue;
        }
        if name == "." {
            continue;
        }
        let path = format!("{prefix}/{name}");
        let file = entry.to_file(ntfs, fs).unwrap();
        if key.is_directory() {
            out.insert(path.clone(), None);
            walk(ntfs, fs, &file, &path, out);
        } else {
            let item = file.data(fs, "").expect("file without $DATA").unwrap();
            let attr = item.to_attribute().unwrap();
            let mut value = attr.value(fs).unwrap();
            let mut bytes = Vec::with_capacity(value.len() as usize);
            let mut buf = vec![0u8; 1 << 16];
            loop {
                let n = value.read(fs, &mut buf).unwrap();
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..n]);
            }
            assert_eq!(bytes.len() as u64, value.len(), "{path}: short read");
            // Windows `dir` and Explorer show the size the directory entry
            // carries, not the file's own: the two must agree.
            assert_eq!(key.data_size(), value.len(), "{path}: directory entry size differs from the file");
            // The same goes for the flags and modified date Windows lists.
            let si = file.info().unwrap();
            assert_eq!(
                key.file_attributes().bits() & 0x27,
                si.file_attributes().bits() & 0x27,
                "{path}: directory entry flags differ from the file"
            );
            assert_eq!(
                key.modification_time().nt_timestamp(),
                si.modification_time().nt_timestamp(),
                "{path}: directory entry modified date differs from the file"
            );
            out.insert(path, Some(bytes));
        }
    }
}

/// Look a name up through the independent parser's index search (B-tree descent).
fn independent_find(img: &Path, dir_path: &str, name: &str) -> bool {
    let mut fs = BufReader::new(File::open(img).unwrap());
    let mut ntfs = Ntfs::new(&mut fs).unwrap();
    ntfs.read_upcase_table(&mut fs).unwrap();
    let mut dir = ntfs.root_directory(&mut fs).unwrap();
    for part in dir_path.split('/').filter(|p| !p.is_empty()) {
        let index = dir.directory_index(&mut fs).unwrap();
        let mut finder = index.finder();
        let e = NtfsFileNameIndex::find(&mut finder, &ntfs, &mut fs, part).unwrap().unwrap();
        dir = e.to_file(&ntfs, &mut fs).unwrap();
    }
    let index = dir.directory_index(&mut fs).unwrap();
    let mut finder = index.finder();
    NtfsFileNameIndex::find(&mut finder, &ntfs, &mut fs, name).is_some()
}

/// (parent record, name, namespace byte, file record)
type NameKey = (u64, String, u8, u64);

/// Names agree in both directions, through the independent parser: every
/// directory entry has a matching $FILE_NAME in its file's record, every
/// $FILE_NAME of those files has a directory entry, each file's link count is
/// its number of names, and every DOS 8.3 name has a long-name partner in the
/// same directory. Catches a name left behind by a delete, rename or move.
fn names_consistent(img: &Path) {
    use ntfs::structured_values::NtfsFileName;
    use ntfs::NtfsAttributeType;
    use std::collections::BTreeSet;
    let mut fs = BufReader::new(File::open(img).unwrap());
    let mut ntfs = Ntfs::new(&mut fs).unwrap();
    ntfs.read_upcase_table(&mut fs).unwrap();
    let mut indexed = BTreeSet::<NameKey>::new();
    let mut dirs = vec![5u64];
    let mut seen = BTreeSet::new();
    while let Some(d) = dirs.pop() {
        let dir = ntfs.file(&mut fs, d).unwrap();
        let index = dir.directory_index(&mut fs).unwrap();
        let mut iter = index.entries();
        while let Some(entry) = iter.next(&mut fs) {
            let entry = entry.unwrap();
            let key = entry.key().unwrap().unwrap();
            let rec = entry.file_reference().file_record_number();
            if rec < 24 {
                continue; // metadata files and the root's "."
            }
            indexed.insert((d, key.name().to_string_lossy(), key.namespace() as u8, rec));
            if seen.insert(rec) && key.is_directory() {
                dirs.push(rec);
            }
        }
    }
    let mut recorded = BTreeSet::<NameKey>::new();
    for &rec in &seen {
        let file = ntfs.file(&mut fs, rec).unwrap();
        let mut names = 0u16;
        let mut attrs = file.attributes();
        while let Some(item) = attrs.next(&mut fs) {
            let item = item.unwrap();
            let attr = item.to_attribute().unwrap();
            if attr.ty().unwrap() != NtfsAttributeType::FileName {
                continue;
            }
            let fname = attr.structured_value::<_, NtfsFileName>(&mut fs).unwrap();
            let parent = fname.parent_directory_reference().file_record_number();
            recorded.insert((parent, fname.name().to_string_lossy(), fname.namespace() as u8, rec));
            names += 1;
        }
        assert_eq!(file.hard_link_count(), names, "record {rec}: link count {} but {names} names", file.hard_link_count());
    }
    let only_indexed: Vec<_> = indexed.difference(&recorded).collect();
    let only_recorded: Vec<_> = recorded.difference(&indexed).collect();
    assert!(only_indexed.is_empty() && only_recorded.is_empty(),
        "names disagree: in an index only {only_indexed:?}; in a record only {only_recorded:?}");
    for (parent, name, ns, rec) in &recorded {
        if *ns == 2 {
            assert!(recorded.iter().any(|(p, _, n, r)| p == parent && *n == 1 && r == rec),
                "DOS name {name} of record {rec} has no long-name partner");
        }
    }
}

/// Windows chkdsk reports "the MFT BITMAP attribute is incorrect" unless
/// `$MFT:$Bitmap`'s length is a multiple of 8 bytes; ntfsfix doesn't check it.
fn mft_bitmap_length_ok(img: &Path) {
    let out = Command::new(tools().join("ntfsinfo")).args(["-v", "-i", "0"]).arg(img).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let bitmap = text.split("Dumping attribute $BITMAP").nth(1).expect("$MFT has a $BITMAP");
    let size: u64 = bitmap.lines().find(|l| l.trim_start().starts_with("Data size:")).and_then(|l| l.split_whitespace().nth(2)).and_then(|n| n.parse().ok()).expect("data size");
    assert_eq!(size % 8, 0, "$MFT:$Bitmap is {size} bytes; Windows wants a multiple of 8");
}

fn check(img: &Path, model: &Model) {
    ntfsfix_clean(img);
    mft_bitmap_length_ok(img);
    allocation_consistent(img);
    names_consistent(img);
    let got = independent_tree(img);
    let want_keys: Vec<_> = model.keys().collect();
    let got_keys: Vec<_> = got.keys().collect();
    assert_eq!(got_keys, want_keys, "tree differs from the model");
    for (k, v) in model {
        assert!(got[k] == *v, "{k}: contents differ");
    }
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

#[test]
fn basic_operations_and_unicode_names() {
    let s = Scratch::new("basic");
    let img = make_image(&s, 256, 4096);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    check(&img, &m);

    for d in ["/Docs", "/Docs/2007", "/Música", "/写真"] {
        ok(&["mkdir", v, d]);
        m.insert(d.to_string(), None);
    }
    // sizes: empty, resident in the MFT record, one cluster, many clusters
    put_bytes(&s, &img, b"", "/Docs/empty.txt", &mut m);
    put_bytes(&s, &img, b"hello ntfs\n", "/Docs/small.txt", &mut m);
    put_bytes(&s, &img, &pseudo_random(4096, 1), "/Docs/2007/one-cluster.bin", &mut m);
    put_bytes(&s, &img, &pseudo_random(9_000_001, 2), "/Docs/2007/big.bin", &mut m);
    put_bytes(&s, &img, &pseudo_random(1000, 3), "/Música/canción ñ.mp3", &mut m);
    put_bytes(&s, &img, &pseudo_random(1000, 4), "/写真/照片 🎞.jpg", &mut m);
    check(&img, &m);

    // a name typed in decomposed form (as macOS may) is stored composed
    put_bytes(&s, &img, b"nfd", "/Docs/cafe\u{301}.txt", &mut m);
    m.remove("/Docs/cafe\u{301}.txt");
    m.insert("/Docs/caf\u{e9}.txt".to_string(), Some(b"nfd".to_vec()));
    check(&img, &m);

    // refusals leave the volume unchanged
    fails(&["put", v, s.path("src.bin").to_str().unwrap(), "/Docs/small.txt"], "already exists");
    fails(&["mkdir", v, "/Docs"], "File exists");
    fails(&["rm", v, "/Docs"], "not empty");
    fails(&["mv", v, "/Docs/small.txt", "/Docs/empty.txt"], "File exists");
    fails(&["mv", v, "/Docs", "/Docs/2007/inside"], "Invalid argument");
    // The same move spelled in another case must be refused too (the Rust
    // engine looks names up case-insensitively, ntfs-3g does not find them)
    for dest in ["/docs/2007/inside", "/DOCS/inside"] {
        let r = ntfs_ai(&["mv", v, "/Docs", dest]);
        assert!(!r.ok && (r.stderr.contains("Invalid argument") || r.stderr.contains("No such file")),
            "mv /Docs {dest}: {}", r.stderr);
    }
    fails(&["rm", v, "/Nope/x"], "No such file");
    fails(&["put", v, s.path("src.bin").to_str().unwrap(), "/Nope/x"], "No such file");
    fails(&["mkdir", v, "/bad:name"], "bad:name"); // refused; wording differs by engine
    check(&img, &m);

    // move a file across directories, rename a non-empty directory
    ok(&["mv", v, "/Docs/small.txt", "/Música/small.txt"]);
    let b = m.remove("/Docs/small.txt").unwrap();
    m.insert("/Música/small.txt".into(), b);
    ok(&["mv", v, "/Docs/2007", "/Docs/Year 2007"]);
    for k in ["/Docs/2007/one-cluster.bin", "/Docs/2007/big.bin"] {
        let b = m.remove(k).unwrap();
        m.insert(k.replace("/2007/", "/Year 2007/"), b);
    }
    m.remove("/Docs/2007");
    m.insert("/Docs/Year 2007".into(), None);
    check(&img, &m);

    // dry runs change nothing
    let before = fs::read(&img).unwrap();
    ok(&["--dry-run", "rm", v, "/Docs/empty.txt"]);
    ok(&["--dry-run", "mv", v, "/Docs/empty.txt", "/e.txt"]);
    ok(&["--dry-run", "mkdir", v, "/New"]);
    ok(&["--dry-run", "put", v, s.path("src.bin").to_str().unwrap(), "/new.bin"]);
    assert!(fs::read(&img).unwrap() == before, "a dry run modified the image");

    // copy out matches
    let out = s.path("out.bin");
    ok(&["get", v, "/Docs/Year 2007/big.bin", out.to_str().unwrap()]);
    assert!(fs::read(&out).unwrap() == *m["/Docs/Year 2007/big.bin"].as_ref().unwrap());

    // delete everything again
    for k in m.keys().rev().cloned().collect::<Vec<_>>() {
        ok(&["rm", v, &k]);
    }
    m.clear();
    check(&img, &m);
}

#[test]
fn many_short_names_into_a_new_folder() {
    // put names the copy ".ntfs-ai-partial-<pid>" first, a longer name than
    // "IMG_0007.JPG". On a Windows-formatted volume (1 KB records) a new
    // folder's root holds about six names, and the seventh copy was refused
    // with "exceeds record capacity" (engine patch 13).
    let s = Scratch::new("shortnames");
    let img = make_image(&s, 64, 4096);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    ok(&["mkdir", v, "/DCIM"]);
    m.insert("/DCIM".into(), None);
    for i in 0..40 {
        put_bytes(&s, &img, &pseudo_random(100 + i, i as u64), &format!("/DCIM/IMG_{i:04}.JPG"), &mut m);
    }
    check(&img, &m);
}

#[test]
fn large_directory_btree() {
    // Thousands of names force a multi-level $INDEX_ALLOCATION B-tree, like
    // the camera and backup folders on real drives.
    let s = Scratch::new("bigdir");
    let img = make_image(&s, 512, 4096);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    ok(&["mkdir", v, "/DCIM"]);
    m.insert("/DCIM".into(), None);
    let n = 3000;
    for i in 0..n {
        let name = format!("/DCIM/IMG_{:05} long descriptive name to grow index entries.JPG", (i * 7919) % n);
        put_bytes(&s, &img, &pseudo_random(64 + i % 300, i as u64), &name, &mut m);
    }
    check(&img, &m);
    assert!(independent_find(&img, "/DCIM", "IMG_02999 long descriptive name to grow index entries.JPG"));

    // delete every other file (exercises index node merges), then rename some
    let names: Vec<String> = m.keys().filter(|k| k.starts_with("/DCIM/")).cloned().collect();
    for (i, k) in names.iter().enumerate() {
        if i % 2 == 0 {
            ok(&["rm", v, k]);
            m.remove(k);
        }
    }
    check(&img, &m);
    for (i, k) in names.iter().enumerate() {
        if i % 2 == 1 && i % 5 == 0 {
            let new = k.replace("IMG_", "renamed_");
            ok(&["mv", v, k, &new]);
            let b = m.remove(k).unwrap();
            m.insert(new, b);
        }
    }
    check(&img, &m);
    assert!(!independent_find(&img, "/DCIM", "IMG_00000 long descriptive name to grow index entries.JPG"));

    // empty it completely and remove the folder
    for k in m.keys().filter(|k| k.starts_with("/DCIM/")).cloned().collect::<Vec<_>>() {
        ok(&["rm", v, &k]);
        m.remove(&k);
    }
    ok(&["rm", v, "/DCIM"]);
    m.remove("/DCIM");
    check(&img, &m);
}

#[test]
fn full_volume_and_fragmentation() {
    let s = Scratch::new("full");
    let img = make_image(&s, 48, 4096);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    // fill with 1 MB files until the volume refuses
    let mut i = 0;
    loop {
        let src = s.path("chunk.bin");
        let data = pseudo_random(1 << 20, 100 + i);
        fs::write(&src, &data).unwrap();
        let target = format!("/fill{i:03}.bin");
        let r = ntfs_ai(&["put", v, src.to_str().unwrap(), &target]);
        if !r.ok {
            assert!(r.stderr.contains("free") || r.stderr.contains("No space"), "{}", r.stderr);
            break;
        }
        m.insert(target, Some(data));
        i += 1;
        assert!(i < 100, "volume never filled");
    }
    assert!(i > 30, "only {i} files fit");
    // the refused copy left nothing behind
    check(&img, &m);

    // free every other file; the next big file must be fragmented to fit
    let names: Vec<String> = m.keys().cloned().collect();
    for (j, k) in names.iter().enumerate() {
        if j % 2 == 0 {
            ok(&["rm", v, k]);
            m.remove(k);
        }
    }
    put_bytes(&s, &img, &pseudo_random(8 << 20, 7), "/fragmented.bin", &mut m);
    check(&img, &m);
}

/// Past its first 8 MB chunk a copy grows in pieces, halving its request
/// until the holes fit: here free space is only 256 KB holes.
#[test]
fn large_copy_into_small_holes() {
    let s = Scratch::new("holes");
    let img = make_image(&s, 48, 4096);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    let src = s.path("piece.bin");
    let mut i = 0u64;
    loop {
        let data = pseudo_random(256 << 10, 300 + i);
        fs::write(&src, &data).unwrap();
        let target = format!("/p{i:03}.bin");
        if !ntfs_ai(&["put", v, src.to_str().unwrap(), &target]).ok {
            break;
        }
        m.insert(target, Some(data));
        i += 1;
    }
    let names: Vec<String> = m.keys().cloned().collect();
    for (j, k) in names.iter().enumerate() {
        if j % 2 == 0 {
            ok(&["rm", v, k]);
            m.remove(k);
        }
    }
    put_bytes(&s, &img, &pseudo_random(12 << 20, 9), "/big-in-holes.bin", &mut m);
    check(&img, &m);
}

/// A copy that would leave less than `--min-free` percent of the volume free
/// stops in a script (no terminal) and names the override; the override
/// copies it, and a bad percentage is refused.
#[test]
fn min_free_warns_and_can_be_overridden() {
    let s = Scratch::new("minfree");
    let img = make_image(&s, 32, 4096);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    let free = |v: &str| -> u64 {
        let out = ok(&["info", v]);
        let l = out.lines().find(|l| l.starts_with("free ")).unwrap();
        l.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    // Leave about 3% of the volume free: under the default 5% floor.
    let total = 32u64 << 20;
    let len = (free(v) - total * 3 / 100) as usize & !4095;
    let src = s.path("big.bin");
    let data = pseudo_random(len, 77);
    fs::write(&src, &data).unwrap();
    let r = ntfs_ai(&["put", v, src.to_str().unwrap(), "/big.bin"]);
    assert!(!r.ok, "a copy under the floor must stop without a terminal");
    assert!(r.stderr.contains("--min-free 0"), "the refusal names the override: {}", r.stderr);
    let r = ntfs_ai(&["--dry-run", "put", v, src.to_str().unwrap(), "/big.bin"]);
    assert!(!r.ok && r.stderr.contains("--min-free"), "a dry run predicts the same refusal: {}", r.stderr);
    check(&img, &m);
    let r = ntfs_ai(&["--min-free", "abc", "put", v, src.to_str().unwrap(), "/big.bin"]);
    assert!(!r.ok && r.stderr.contains("whole percentage"), "{}", r.stderr);
    ok(&["--min-free", "0", "put", v, src.to_str().unwrap(), "/big.bin"]);
    m.insert("/big.bin".into(), Some(data));
    check(&img, &m);
}

/// A write marks the volume dirty while it runs and clears the mark when it
/// ends: a copy killed part way leaves the volume asking for a full check
/// (and further writes are refused), while a command refused before writing
/// leaves the volume clean.
#[test]
fn interrupted_write_leaves_volume_marked() {
    let s = Scratch::new("marked");
    let img = make_image(&s, 256, 4096);
    let v = img.to_str().unwrap();
    // A copy killed part way can also leave problems the check lists (and
    // exits non-zero for); the dirty flag is what this test is about.
    let dirty = |v: &str| ntfs_ai(&["check", v]).stdout.contains("dirty flag: set");
    let src = s.path("a.bin");
    fs::write(&src, pseudo_random(1 << 20, 5)).unwrap();
    ok(&["put", v, src.to_str().unwrap(), "/a.bin"]);
    assert!(!dirty(v), "a finished copy clears its mark");
    assert!(!ntfs_ai(&["put", v, src.to_str().unwrap(), "/a.bin"]).ok);
    assert!(!dirty(v), "a copy refused before writing leaves the volume clean");
    // Kill a large copy part way, as a pulled cable would stop it.
    let big = s.path("big.bin");
    fs::write(&big, pseudo_random(160 << 20, 6)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ntfs-ai"))
        .args(["--min-free", "0", "put", v, big.to_str().unwrap(), "/big.bin"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let finished = child.try_wait().unwrap().is_some();
    child.kill().ok();
    child.wait().unwrap();
    assert!(!finished, "the copy finished before it could be interrupted; use a larger file");
    assert!(dirty(v), "a copy cut off part way leaves the volume marked for a full check");
    let r = ntfs_ai(&["mkdir", v, "/after"]);
    assert!(!r.ok && r.stderr.contains("dirty"), "a marked volume refuses writes: {}", r.stderr);
}

/// `--json` prints one JSON object: messages, ls entries, and the error on
/// failure, with names escaped.
#[test]
fn json_output_for_agents() {
    let s = Scratch::new("json");
    let img = make_image(&s, 32, 4096);
    let v = img.to_str().unwrap();
    let src = s.path("a.txt");
    fs::write(&src, b"hello").unwrap();
    ok(&["mkdir", v, "/Mamá's 2024"]);
    let r = ntfs_ai(&["--json", "put", v, src.to_str().unwrap(), "/a.txt"]);
    assert!(r.ok, "{}", r.stderr);
    assert!(r.stdout.starts_with(r#"{"ok":true,"command":"put","messages":["copied and verified 5 bytes"#), "{}", r.stdout);
    let out = ok(&["--json", "ls", v, "/", "-l"]);
    assert!(out.contains(r#"{"name":"a.txt","dir":false,"size":5,"mtime":"#), "{out}");
    assert!(out.contains(r#"{"name":"Mamá's 2024","dir":true,"mtime":"#), "{out}");
    // put keeps the source's modification time, and ls -l shows it
    let t = fs::metadata(&src).unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert!(out.contains(&format!(r#""size":5,"mtime":{t}}}"#)), "{out}");
    let touched = s.path("old.jpg");
    fs::write(&touched, b"x").unwrap();
    assert!(Command::new("touch").args(["-t", "200904121403.00"]).arg(&touched).env("TZ", "UTC").status().unwrap().success());
    ok(&["put", v, touched.to_str().unwrap(), "/old.jpg"]);
    let text = ok(&["ls", v, "/", "-l"]);
    assert!(text.contains("2009-04-12 14:03 old.jpg"), "{text}");
    assert_eq!(out.lines().count(), 1, "one JSON document: {out}");
    let r = ntfs_ai(&["--json", "put", v, src.to_str().unwrap(), "/a.txt"]);
    assert!(!r.ok);
    assert!(r.stdout.contains(r#""ok":false"#) && r.stdout.contains(r#""error":"/a.txt: already exists"}"#), "{}", r.stdout);
}

/// The longest name NTFS holds still copies, and a name Windows cannot use is
/// refused before anything is copied, leaving nothing behind.
#[test]
fn put_names_at_the_limits() {
    let s = Scratch::new("names");
    let img = make_image(&s, 64, 4096);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    let long = format!("/{}", "n".repeat(255));
    put_bytes(&s, &img, &pseudo_random(10 << 20, 21), &long, &mut m);
    let src = s.path("src.bin");
    fs::write(&src, pseudo_random(10 << 20, 22)).unwrap();
    for bad in ["/report.", "/trailing ", "/NUL"] {
        let r = ntfs_ai(&["put", v, src.to_str().unwrap(), bad]);
        assert!(!r.ok, "put to {bad:?} should be refused");
    }
    check(&img, &m); // no partial copy, no clusters kept
}

#[test]
fn extreme_fragmentation() {
    // Free space in single clusters: a file needing hundreds of runs. Its run
    // list may not fit one MFT record. Either engine must then store it
    // correctly or refuse it with nothing changed; never half-write it.
    let s = Scratch::new("frag");
    let img = make_image(&s, 8, 4096);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    ok(&["mkdir", v, "/f"]);
    m.insert("/f".into(), None);
    let mut i = 0u64;
    loop {
        let src = s.path("c.bin");
        let data = pseudo_random(4096, 1000 + i);
        fs::write(&src, &data).unwrap();
        let target = format!("/f/c{i:05}.bin");
        let r = ntfs_ai(&["put", v, src.to_str().unwrap(), &target]);
        if !r.ok {
            break;
        }
        m.insert(target, Some(data));
        i += 1;
        assert!(i < 5000, "volume never filled");
    }
    let names: Vec<String> = m.iter().filter(|(_, v)| v.is_some()).map(|(k, _)| k.clone()).collect();
    for (j, k) in names.iter().enumerate() {
        if j % 2 == 0 {
            ok(&["rm", v, k]);
            m.remove(k);
        }
    }
    check(&img, &m);
    let free = || ntfs_ai(&["info", v]).stdout.lines().find(|l| l.starts_with("free ")).unwrap().to_string();
    // Either stored whole, or refused with no file and no clusters kept.
    let mut try_put = |name: &str, clusters: usize, seed: u64| -> bool {
        let before = free();
        let data = pseudo_random(clusters * 4096, seed);
        let src = s.path("big.bin");
        fs::write(&src, &data).unwrap();
        let r = ntfs_ai(&["put", v, src.to_str().unwrap(), name]);
        if r.ok {
            m.insert(name.into(), Some(data));
        } else {
            eprintln!("{name} ({clusters} clusters) refused: {}", r.stderr.trim());
            assert!(!ntfs_ai(&["ls", v, "/"]).stdout.contains(&name[1..]), "refused put left a file");
            assert_eq!(free(), before, "a refused put kept clusters");
        }
        check(&img, &m);
        r.ok
    };
    // 100 scattered clusters: the run list fits one MFT record
    let small = try_put("/hundred-runs.bin", 100, 8);
    // 400: it does not; needs an attribute list, or a clean refusal
    let big = try_put("/scattered.bin", 400, 9);
    eprintln!("100 runs stored: {small}; 400 runs stored: {big}");
}

#[test]
fn small_clusters_and_old_style_volume() {
    // 512-byte clusters, as some older volumes use
    let s = Scratch::new("c512");
    let img = make_image(&s, 64, 512);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    ok(&["mkdir", v, "/a"]);
    m.insert("/a".into(), None);
    put_bytes(&s, &img, &pseudo_random(3_333_333, 9), "/a/x.bin", &mut m);
    put_bytes(&s, &img, &pseudo_random(700, 10), "/a/y.bin", &mut m);
    check(&img, &m);
    ok(&["rm", v, "/a/x.bin"]);
    m.remove("/a/x.bin");
    check(&img, &m);
}

#[test]
fn refuses_hibernated_windows_volume() {
    let s = Scratch::new("hiber");
    let img = make_image(&s, 64, 4096);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    put_bytes(&s, &img, b"keep me", "/keep.txt", &mut m);
    // A hibernated (or Fast Startup) Windows leaves hiberfil.sys starting with "hibr".
    // Planted with ntfs-3g's ntfscp, not ntfs-ai: a write engine may (rightly)
    // refuse a volume while a half-written hiberfil.sys exists.
    let mut hib = b"hibr".to_vec();
    hib.resize(8192, 0);
    let src = s.path("hiberfil.sys");
    fs::write(&src, &hib).unwrap();
    let out = Command::new(tools().join("ntfscp")).arg(&img).arg(&src).arg("/hiberfil.sys").output().unwrap();
    assert!(out.status.success(), "ntfscp: {}", String::from_utf8_lossy(&out.stderr));
    m.insert("/hiberfil.sys".into(), Some(hib));
    let before = fs::read(&img).unwrap();
    fails(&["mkdir", v, "/x"], "hibernated");
    fails(&["rm", v, "/keep.txt"], "hibernated");
    fails(&["--dry-run", "rm", v, "/keep.txt"], "hibernated");
    assert!(fs::read(&img).unwrap() == before, "a refused write changed the image");
    let info = ok(&["info", v]);
    assert!(info.contains("writable: no,") && info.contains("hibernated"), "{info}");
    // reading still works
    assert!(ok(&["ls", v, "/"]).contains("keep.txt"));
    check(&img, &m);
}

#[test]
fn refuses_dirty_volume() {
    let s = Scratch::new("dirty");
    let img = make_image(&s, 64, 4096);
    let v = img.to_str().unwrap();
    set_dirty_flag(&img);
    let before = fs::read(&img).unwrap();
    fails(&["mkdir", v, "/x"], "dirty");
    fails(&["--dry-run", "mkdir", v, "/x"], "dirty");
    assert!(fs::read(&img).unwrap() == before, "a refused write changed the image");
    // reading a dirty volume is allowed
    ok(&["ls", v, "/"]);
}

/// Set VOLUME_IS_DIRTY in $Volume's VOLUME_INFORMATION, in both $MFT and $MFTMirr.
fn set_dirty_flag(img: &Path) {
    let mut f = File::options().read(true).write(true).open(img).unwrap();
    let mut boot = [0u8; 512];
    f.read_exact(&mut boot).unwrap();
    let bps = u16::from_le_bytes([boot[11], boot[12]]) as u64;
    let spc = boot[13] as u64;
    let cluster = bps * spc;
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
        assert_eq!(&rec[0..4], b"FILE");
        let mut a = u16::from_le_bytes([rec[20], rec[21]]) as usize;
        loop {
            let ty = u32::from_le_bytes(rec[a..a + 4].try_into().unwrap());
            assert_ne!(ty, 0xffff_ffff, "no VOLUME_INFORMATION attribute");
            let len = u32::from_le_bytes(rec[a + 4..a + 8].try_into().unwrap()) as usize;
            if ty == 0x70 {
                let voff = u16::from_le_bytes([rec[a + 20], rec[a + 21]]) as usize;
                let flags_at = a + voff + 10;
                assert!(flags_at % 512 < 510, "flags would sit on a fixup slot");
                rec[flags_at] |= 0x01;
                break;
            }
            a += len;
        }
        f.seek(SeekFrom::Start(off)).unwrap();
        f.write_all(&rec).unwrap();
    }
}

#[test]
fn checks_catch_corruption() {
    // The checks above are only evidence if they can fail. Corrupt images on
    // purpose and make sure each check notices.
    let s = Scratch::new("probe");
    let img = make_image(&s, 64, 4096);
    let mut m = Model::new();
    let data = pseudo_random(200_000, 42);
    put_bytes(&s, &img, &data, "/probe.bin", &mut m);
    check(&img, &m);

    // 1. file data changed behind the file system's back: the contents check fails
    let raw = fs::read(&img).unwrap();
    let at = raw.windows(64).position(|w| w == &data[1000..1064]).expect("data not found in image");
    let mut f = File::options().write(true).open(&img).unwrap();
    f.seek(SeekFrom::Start(at as u64)).unwrap();
    f.write_all(&[0u8; 64]).unwrap();
    drop(f);
    let r = std::panic::catch_unwind(|| check(&img, &m));
    assert!(r.is_err(), "contents check missed corrupted file data");

    // 2. $MFTMirr no longer matches $MFT: ntfsfix -n fails
    let mut boot = [0u8; 512];
    File::open(&img).unwrap().read_exact(&mut boot).unwrap();
    let cluster = u16::from_le_bytes([boot[11], boot[12]]) as u64 * boot[13] as u64;
    let mirr = u64::from_le_bytes(boot[56..64].try_into().unwrap()) * cluster;
    let mut f = File::options().write(true).open(&img).unwrap();
    f.seek(SeekFrom::Start(mirr + 100)).unwrap();
    f.write_all(&[0xAA; 8]).unwrap();
    drop(f);
    let r = std::panic::catch_unwind(|| ntfsfix_clean(&img));
    assert!(r.is_err(), "ntfsfix -n missed a damaged $MFTMirr");

    // 3. $Bitmap marks in-use clusters free: the allocation check fails
    let img2 = make_image_named(&s, "probe2.img", 64, 4096);
    allocation_consistent(&img2);
    let mut f = File::options().write(true).open(&img2).unwrap();
    let bitmap_lcn = find_bitmap_lcn(&img2);
    f.seek(SeekFrom::Start(bitmap_lcn * 4096)).unwrap();
    f.write_all(&[0u8; 1]).unwrap();
    drop(f);
    let r = std::panic::catch_unwind(|| allocation_consistent(&img2));
    assert!(r.is_err(), "allocation check missed a damaged $Bitmap");

    // 4. a file's record claims one more link than it has names: the name
    //    check fails (what a delete that drops only one of two names leaves)
    let img3 = make_image_named(&s, "probe3.img", 64, 4096);
    let mut m3 = Model::new();
    put_bytes(&s, &img3, b"link count probe", "/links.txt", &mut m3);
    names_consistent(&img3);
    let rec = mft_record_offset(&img3, "/links.txt");
    let mut f = File::options().read(true).write(true).open(&img3).unwrap();
    // hard link count at +0x12; the record's update sequence covers bytes
    // 510-511 of each sector only, so this field can be patched directly
    f.seek(SeekFrom::Start(rec + 0x12)).unwrap();
    f.write_all(&2u16.to_le_bytes()).unwrap();
    drop(f);
    let r = std::panic::catch_unwind(|| names_consistent(&img3));
    assert!(r.is_err(), "name check missed a wrong link count");
}

/// Byte offset in the image of a file's MFT record.
fn mft_record_offset(img: &Path, path: &str) -> u64 {
    let out = Command::new(tools().join("ntfsinfo")).args(["-F", path]).arg(img).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    // "Dumping Inode 64 (0x40)"; records this low sit in $MFT's first run
    let line = text.lines().find(|l| l.starts_with("Dumping Inode")).expect("no record number");
    let rec: u64 = line.split_whitespace().nth(2).unwrap().parse().unwrap();
    let mut boot = [0u8; 512];
    File::open(img).unwrap().read_exact(&mut boot).unwrap();
    let cluster = u16::from_le_bytes([boot[11], boot[12]]) as u64 * boot[13] as u64;
    let mft = u64::from_le_bytes(boot[48..56].try_into().unwrap()) * cluster;
    let per = boot[64] as i8;
    let rec_size = if per < 0 { 1u64 << (-per) } else { per as u64 * cluster };
    mft + rec * rec_size
}

/// First LCN of $Bitmap's data (MFT record 6), from its run list.
fn find_bitmap_lcn(img: &Path) -> u64 {
    let out = Command::new(tools().join("ntfsinfo")).args(["-v", "-i", "6"]).arg(img).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().skip_while(|l| !l.contains("Runlist:")).nth(1).expect("no runlist");
    let lcn = line.split_whitespace().nth(1).unwrap();
    u64::from_str_radix(lcn.trim_start_matches("0x"), 16).unwrap()
}

#[test]
fn windows_style_short_names() {
    // Volumes Windows wrote with 8.3 names on (the default on older Windows)
    // give every long name a second, DOS 8.3 name in the same directory.
    // mkntfs never makes them, so add them with ntfs-3g, then edit the tree.
    let s = Scratch::new("dos");
    let img = make_image(&s, 128, 4096);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    let dirs = [("/Documents and Settings", "DOCUME~1"), ("/Documents and Settings/My Pictures", "MYPICT~1"), ("/Archive Folder", "ARCHIV~1")];
    for (d, dos) in dirs {
        ok(&["mkdir", v, d]);
        set_dos_name(&img, d, dos);
        m.insert(d.to_string(), None);
    }
    for i in 0..40 {
        let p = format!("/Documents and Settings/My Pictures/Holiday picture number {i:02}.jpeg");
        put_bytes(&s, &img, &pseudo_random(5000 + i, i as u64), &p, &mut m);
        set_dos_name(&img, &p, &format!("HOL{i:03}~1.JPE"));
    }
    check(&img, &m);
    // A long name and its 8.3 partner held as two $FILE_NAMEs give the file a
    // link count of 2, as here and on drives preformatted at the factory;
    // chkdsk accepts it, so ntfs-ai's own check must too.
    ok(&["check", v]);

    let pics = "/Documents and Settings/My Pictures";
    // delete a file that has a DOS name
    ok(&["rm", v, &format!("{pics}/Holiday picture number 00.jpeg")]);
    m.remove(&format!("{pics}/Holiday picture number 00.jpeg"));
    check(&img, &m);
    // rename one in place
    ok(&["mv", v, &format!("{pics}/Holiday picture number 01.jpeg"), &format!("{pics}/Renamed holiday picture.jpeg")]);
    let b = m.remove(&format!("{pics}/Holiday picture number 01.jpeg")).unwrap();
    m.insert(format!("{pics}/Renamed holiday picture.jpeg"), b);
    check(&img, &m);
    // move one into another folder
    ok(&["mv", v, &format!("{pics}/Holiday picture number 02.jpeg"), "/Archive Folder/Holiday picture number 02.jpeg"]);
    let b = m.remove(&format!("{pics}/Holiday picture number 02.jpeg")).unwrap();
    m.insert("/Archive Folder/Holiday picture number 02.jpeg".into(), b);
    check(&img, &m);

    // move a whole folder (with a DOS name, holding files with DOS names)
    ok(&["mv", v, pics, "/Archive Folder/My Pictures"]);
    for k in m.keys().filter(|k| k.starts_with(pics)).cloned().collect::<Vec<_>>() {
        let b = m.remove(&k).unwrap();
        m.insert(k.replacen(pics, "/Archive Folder/My Pictures", 1), b);
    }
    check(&img, &m);

    // rename a folder that has an 8.3 name, in place, then remove an empty one
    ok(&["mv", v, "/Archive Folder", "/Archived"]);
    for k in m.keys().filter(|k| k.starts_with("/Archive Folder")).cloned().collect::<Vec<_>>() {
        let b = m.remove(&k).unwrap();
        m.insert(k.replacen("/Archive Folder", "/Archived", 1), b);
    }
    check(&img, &m);
    ok(&["mkdir", v, "/Empty Folder Here"]);
    set_dos_name(&img, "/Empty Folder Here", "EMPTYF~1");
    m.insert("/Empty Folder Here".into(), None);
    check(&img, &m);
    ok(&["rm", v, "/Empty Folder Here"]);
    m.remove("/Empty Folder Here");
    check(&img, &m);
    ok(&["check", v]);
}

#[test]
fn keeps_mtime_and_gives_space_back() {
    let s = Scratch::new("mtime");
    let img = make_image(&s, 64, 4096);
    let v = img.to_str().unwrap();
    let free = || ntfs_ai(&["info", v]).stdout.lines().find(|l| l.starts_with("free ")).unwrap().to_string();
    // The first write may grow $MFT and a directory index, which keep their
    // space; after one warm-up cycle, a create and delete must give back
    // every cluster it took.
    let cycle = |n: u64| {
        let f = s.path("cycle.bin");
        fs::write(&f, pseudo_random(300_000, n)).unwrap();
        ok(&["mkdir", v, "/c"]);
        ok(&["put", v, f.to_str().unwrap(), "/c/x.bin"]);
        ok(&["rm", v, "/c/x.bin"]);
        ok(&["rm", v, "/c"]);
    };
    cycle(1);
    let start = free();

    // a copied file keeps its modification time
    let src = s.path("old.bin");
    fs::write(&src, pseudo_random(300_000, 5)).unwrap();
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_181_910_600); // 2007-06-15 12:30 UTC
    File::options().write(true).open(&src).unwrap().set_modified(t).unwrap();
    ok(&["mkdir", v, "/d"]);
    ok(&["put", v, src.to_str().unwrap(), "/d/old.bin"]);
    let out = Command::new(tools().join("ntfsinfo")).args(["-F", "/d/old.bin"]).arg(&img).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let altered = text.lines().find(|l| l.contains("File Altered Time")).unwrap();
    assert!(altered.contains("Jun 15 12:30:00 2007"), "mtime not kept: {altered}");

    ok(&["rm", v, "/d/old.bin"]);
    ok(&["rm", v, "/d"]);
    assert_eq!(free(), start, "clusters not given back after create and delete");
    cycle(2);
    cycle(3);
    check(&img, &Model::new());
    assert_eq!(free(), start, "clusters not given back after create and delete");
}

/// Give an item a DOS 8.3 name with the ntfs-3g based test helper.
fn set_dos_name(img: &Path, path: &str, dos: &str) {
    let out = Command::new(tools().join("ntfs-set-dosname")).arg(img).args([path, dos]).output().unwrap();
    assert!(out.status.success(), "ntfs-set-dosname {path} {dos}: {}", String::from_utf8_lossy(&out.stderr));
}

/// `put` streams: a file many times its copy buffer is copied and verified
/// with memory use that does not grow with the file, and reads back intact
/// across every chunk boundary.
#[test]
fn put_streams_large_files() {
    let s = Scratch::new("stream");
    let img = make_image(&s, 512, 4096);
    let v = img.to_str().unwrap();
    let mut m = Model::new();
    let data = pseudo_random((300 << 20) + 12_345, 11);
    let src = s.path("src.bin");
    fs::write(&src, &data).unwrap();
    // macOS /usr/bin/time -l reports peak memory in bytes, GNU time -v in KB
    let mac = cfg!(target_os = "macos");
    let out = Command::new("/usr/bin/time")
        .arg(if mac { "-l" } else { "-v" })
        .arg(env!("CARGO_BIN_EXE_ntfs-ai"))
        .args(["put", v, src.to_str().unwrap(), "/big.bin"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "put failed: {err}");
    let peak = err
        .lines()
        .find(|l| l.contains("maximum resident set size") || l.contains("Maximum resident set size"))
        .and_then(|l| l.split_whitespace().find_map(|w| w.parse::<u64>().ok()))
        .expect("no peak memory in time's output");
    let peak = if mac { peak } else { peak << 10 };
    assert!(peak < 128 << 20, "put of a 300 MB file peaked at {} MB of memory", peak >> 20);
    m.insert("/big.bin".to_string(), Some(data));
    check(&img, &m);
}

/// The volume in an ntfsclone image, without restoring it. A restore to the startup disk can take
/// many times the image's size, as APFS fills the holes between the clusters: 254 GB and a crash of
/// the Mac once, 46 GB of 0.4 another time. Only what is written is held in memory.
struct Cloned {
    image: File,
    cluster: u64,
    size: u64,
    /// Where in the image each cluster that it holds is.
    at: std::collections::HashMap<u64, u64>,
    written: std::collections::HashMap<u64, Vec<u8>>,
}

impl Cloned {
    fn open(path: &Path) -> Cloned {
        let image = File::open(path).unwrap();
        let mut head = [0u8; 50];
        std::os::unix::fs::FileExt::read_exact_at(&image, &mut head, 0).unwrap();
        assert!(head[..17] == *b"\0ntfsclone-image\x0a", "not an ntfsclone image of version 10: {}", path.display());
        let word = |at: usize| u32::from_le_bytes(head[at..at + 4].try_into().unwrap()) as u64;
        let long = |at: usize| u64::from_le_bytes(head[at..at + 8].try_into().unwrap());
        let (cluster, size) = (word(18), long(22));
        // A byte that is 0 and how many clusters are left out, or 1 and a cluster.
        let (mut at, mut lcn, mut pos) = (std::collections::HashMap::new(), 0u64, word(46));
        let mut r = std::io::BufReader::with_capacity(1 << 20, &image);
        r.seek(SeekFrom::Start(pos)).unwrap();
        // Not in order of place: some gaps go back, and the end of the volume is not the end of the image.
        let end = image.metadata().unwrap().len();
        while pos < end {
            let mut kind = [0u8; 1];
            r.read_exact(&mut kind).unwrap();
            if kind[0] == 0 {
                let mut gap = [0u8; 8];
                r.read_exact(&mut gap).unwrap();
                lcn = lcn.checked_add_signed(i64::from_le_bytes(gap)).unwrap();
                pos += 9;
            } else {
                assert_eq!(kind[0], 1);
                at.insert(lcn, pos + 1);
                r.seek_relative(cluster as i64).unwrap();
                lcn += 1;
                pos += 1 + cluster;
            }
        }
        Cloned { image, cluster, size, at, written: Default::default() }
    }
    fn cluster(&self, lcn: u64) -> Vec<u8> {
        let mut data = vec![0; self.cluster as usize];
        if let Some(w) = self.written.get(&lcn) {
            data.copy_from_slice(w);
        } else if let Some(at) = self.at.get(&lcn) {
            std::os::unix::fs::FileExt::read_exact_at(&self.image, &mut data, *at).unwrap();
        }
        data
    }
}

impl fs_ntfs::block_io::BlockIo for Cloned {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
        let mut done = 0;
        while done < buf.len() {
            let pos = offset + done as u64;
            let (data, from) = (self.cluster(pos / self.cluster), (pos % self.cluster) as usize);
            let n = (data.len() - from).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&data[from..from + n]);
            done += n;
        }
        Ok(())
    }
    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), String> {
        let mut done = 0;
        while done < buf.len() {
            let pos = offset + done as u64;
            let (lcn, from) = (pos / self.cluster, (pos % self.cluster) as usize);
            let mut data = self.cluster(lcn);
            let n = (data.len() - from).min(buf.len() - done);
            data[from..from + n].copy_from_slice(&buf[done..done + n]);
            self.written.insert(lcn, data);
            done += n;
        }
        Ok(())
    }
    fn size(&self) -> u64 {
        self.size
    }
    fn sync(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// Real volumes that Windows chkdsk passed, kept as ntfsclone metadata images
/// in a private folder outside the repository (`NTFSW_CORPUS`, by default
/// `~/ntfsw-trials/corpus`): their file names are their owners' data. The check
/// behind `ntfs-ai check` must find no problems in any, so a
/// check that ever disagreed with chkdsk on a real drive cannot again. The
/// trial scripts save a candidate whenever the check stops them. With no
/// corpus folder the test has nothing to do.
#[test]
fn chkdsk_passed_corpus_checks_clean() {
    let dir = std::env::var_os("NTFSW_CORPUS").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap()).join("ntfsw-trials/corpus")
    });
    let Ok(entries) = fs::read_dir(&dir) else {
        // NTFS_AI_REQUIRE_CORPUS=1 says this machine has a corpus: then a
        // missing folder fails, so a moved path never passes by checking nothing.
        assert!(
            std::env::var_os("NTFS_AI_REQUIRE_CORPUS").is_none_or(|v| v != "1"),
            "NTFS_AI_REQUIRE_CORPUS=1 but there is no corpus at {}",
            dir.display()
        );
        eprintln!("no corpus at {}: nothing to check", dir.display());
        return;
    };
    let mut images: Vec<PathBuf> = entries
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "ntfsclone"))
        .collect();
    images.sort();
    let mut failed = Vec::new();
    for image in &images {
        let mut volume = Cloned::open(image);
        // the metadata image does not keep $LogFile's contents
        fs_ntfs::fsck::reset_logfile_io(&mut volume, None).unwrap();
        let found = fs_ntfs::fsck::check_io(&mut volume).unwrap().findings;
        if !found.is_empty() {
            failed.push(format!("{}:\n{found:?}", image.display()));
        }
    }
    eprintln!("corpus: {} volumes checked", images.len());
    assert!(failed.is_empty(), "ntfs-ai check disagrees with chkdsk on:\n{}", failed.join("\n"));
}

/// A journal that is already clean (here mkntfs's, an LFS 1.x log like the one
/// Windows leaves on a drive it ejected cleanly) has nothing to replay:
/// `replay-log` reports so, succeeds, and writes nothing.
#[test]
fn replay_log_on_clean_journal_writes_nothing() {
    let s = Scratch::new("cleanlog");
    let img = make_image(&s, 64, 4096);
    let v = img.to_str().unwrap();
    let before = fs::read(&img).unwrap();
    let undo = s.path("replay.undo");
    let r = ok(&["replay-log", v, "--undo", undo.to_str().unwrap()]);
    assert!(r.contains("nothing to replay"), "{r}");
    assert!(fs::read(&img).unwrap() == before, "replay-log changed a volume with a clean journal");
}

/// A volume Windows was cut off while writing to: its journal holds work.
/// `replay-log` must make every file read back as Windows' own recovery left
/// it, and leave a volume the checkers pass and ntfs-ai can write to.
#[test]
fn replay_log_matches_windows_recovery() {
    let s = Scratch::new("replay");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let img = s.path("interrupted.img");
    let out = Command::new("gunzip").arg("-c").arg(fixtures.join("windows-interrupted-1.img.gz")).output().unwrap();
    assert!(out.status.success(), "gunzip failed");
    fs::write(&img, out.stdout).unwrap();
    let v = img.to_str().unwrap();

    // Before: writes refused, the check reports pending journal work.
    fails(&["mkdir", v, "/x"], "$LogFile holds records");
    assert!(ok(&["check", v]).contains("after its last checkpoint"));
    // The dry run writes nothing.
    let before = fs::read(&img).unwrap();
    assert!(ok(&["--dry-run", "replay-log", v]).contains("replay would make"));
    assert!(fs::read(&img).unwrap() == before, "--dry-run replay-log changed the image");

    // A real replay needs an undo file; undo-replay puts back every byte.
    fails(&["replay-log", v], "needs --undo");
    let undo = s.path("replay.undo");
    let u = undo.to_str().unwrap();
    let r = ok(&["replay-log", v, "--undo", u]);
    assert!(r.contains("verified: the volume holds every planned write"), "{r}");
    // Once replayed, the journal is clean: a second run has nothing to do.
    assert!(ok(&["replay-log", v, "--undo", s.path("again.undo").to_str().unwrap()]).contains("nothing to replay"));
    ok(&["undo-replay", v, u]);
    fails(&["replay-log", v, "--undo", u], "must not exist yet");
    assert!(fs::read(&img).unwrap() == before, "undo-replay did not restore the image exactly");
    fs::remove_file(&undo).unwrap();

    let r = ok(&["replay-log", v, "--undo", u]);
    assert!(r.contains("journal now: $LogFile's restart area marks the volume clean"), "{r}");
    let c = ok(&["check", v]);
    assert!(c.contains("problems found: 0") && c.contains("clusters checked"), "{c}");
    ntfsfix_clean(&img);
    allocation_consistent(&img);
    names_consistent(&img);

    // Every file Windows recovered, byte for byte (by SHA-256), read by
    // ntfs-3g's ntfscat. Not the `ntfs` crate: it reads past a file's
    // initialized size, which Windows and ntfs-3g read as zeros, and this
    // volume has such files (data written, size not yet recorded at the cut).
    let tree = independent_tree(&img);
    let manifest = fs::read_to_string(fixtures.join("windows-interrupted-1.recovered.manifest")).unwrap();
    let mut n = 0;
    for line in manifest.lines().filter(|l| !l.is_empty()) {
        let f: Vec<&str> = line.split('\t').collect();
        let key = format!("/{}", f[0]);
        assert!(tree.contains_key(&key), "{key} missing after replay (independent parser)");
        let cat = Command::new(tools().join("ntfscat")).arg(&img).arg(&key).output().unwrap();
        assert!(cat.status.success(), "ntfscat {key} failed");
        assert_eq!(cat.stdout.len().to_string(), f[1], "{key}: size");
        let mut sh = Command::new("shasum").args(["-a", "256"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        sh.stdin.take().unwrap().write_all(&cat.stdout).unwrap();
        let got = String::from_utf8(sh.wait_with_output().unwrap().stdout).unwrap();
        assert_eq!(got.split_whitespace().next(), Some(f[2]), "{key}: content differs from Windows' recovery");
        n += 1;
    }
    assert!(n > 200, "manifest too short: {n}");

    // And the volume is now writable.
    ok(&["mkdir", v, "/after-replay"]);
    ntfsfix_clean(&img);
}

/// `mount` serves the volume over a local NFS server and the system's own
/// NFS client mounts it, with no root. Read-only refuses changes; --write takes
/// ordinary file operations, keeps Finder's `._*` and `.DS_Store` files off the
/// volume, and leaves it clean (dirty flag cleared) after the eject.
#[cfg(target_os = "macos")]
#[test]
fn mount_in_finder() {
    use std::process::Stdio;
    let s = Scratch::new("mount");
    let img = make_image(&s, 64, 4096);
    let v = img.to_str().unwrap();
    let src = s.path("a.txt");
    fs::write(&src, b"hello").unwrap();
    ok(&["put", v, src.to_str().unwrap(), "/a.txt"]);
    let mp = s.path("mp");
    fs::create_dir(&mp).unwrap();
    let mp = mp.canonicalize().unwrap();
    let mounted = |mp: &Path| {
        let out = Command::new("mount").output().unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!(" on {} ", mp.display()))
    };
    // A failed assertion must not leave a mount or a server behind.
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = Command::new("/usr/sbin/diskutil").args(["unmount", "force"]).arg(&self.0).output();
        }
    }
    let _guard = Guard(mp.clone());
    let start = |extra: &[&str]| {
        let child = Command::new(env!("CARGO_BIN_EXE_ntfs-ai"))
            .args(extra)
            .args(["mount", v, mp.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        for _ in 0..40 {
            if mounted(&mp) {
                return child;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        panic!("the mount did not appear: {:?}", child.wait_with_output().map(|o| String::from_utf8_lossy(&o.stderr).into_owned()));
    };
    let eject = |child: std::process::Child| {
        let st = Command::new("/usr/sbin/diskutil").arg("unmount").arg(&mp).output().unwrap();
        assert!(st.status.success(), "{}", String::from_utf8_lossy(&st.stderr));
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "mount exited with an error: {}", String::from_utf8_lossy(&out.stderr));
    };

    // read-only
    let child = start(&[]);
    assert_eq!(fs::read(mp.join("a.txt")).unwrap(), b"hello");
    assert!(fs::write(mp.join("new.txt"), b"x").is_err(), "a read-only mount took a write");
    eject(child);
    ntfsfix_clean(&img);

    // read-write, the operations Finder and other apps use
    let child = start(&["--write"]);
    let big = pseudo_random(3_000_000, 7);
    fs::create_dir(mp.join("Mamá 2024")).unwrap();
    fs::write(mp.join("Mamá 2024/big.bin"), &big).unwrap();
    fs::write(mp.join("note.txt"), b"small").unwrap();
    let mut f = fs::OpenOptions::new().append(true).open(mp.join("note.txt")).unwrap();
    f.write_all(b" note").unwrap();
    drop(f);
    fs::create_dir(mp.join("Trip")).unwrap();
    fs::rename(mp.join("note.txt"), mp.join("Trip/note2.txt")).unwrap();
    fs::write(mp.join("gone.txt"), b"x").unwrap();
    fs::remove_file(mp.join("gone.txt")).unwrap();
    fs::write(mp.join(".DS_Store"), b"finder").unwrap();
    fs::write(mp.join("._a.txt"), b"appledouble").unwrap();
    assert_eq!(fs::read(mp.join("Mamá 2024/big.bin")).unwrap(), big);
    assert_eq!(fs::read(mp.join("A.TXT")).unwrap(), b"hello", "names ignore case, as on Windows");
    fails(&["mkdir", v, "/while-mounted"], "already open in ntfs-ai");
    eject(child);

    ntfsfix_clean(&img);
    allocation_consistent(&img);
    names_consistent(&img);
    let mut model = Model::new();
    model.insert("/a.txt".into(), Some(b"hello".to_vec()));
    model.insert("/Mamá 2024".into(), None);
    model.insert("/Mamá 2024/big.bin".into(), Some(big));
    model.insert("/Trip".into(), None);
    model.insert("/Trip/note2.txt".into(), Some(b"small note".to_vec()));
    check(&img, &model); // .DS_Store, ._a.txt and gone.txt are not on the volume
    assert!(ok(&["check", v]).contains("dirty flag: clear"));
}

/// A mount of an image of one's own, unmounted and stopped when the test ends.
#[cfg(target_os = "macos")]
struct Mounted {
    child: std::process::Child,
    mp: PathBuf,
}

#[cfg(target_os = "macos")]
impl Mounted {
    /// Mount `args`, and wait until something is mounted on `mp`.
    fn start(s: &Scratch, args: &[&str], mp: PathBuf) -> Mounted {
        let child = Command::new(env!("CARGO_BIN_EXE_ntfs-ai")).args(["mount", "--write"]).args(args).env("HOME", &s.0).stdout(std::process::Stdio::null()).spawn().unwrap();
        let mut m = Mounted { child, mp };
        for _ in 0..40 {
            if m.is_mounted() {
                return m;
            }
            assert!(m.child.try_wait().unwrap().is_none(), "the mount ended at once");
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        panic!("nothing was mounted at {}", m.mp.display());
    }
    /// A folder that is mounted on is on another device than the one around it.
    fn is_mounted(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        let dev = |p: &Path| fs::symlink_metadata(p).map(|m| m.dev()).ok();
        dev(&self.mp).is_some_and(|d| Some(d) != dev(self.mp.parent().unwrap()))
    }
    /// The socket behind it, as the system's mount table has it.
    fn socket(&self) -> PathBuf {
        let table = Command::new("/sbin/mount").output().unwrap().stdout;
        let ours = format!(">:/ on {} (", self.mp.display());
        let table = String::from_utf8_lossy(&table);
        table.lines().find_map(|l| l.split_once(&ours)).and_then(|(s, _)| s.strip_prefix('<')).expect("not a mount behind a socket").into()
    }
    fn signal(&self, signal: i32) {
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
    }
    /// Whether ntfs-ai finishes, and well, within a minute: macOS itself can take over ten seconds
    /// to unmount while it waits for another drive, one that is waking up or gone.
    fn ends(&mut self) -> bool {
        for _ in 0..240 {
            if let Some(st) = self.child.try_wait().unwrap() {
                return st.success();
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        false
    }
}

#[cfg(target_os = "macos")]
impl Drop for Mounted {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|st| st.is_none()) {
            let _ = Command::new("/usr/sbin/diskutil").args(["unmount", "force"]).arg(&self.mp).output();
            if !self.ends() {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_mount_ends_with_its_own_volume() {
    let s = Scratch::new("mount-ends");
    let (a, b) = (make_image_named(&s, "a.img", 32, 4096), make_image_named(&s, "b.img", 32, 4096));
    let top = s.0.canonicalize().unwrap();
    // One name is the start of the other.
    let mut old = Mounted::start(&s, &[a.to_str().unwrap(), top.join("OLD").to_str().unwrap()], top.join("OLD"));
    let pc = Mounted::start(&s, &[b.to_str().unwrap(), top.join("OLD PC").to_str().unwrap()], top.join("OLD PC"));
    assert!(Command::new("/usr/sbin/diskutil").arg("unmount").arg(&old.mp).output().unwrap().status.success());
    assert!(old.ends(), "still running after its volume was ejected");
    assert!(pc.is_mounted());
}

/// In use, it stays mounted. Asked again later, it goes.
#[cfg(target_os = "macos")]
#[test]
fn a_busy_mount_can_be_asked_to_stop_again() {
    let s = Scratch::new("mount-busy");
    let img = make_image(&s, 32, 4096);
    let mp = s.0.canonicalize().unwrap().join("mp");
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let mut m = Mounted::start(&s, &[img.to_str().unwrap(), mp.to_str().unwrap()], mp.clone());
        let open = File::create(mp.join("open")).unwrap();
        m.signal(signal);
        std::thread::sleep(std::time::Duration::from_secs(4));
        assert!(m.is_mounted() && m.child.try_wait().unwrap().is_none());
        drop(open);
        m.signal(signal);
        assert!(m.ends(), "signal {signal} was not heard the second time");
        ntfsfix_clean(&img);
    }
}

/// On no network port; the socket is in a closed folder and is gone afterwards, however it ends.
#[cfg(target_os = "macos")]
#[test]
fn a_mount_is_served_behind_a_door_of_its_own() {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    let s = Scratch::new("mount-door");
    let img = make_image(&s, 32, 4096);
    let mp = s.0.canonicalize().unwrap().join("mp");
    let eject = |how: &[&str]| assert!(Command::new(how[0]).args(&how[1..]).arg(&mp).output().unwrap().status.success(), "{how:?}");
    for end in ["diskutil", "umount", "SIGTERM", "SIGINT"] {
        let mut m = Mounted::start(&s, &[img.to_str().unwrap(), mp.to_str().unwrap()], mp.clone());
        let socket = m.socket();
        let dir = socket.parent().unwrap();
        let there = fs::symlink_metadata(dir).unwrap();
        assert!(there.is_dir() && there.permissions().mode() & 0o7777 == 0o700 && there.uid() == unsafe { libc::getuid() });
        assert!(fs::symlink_metadata(&socket).unwrap().file_type().is_socket());

        let open = |kind: &str| {
            let out = Command::new("/usr/sbin/lsof").args(["-nPw", "-a", "-p", &m.child.id().to_string(), kind]).output().unwrap().stdout;
            String::from_utf8_lossy(&out).into_owned()
        };
        assert!(open("-U").contains(socket.to_str().unwrap()), "lsof does not see what is there");
        assert_eq!(open("-i"), "", "a network socket is open");

        // This program is this user's own, and is told nothing.
        let mut c = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        c.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
        assert_eq!(c.read(&mut [0; 64]).unwrap(), 0);
        fs::write(mp.join("still"), end).unwrap();

        match end {
            "diskutil" => eject(&["/usr/sbin/diskutil", "unmount"]),
            "umount" => eject(&["/sbin/umount"]),
            "SIGTERM" => m.signal(libc::SIGTERM),
            _ => m.signal(libc::SIGINT),
        }
        assert!(m.ends(), "{end}");
        assert!(!dir.exists() && !mp.exists(), "{end} left something behind");
        ntfsfix_clean(&img);
    }
}

/// Asked to stop while the system is still mounting. `alone`: not the system's own program too,
/// as with Ctrl-C in a terminal.
#[cfg(target_os = "macos")]
#[test]
fn a_mount_stopped_half_way_cleans_up() {
    let s = Scratch::new("mount-half");
    let img = make_image(&s, 32, 4096);
    let mp = s.0.canonicalize().unwrap().join("mp");
    for alone in [true, false] {
        let caught = (0..20).any(|_| {
            let child = Command::new(env!("CARGO_BIN_EXE_ntfs-ai")).args(["mount", "--write"]).args([&img, &mp]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().unwrap();
            let mut m = Mounted { child, mp: mp.clone() };
            // Its first child is mount_nfs: held there, nothing is mounted yet.
            let mut kid = 0i32;
            while kid == 0 && m.child.try_wait().unwrap().is_none() {
                unsafe { libc::proc_listchildpids(m.child.id() as i32, (&raw mut kid).cast(), 4) };
            }
            unsafe { libc::kill(kid, libc::SIGSTOP) };
            let args = Command::new("/bin/ps").args(["-ww", "-o", "args=", "-p", &kid.to_string()]).output().unwrap().stdout;
            let args = String::from_utf8_lossy(&args).into_owned();
            let early = args.contains("mount_nfs") && !m.is_mounted();
            let door = args.split_once('<').and_then(|(_, a)| a.split_once("/nfs>:/")).map(|(d, _)| PathBuf::from(d));
            assert!(!early || door.as_ref().is_some_and(|d| d.exists()), "{args}");
            m.signal(libc::SIGINT);
            if !alone {
                unsafe { libc::kill(kid, libc::SIGINT) };
            }
            unsafe { libc::kill(kid, libc::SIGCONT) };
            let well = m.ends();
            assert!(m.child.try_wait().unwrap().is_some(), "it goes on as if it was not asked");
            if early {
                assert_eq!(well, alone, "it says the mount went well only if it did");
                assert!(!m.is_mounted() && !mp.exists() && !door.unwrap().exists(), "something is left behind");
                ntfsfix_clean(&img);
            }
            early
        });
        assert!(caught, "never caught it half way");
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_label_never_leads_out_of_the_folder_for_mounts() {
    let s = Scratch::new("mount-label");
    let img = make_image(&s, 32, 4096);
    ok(&["label", img.to_str().unwrap(), ".."]);
    let mut m = Mounted::start(&s, &[img.to_str().unwrap()], s.0.canonicalize().unwrap().join("NTFS/NTFS"));
    m.signal(libc::SIGTERM);
    assert!(m.ends());
    assert!(!m.mp.exists(), "the folder it made is left behind");
}

/// What the system's own NFS client shows of a folder with hard links, and of the space left.
#[cfg(target_os = "macos")]
#[test]
fn a_mount_lists_hard_links_and_tells_the_free_space() {
    let s = Scratch::new("mount-list");
    let img = make_image(&s, 64, 4096);
    let v = img.to_str().unwrap();
    ok(&["mkdir", v, "/d"]);
    let src = s.path("a.txt");
    fs::write(&src, b"hello").unwrap();
    ok(&["put", v, src.to_str().unwrap(), "/d/a.txt"]);
    ok(&["ln", v, "/d/a.txt", "/d/b.txt"]);
    let mp = s.0.canonicalize().unwrap().join("mp");
    let mut m = Mounted::start(&s, &[v, mp.to_str().unwrap()], mp.clone());
    let names = || {
        let mut l: Vec<_> = fs::read_dir(mp.join("d")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        l.sort();
        l
    };
    assert_eq!(names(), ["a.txt", "b.txt"]);
    let mut want: Vec<String> = vec!["a.txt".into(), "b.txt".into()];
    for i in 0..800 {
        want.push(format!("file {i:04} with a name of some length, so that the folder takes a second page"));
        File::create(mp.join("d").join(want.last().unwrap())).unwrap();
    }
    want.sort();
    assert_eq!(names(), want);
    // Deleting what a listing names while it is read, as rm -r does, misses nothing.
    for e in fs::read_dir(mp.join("d")).unwrap() {
        fs::remove_file(e.unwrap().path()).unwrap();
    }
    assert!(names().is_empty());

    let (free, total) = disk_bytes(&mp);
    assert!(total <= 64 << 20 && free < total && free > 50 << 20, "{free} of {total}");
    let big = fs::read(env!("CARGO_BIN_EXE_ntfs-ai")).unwrap()[..4 << 20].to_vec();
    fs::write(mp.join("big"), &big).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(4));
    let less = free - disk_bytes(&mp).0;
    assert!((4 << 20..5 << 20).contains(&less), "{less}");
    m.signal(libc::SIGTERM);
    assert!(m.ends());
    ntfsfix_clean(&img);
    allocation_consistent(&img);
}

/// A program that is saving when ntfs-ai is killed gets an error and goes on, and no dead folder
/// is left behind. macOS let it wait for more than 20 minutes.
#[cfg(target_os = "macos")]
#[test]
fn a_save_does_not_wait_for_good_when_ntfs_ai_is_killed() {
    let s = Scratch::new("mount-killed");
    let img = make_image(&s, 64, 4096);
    let mp = s.0.canonicalize().unwrap().join("mp");
    let mut m = Mounted::start(&s, &[img.to_str().unwrap(), mp.to_str().unwrap()], mp.clone());
    let (at, (saving, saved)) = (mp.join("big"), std::sync::mpsc::channel());
    std::thread::spawn(move || {
        let mut f = File::create(at).unwrap();
        // For as long as it works, over the same 8 MB.
        while f.seek(SeekFrom::Start(0)).and_then(|_| f.write_all(&vec![7; 8 << 20])).and_then(|()| f.sync_all()).is_ok() {}
        saving.send(()).unwrap();
    });
    std::thread::sleep(std::time::Duration::from_secs(1));
    m.signal(libc::SIGKILL);
    assert!(!m.ends());
    saved.recv_timeout(std::time::Duration::from_secs(30)).expect("the save still waits");
    let gone = (0..40).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(250));
        !String::from_utf8_lossy(&Command::new("/sbin/mount").output().unwrap().stdout).contains(mp.to_str().unwrap())
    });
    assert!(gone, "the mount is still there");
}

/// After a crash, the next run offers a GitHub issue link once, with no
/// names, paths or serial numbers in it.
#[test]
fn crash_report_link_has_no_personal_data() {
    let s = Scratch::new("crash");
    let home = s.path("home");
    fs::create_dir(&home).unwrap();
    let run = |panic: bool| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_ntfs-ai"));
        c.env("HOME", &home).args(["info", "/nonexistent.img"]);
        if panic {
            c.env("NTFSW_TEST_PANIC", "1");
        }
        let out = c.output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let (ok, _) = run(true);
    assert!(!ok);
    let (_, err) = run(false);
    assert!(err.contains("github.com/abe238/ntfs-ai/issues/new?title="), "{err}");
    let link = err.lines().find(|l| l.contains("issues/new")).unwrap();
    for leak in ["Mam", "photos", "secret", "someone", "Users", "1A2B3C4D", "nonexistent", "IMG_0412", "JPG"] {
        assert!(!link.contains(leak), "link leaks {leak:?}: {link}");
    }
    assert!(link.contains("command%3A%20info") && link.contains("src%2Fmain.rs"), "{link}");
    let (_, err) = run(false);
    assert!(!err.contains("issues/new"), "the link shows once: {err}");
}
