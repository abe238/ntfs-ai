//! A rename, a move and an rmdir never lose a file's name, whichever write
//! fails, and a refused one changes nothing, not even the 8.3 alias.
//! [MacOS-NTFS-Writer patch 16]

use super::*;
use crate::mkfs::format_filesystem;
use crate::test_image::ScratchVolume;

const SIZE: u64 = 8 * 1024 * 1024;

/// A device that fails one write, or that write and everything after it (a
/// pulled drive).
struct Faults {
    inner: ScratchVolume,
    writes: usize,
    fail_at: usize,
    for_good: bool,
}

impl BlockIo for Faults {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
        self.inner.read_exact_at(offset, buf)
    }
    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), String> {
        self.writes += 1;
        if self.writes == self.fail_at || (self.for_good && self.writes > self.fail_at) {
            return Err(format!("injected failure of write {}", self.writes));
        }
        self.inner.write_all_at(offset, buf)
    }
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn sync(&mut self) -> Result<(), String> {
        if self.for_good && self.writes >= self.fail_at {
            return Err("injected failure of a flush".into());
        }
        Ok(())
    }
}

fn volume() -> ScratchVolume {
    let mut dev = ScratchVolume::new("rename-names", SIZE);
    format_filesystem(&mut dev, SIZE, 4096, 1024, Some("NAMES"), Some(7)).expect("format");
    dev
}

/// `/d` with `fill` other names, long enough that 60 take several index blocks.
fn folder(dev: &mut ScratchVolume, path: &str, fill: usize) {
    mkdir_io(dev, "/", path).expect("mkdir");
    for i in 0..fill {
        create_file_io(dev, &format!("/{path}"), &filler(i)).expect("filler");
    }
}

fn filler(i: usize) -> String {
    format!("f{i:03}{}.txt", "x".repeat(60))
}

/// Make `name` in `dir`, as Windows does with 8.3 names on when `alias` is
/// given: a WIN32 name and its DOS alias, two `$FILE_NAME`s, both indexed.
fn make(dev: &mut ScratchVolume, dir: &str, name: &str, alias: Option<&str>, is_dir: bool) -> u64 {
    let Some(alias) = alias else {
        return if is_dir {
            mkdir_io(dev, dir, name).expect("mkdir")
        } else {
            create_file_io(dev, dir, name).expect("create")
        };
    };
    let rec = make(dev, dir, "t", None, is_dir);
    let parent = resolve_path_to_record_number_io(dev, dir).unwrap();
    for (n, ns) in [(name, WIN32_NAMESPACE), (alias, DOS_NAMESPACE)] {
        let (_, file) = read_mft_record_io(dev, rec).unwrap();
        let (_, folder) = read_mft_record_io(dev, parent).unwrap();
        add_file_name_io(dev, rec, &file, parent, &folder, n, ns).expect("add a name");
    }
    remove_file_record_io(dev, parent, rec, "t").expect("drop the first name");
    rec
}

fn at(dev: &mut impl BlockIo, path: &str) -> Option<u64> {
    resolve_path_to_record_number_io(dev, path).ok()
}

fn names(dev: &mut impl BlockIo, path: &str) -> Vec<(String, u8)> {
    let mut names: Vec<_> = read_file_names_io(dev, path)
        .expect("$FILE_NAMEs")
        .into_iter()
        .map(|n| (n.name, n.namespace))
        .collect();
    names.sort();
    names
}

fn listing(dev: &mut impl BlockIo, dir: &str) -> Vec<String> {
    let rec = resolve_path_to_record_number_io(dev, dir).unwrap();
    let mut names: Vec<_> = crate::read::read_dir_entries(dev, rec)
        .expect("listing")
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    names
}

#[track_caller]
fn assert_clean(dev: &mut ScratchVolume, what: &str) {
    let report = crate::fsck::check_io(dev).expect("check");
    assert!(report.findings.is_empty(), "{what}: {:?}", report.findings);
}

/// Every write of a rename or a move fails in turn, once and for good, in
/// small and large folders, to names of equal and of another length, for
/// files and folders, with and without an 8.3 alias, within a folder and
/// across folders.
#[test]
fn no_failed_write_loses_the_name() {
    let old = "middle name.txt";
    let mut lost = Vec::new();
    let mut unclean = Vec::new();
    let mut runs = 0;
    // In the record, crossing into index blocks, and in many.
    for fill in [0, 2, 60] {
        for is_dir in [false, true] {
            for alias in [None, Some("MIDDLE~1.TXT")] {
                let mut base = volume();
                folder(&mut base, "d", fill);
                folder(&mut base, "e", fill);
                let rec = make(&mut base, "/d", old, alias, is_dir);
                if !is_dir {
                    write_file_contents_io(&mut base, &format!("/d/{old}"), b"kept").unwrap();
                }
                assert_clean(&mut base, "before");
                let parent = at(&mut base, "/d").unwrap();
                if fill != 2 {
                    assert_eq!(parent_index_overflows_io(&mut base, parent).unwrap(), fill > 0);
                }
                for (to_dir, new) in [
                    ("/d", "a ddle name.txt"),
                    ("/d", "zz"),
                    ("/d", "f030 a much longer name that sorts among the others.text"),
                    ("/d", "Middle Name.txt"),
                    ("/e", "a ddle name.txt"),
                    ("/e", "zz"),
                ] {
                    let what = format!("{fill} names, dir {is_dir}, alias {alias:?}, to {to_dir}/{new}");
                    let go = |dev: &mut Faults| {
                        if to_dir == "/d" {
                            rename_io(dev, &format!("/d/{old}"), new)
                        } else {
                            move_to_io(dev, &format!("/d/{old}"), to_dir, new)
                        }
                    };
                    let run = |fail_at, for_good| {
                        let mut dev = Faults {
                            inner: base.clone(),
                            writes: 0,
                            fail_at,
                            for_good,
                        };
                        let res = go(&mut dev);
                        (res, dev.writes, dev.inner)
                    };
                    let (res, total, mut dev) = run(usize::MAX, false);
                    res.unwrap_or_else(|e| panic!("{what}: {e}"));
                    let target = format!("{to_dir}/{new}");
                    assert_eq!(at(&mut dev, &target), Some(rec), "{what}");
                    assert_clean(&mut dev, &what);
                    assert_eq!(names(&mut dev, &target).len(), 1, "{what}");
                    let source = format!("/d/{old}");
                    for for_good in [false, true] {
                        for fail_at in 1..=total {
                            runs += 1;
                            let (res, _, mut dev) = run(fail_at, for_good);
                            let found = [&source, &target].map(|p| at(&mut dev, p) == Some(rec));
                            let case = format!("{what}, write {fail_at} of {total}, for good {for_good}");
                            if found == [false, false] || (res.is_ok() && !found[1]) {
                                lost.push(format!("{case}: {res:?}"));
                                continue;
                            }
                            if !is_dir {
                                let held = crate::read::read_attribute_value(&mut dev, rec, AttrType::Data, None);
                                assert_eq!(held.expect("contents"), b"kept", "{case}");
                            }
                            if !for_good {
                                let report = crate::fsck::check_io(&mut dev).expect("check");
                                if !report.findings.is_empty() {
                                    unclean.push(format!("{case}: {res:?}: {:?}", report.findings));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    println!("{runs} failures injected; {} left a check finding", unclean.len());
    for u in &unclean {
        println!("  {u}");
    }
    assert!(unclean.is_empty());
    assert!(lost.is_empty(), "{} of {runs} lost the file:\n{}", lost.len(), lost.join("\n"));
}

/// A refused rename, move or rmdir, and a move that changes nothing, leave
/// the long name and its alias as they were.
#[test]
fn a_refusal_keeps_the_alias() {
    for fill in [0, 60] {
        let mut dev = volume();
        folder(&mut dev, "d", fill);
        folder(&mut dev, "e", fill);
        let alias = Some("LONGNA~1.TXT");
        make(&mut dev, "/d", "long name of a file.txt", alias, false);
        make(&mut dev, "/d", "long name of a folder", Some("LONGNA~2"), true);
        create_file_io(&mut dev, "/d/long name of a folder", "inside").unwrap();
        create_file_io(&mut dev, "/d", "LONG NAME OF X FILE.TXT").unwrap();
        create_file_io(&mut dev, "/d", "taken").unwrap();
        create_file_io(&mut dev, "/e", "taken").unwrap();
        link_io(&mut dev, "/d/long name of a file.txt", "/e", "link").unwrap();
        link_io(&mut dev, "/d/long name of a file.txt", "/d", "link").unwrap();
        assert_clean(&mut dev, "before");
        let file = "/d/long name of a file.txt";
        let before = (names(&mut dev, file), names(&mut dev, "/d/long name of a folder"));

        // Nothing to do: the new name is another name of the same file.
        move_to_io(&mut dev, file, "/e", "link").expect("a move onto its own link");
        for (what, res) in [
            ("rmdir of a folder with a file in it", rmdir_io(&mut dev, "/d/long name of a folder")),
            ("same length, taken", rename_io(&mut dev, file, "long name of x file.txt")),
            ("other length, taken", rename_io(&mut dev, file, "taken")),
            ("onto its own link", rename_io(&mut dev, file, "link")),
            ("move, taken", move_to_io(&mut dev, file, "/e", "taken")),
            ("replace a file with a folder", rename_replace_io(&mut dev, "/d/long name of a folder", "taken", true)),
            ("replace a folder with a file", rename_replace_io(&mut dev, "/d/taken", "long name of a folder", true)),
        ] {
            assert!(res.is_err(), "{what} was not refused");
            let after = (names(&mut dev, file), names(&mut dev, "/d/long name of a folder"));
            assert_eq!(after, before, "{what}");
            assert_clean(&mut dev, what);
        }
        assert_eq!(at(&mut dev, "/d/LONGNA~1.TXT"), at(&mut dev, file));
        assert!(at(&mut dev, file).is_some());
        // An empty folder goes, with its alias.
        unlink_io(&mut dev, "/d/long name of a folder/inside").unwrap();
        rmdir_io(&mut dev, "/d/long name of a folder").unwrap();
        assert_eq!(at(&mut dev, "/d/LONGNA~2"), None);
        assert_clean(&mut dev, "after the rmdir");
    }
}

/// An unlink that is refused, by a list of clusters it cannot read or by an
/// index under $Extend, leaves both names; one that works takes both; and a
/// hard link elsewhere keeps the file. [MacOS-NTFS-Writer patch 17]
#[test]
fn a_refused_unlink_keeps_the_alias() {
    for fill in [0, 60] {
        for linked in [false, true] {
            let mut dev = volume();
            folder(&mut dev, "d", fill);
            let rec = make(&mut dev, "/d", "long name.txt", Some("LONGNA~1.TXT"), false);
            write_file_contents_io(&mut dev, "/d/long name.txt", &vec![7; 20_000]).unwrap();
            if linked {
                link_io(&mut dev, "/d/long name.txt", "/", "link").unwrap();
            }
            let before = names(&mut dev, "/d/long name.txt");
            let good = dev.clone();
            update_mft_record_io(&mut dev, rec, |record| {
                let data = attr_io::find_attribute(record, AttrType::Data, None).unwrap();
                let pairs = data.attr_offset + data.non_resident_mapping_pairs_offset.unwrap() as usize;
                record[pairs] = 0xFF;
                Ok(())
            })
            .unwrap();
            let res = unlink_io(&mut dev, "/d/long name.txt");
            assert_eq!(res.is_ok(), linked, "{res:?}");
            if !linked {
                assert_eq!(names(&mut dev, "/d/long name.txt"), before);
                assert_eq!(at(&mut dev, "/d/LONGNA~1.TXT"), Some(rec));
            }

            for by in ["long name.txt", "LONGNA~1.TXT"] {
                let mut dev = good.clone();
                unlink_io(&mut dev, &format!("/d/{by}")).unwrap();
                for gone in ["long name.txt", "LONGNA~1.TXT"] {
                    assert_eq!(at(&mut dev, &format!("/d/{gone}")), None, "by {by}");
                }
                assert_eq!(at(&mut dev, "/link"), linked.then_some(rec));
                assert_clean(&mut dev, "after the unlink");
            }
            // Each write fails in turn: the file keeps a name or is gone, and
            // a name that is left is never only the alias.
            let run = |dev: &ScratchVolume, fail_at, for_good| {
                let mut dev = Faults {
                    inner: dev.clone(),
                    writes: 0,
                    fail_at,
                    for_good,
                };
                let _ = unlink_io(&mut dev, "/d/long name.txt");
                (dev.writes, dev.inner)
            };
            let total = run(&good, usize::MAX, false).0;
            for for_good in [false, true] {
                for fail_at in 1..=total {
                    let (_, mut left) = run(&good, fail_at, for_good);
                    let found = ["long name.txt", "LONGNA~1.TXT"].map(|n| at(&mut left, &format!("/d/{n}")) == Some(rec));
                    assert_ne!(found, [false, true], "write {fail_at}, for good {for_good}");
                    if linked {
                        let held = crate::read::read_attribute_value(&mut left, rec, AttrType::Data, None);
                        assert_eq!(held.unwrap(), vec![7; 20_000], "write {fail_at}, for good {for_good}");
                    }
                }
            }
        }
    }
}

/// Renames that name the alias, or that take its name, or that differ from
/// the old name only as Windows folds case.
#[test]
fn aliases_and_windows_case_rules() {
    for fill in [0, 60] {
        for (what, from, to, want) in [
            ("to its own alias", "long name.txt", "LONGNA~1.TXT", true),
            ("by its alias", "LONGNA~1.TXT", "another long name.txt", true),
            ("by its alias to its long name", "LONGNA~1.TXT", "long name.txt", true),
            ("by its alias, case only", "LONGNA~1.TXT", "LONG name.txt", true),
            ("case only", "long name.txt", "Long Name.TXT", true),
        ] {
            let mut dev = volume();
            folder(&mut dev, "d", fill);
            let rec = make(&mut dev, "/d", "long name.txt", Some("LONGNA~1.TXT"), false);
            let res = rename_io(&mut dev, &format!("/d/{from}"), to);
            assert_eq!(res.is_ok(), want, "{what}: {res:?}");
            assert_clean(&mut dev, what);
            assert_eq!(at(&mut dev, &format!("/d/{to}")), Some(rec), "{what}");
            let left = names(&mut dev, &format!("/d/{to}"));
            assert!(left.iter().any(|(n, ns)| n == to && *ns != DOS_NAMESPACE), "{what}: {left:?}");
            assert_eq!(listing(&mut dev, "/d").iter().filter(|n| *n == to).count(), 1, "{what}");
        }
        // One name on Windows: sigma, small and capital.
        let mut dev = volume();
        folder(&mut dev, "d", fill);
        let rec = create_file_io(&mut dev, "/d", "a\u{3c3}.txt").unwrap();
        for replace in [false, true] {
            rename_replace_io(&mut dev, "/d/a\u{3c3}.txt", "A\u{3a3}.TXT", replace).unwrap();
            assert_eq!(at(&mut dev, "/d/a\u{3c3}.txt"), Some(rec));
            assert_eq!(names(&mut dev, "/d/a\u{3c3}.txt")[0].0, "A\u{3a3}.TXT", "replace {replace}");
            rename_io(&mut dev, "/d/A\u{3a3}.TXT", "a\u{3c3}.txt").unwrap();
        }
        // Two names on Windows, though Rust folds them together: a Cyrillic
        // pair newer than its table, and the final sigma, with sigma.
        for (one, two) in [("\u{525}", "\u{524}"), ("\u{3c2}", "\u{3c3}")] {
            let (a, b) = (format!("b{one}.txt"), format!("b{two}.txt"));
            let first = create_file_io(&mut dev, "/d", &a).unwrap();
            let second = create_file_io(&mut dev, "/d", &b).unwrap();
            assert!(rename_io(&mut dev, &format!("/d/{a}"), &b).is_err());
            assert_eq!(at(&mut dev, &format!("/d/{a}")), Some(first));
            assert_eq!(at(&mut dev, &format!("/d/{b}")), Some(second));
            unlink_io(&mut dev, &format!("/d/{b}")).unwrap();
            rename_io(&mut dev, &format!("/d/{a}"), &b).unwrap();
            assert_eq!(at(&mut dev, &format!("/d/{a}")), None);
            assert_eq!(at(&mut dev, &format!("/d/{b}")), Some(first));
        }
        assert_clean(&mut dev, "names Windows folds");
    }
}

/// Many renames across a folder with index blocks, each found again, and the
/// whole folder still clean.
#[test]
fn many_renames_keep_a_large_folder_whole() {
    let mut dev = volume();
    folder(&mut dev, "d", 90);
    for i in 0..90usize {
        let j = (i * 37) % 90;
        let pad = "y".repeat((i * 53) % 110);
        let to = format!("{}{j:03}{pad}", ["a", "f", "k", "z"][i % 4]);
        let rec = at(&mut dev, &format!("/d/{}", filler(j))).unwrap();
        rename_io(&mut dev, &format!("/d/{}", filler(j)), &to).unwrap();
        assert_eq!(at(&mut dev, &format!("/d/{to}")), Some(rec));
        assert_eq!(at(&mut dev, &format!("/d/{}", filler(j))), None);
    }
    assert_eq!(listing(&mut dev, "/d").iter().filter(|n| *n != "." && *n != "..").count(), 90);
    assert_clean(&mut dev, "after 90 renames");
}

/// The index layout a rename can change, at every write: a leaf so full that
/// the new name splits it, an entry in an interior node, and a name that is
/// the last of its block.
#[test]
fn no_failed_write_loses_a_name_when_the_index_changes_shape() {
    let (mut runs, mut lost, mut unclean) = (0, Vec::new(), Vec::new());
    let long = |i: usize| format!("n{i:03}{}", "x".repeat(180));
    let mut base = volume();
    mkdir_io(&mut base, "/", "d").unwrap();
    for i in 0..40 {
        create_file_io(&mut base, "/d", &long(i)).unwrap();
    }
    for i in 0..40 {
        let rec = at(&mut base, &format!("/d/{}", long(i))).unwrap();
        for new in [format!("n{:03}{}", (i + 17) % 40, "y".repeat(230)), format!("a{i}")] {
            let mut total = usize::MAX;
            for (for_good, only_count) in [(false, true), (false, false), (true, false)] {
                let last = if only_count { 1 } else { total };
                for fail_at in 1..=last {
                    let mut dev = Faults {
                        inner: base.clone(),
                        writes: 0,
                        fail_at: if only_count { usize::MAX } else { fail_at },
                        for_good,
                    };
                    let res = rename_io(&mut dev, &format!("/d/{}", long(i)), &new);
                    let mut vol = dev.inner;
                    let found = [long(i), new.clone()].map(|n| at(&mut vol, &format!("/d/{n}")) == Some(rec));
                    let case = format!("{i} to {}, write {fail_at}, for good {for_good}: {res:?}", &new[..new.len().min(4)]);
                    let others = (0..40).filter(|&j| j != i);
                    if found == [false, false] || others.clone().any(|j| at(&mut vol, &format!("/d/{}", long(j))).is_none()) {
                        lost.push(case.clone());
                    }
                    if only_count {
                        total = dev.writes;
                        res.unwrap();
                        assert_eq!(found, [false, true]);
                        assert_clean(&mut vol, &case);
                        continue;
                    }
                    runs += 1;
                    if !for_good {
                        let findings = crate::fsck::check_io(&mut vol).expect("check").findings;
                        if !findings.is_empty() {
                            unclean.push(format!("{case}: {findings:?}"));
                        }
                    }
                }
            }
        }
    }
    println!("{runs} failures injected; {} left a check finding", unclean.len());
    for u in &unclean {
        println!("  {u}");
    }
    assert!(unclean.is_empty());
    assert!(lost.is_empty(), "{} of {runs} lost a name:\n{}", lost.len(), lost.join("\n"));
}

/// On a volume with no free cluster, a rename the folder has no room for is
/// refused with the alias kept, and one that fits still works.
#[test]
fn a_full_volume_refuses_or_renames_whole() {
    let (mut done, mut refused) = (0, 0);
    for fill in [1, 2, 60] {
        let mut dev = volume();
        folder(&mut dev, "d", fill);
        let rec = make(&mut dev, "/d", "long name.txt", Some("LONGNA~1.TXT"), false);
        let bm = bitmap::locate_bitmap_io(&mut dev).unwrap();
        while let Some(lcn) = bitmap::find_free_run_io(&mut dev, &bm, 1, 0).unwrap() {
            bitmap::allocate_io(&mut dev, &bm, lcn, 1).unwrap();
        }
        let mut name = "long name.txt".to_string();
        for i in 0..12 {
            let new = format!("{}{i}{}", ["a", "f03", "z"][i % 3], "w".repeat(200 + i));
            let before = names(&mut dev, &format!("/d/{name}"));
            match rename_io(&mut dev, &format!("/d/{name}"), &new) {
                Ok(()) => {
                    done += 1;
                    name = new;
                }
                Err(_) => {
                    refused += 1;
                    assert_eq!(names(&mut dev, &format!("/d/{name}")), before);
                }
            }
            assert_eq!(at(&mut dev, &format!("/d/{name}")), Some(rec));
        }
    }
    println!("full volume: {done} renamed, {refused} refused");
    assert!(done > 0 && refused > 0);
}
