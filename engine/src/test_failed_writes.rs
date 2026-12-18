//! A write that fails, or that lands although the drive said it failed, never
//! leaves two files in the same clusters or the same record, and never leaves
//! a file without its old or its new content. [MacOS-NTFS-Writer patch 17]

use super::*;
use crate::mkfs::format_filesystem;
use crate::test_image::ScratchVolume;

const SIZE: u64 = 8 * 1024 * 1024;

/// How the drive fails, at write or flush number `at`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// The write is lost and says so.
    Lost,
    /// The write lands, and is reported as failed all the same.
    Landed,
    /// The flush fails.
    Flush,
    /// That write and everything after it fails: a pulled drive.
    Gone,
}

struct Faults {
    inner: ScratchVolume,
    fault: Fault,
    at: usize,
    writes: usize,
    syncs: usize,
}

impl BlockIo for Faults {
    fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), String> {
        self.inner.read_exact_at(offset, buf)
    }
    fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), String> {
        self.writes += 1;
        match self.fault {
            Fault::Lost if self.writes == self.at => {}
            Fault::Gone if self.writes >= self.at => {}
            Fault::Landed if self.writes == self.at => self.inner.write_all_at(offset, buf)?,
            _ => return self.inner.write_all_at(offset, buf),
        }
        Err(format!("injected failure of write {}", self.writes))
    }
    fn size(&self) -> u64 {
        self.inner.size()
    }
    fn sync(&mut self) -> Result<(), String> {
        self.syncs += 1;
        if (self.fault == Fault::Flush && self.syncs == self.at)
            || (self.fault == Fault::Gone && self.writes >= self.at)
        {
            return Err("injected failure of a flush".into());
        }
        Ok(())
    }
}

fn volume() -> ScratchVolume {
    let mut dev = ScratchVolume::new("failed-writes", SIZE);
    format_filesystem(&mut dev, SIZE, 4096, 1024, Some("WRITES"), Some(7)).expect("format");
    dev
}

fn pattern(seed: u8, len: usize) -> Vec<u8> {
    (0..len).map(|i| (i / 512) as u8 ^ (i as u8) ^ seed.wrapping_mul(37)).collect()
}

fn content(dev: &mut impl BlockIo, path: &str) -> Option<Vec<u8>> {
    let rec = resolve_path_to_record_number_io(dev, path).ok()?;
    crate::read::read_attribute_value(dev, rec, AttrType::Data, None).ok()
}

/// Two allocations in clusters nothing else has: take every cluster the volume
/// says is free, in many files, and see that no file there before changed.
fn fill_the_rest(dev: &mut ScratchVolume) {
    for i in 0..40 {
        let name = format!("fill{i}");
        create_file_io(dev, "/", &name).expect("a create after the failure");
        let len = if i < 20 { 4096 } else { 300_000 };
        match write_file_contents_io(dev, &format!("/{name}"), &vec![0xEE; len]) {
            Ok(_) => {}
            Err(e) if e.kind() == crate::error::Kind::NoSpace => break,
            Err(e) => panic!("a save after the failure: {e}"),
        }
    }
}

type Op = fn(&mut Faults) -> Result<(), Error>;

/// Run `op` on copies of `base` with every write and flush failing in turn.
/// `allowed` says whether what `/f` holds afterwards is whole.
fn sweep(what: &str, base: &ScratchVolume, op: Op, allowed: &dyn Fn(Option<&[u8]>) -> bool) {
    sweep_file("/f", what, base, op, allowed);
}

fn sweep_file(path: &str, what: &str, base: &ScratchVolume, op: Op, allowed: &dyn Fn(Option<&[u8]>) -> bool) {
    let run = |fault, at| {
        let mut dev = Faults {
            inner: base.clone(),
            fault,
            at,
            writes: 0,
            syncs: 0,
        };
        let res = op(&mut dev);
        (res, dev)
    };
    let (res, good) = run(Fault::Lost, usize::MAX);
    res.unwrap_or_else(|e| panic!("{what}: {e}"));
    let (writes, syncs) = (good.writes, good.syncs);
    let others: Vec<_> = ["/a", "/z"].into_iter().map(|p| (p, content(&mut base.clone(), p))).collect();
    let (mut bad, mut notes) = (Vec::new(), std::collections::BTreeMap::new());
    for fault in [Fault::Lost, Fault::Landed, Fault::Flush, Fault::Gone] {
        for at in 1..=if fault == Fault::Flush { syncs } else { writes } {
            let (res, dev) = run(fault, at);
            let case = format!("{what}, {fault:?} {at}: {:?}", res.as_ref().map_err(|e| e.to_string()));
            let mut vol = dev.inner;
            let held = content(&mut vol, path);
            if !allowed(held.as_deref()) {
                bad.push(format!("{case}: {path} holds {:?} bytes", held.as_ref().map(Vec::len)));
            }
            for f in crate::fsck::check_io(&mut vol).expect("check").findings {
                let f = format!("{f:?}");
                if f.starts_with("ClustersInUseMarkedFree") {
                    bad.push(format!("{case}: {f}"));
                }
                *notes.entry(f.split([' ', '{', '(']).next().unwrap().to_string()).or_insert(0) += 1;
            }
            fill_the_rest(&mut vol);
            let now = content(&mut vol, path);
            if now != held {
                bad.push(format!("{case}: {path} changed when other files were written"));
            }
            for (p, was) in &others {
                if content(&mut vol, p) != *was {
                    bad.push(format!("{case}: {p} changed"));
                }
            }
        }
    }
    println!("{what}: {writes} writes, {syncs} flushes; findings {notes:?}");
    assert!(bad.is_empty(), "{}:\n{}", bad.len(), bad.join("\n"));
}

/// `/a` and `/z` stand by; `/f` starts as `content`, or is not there.
fn base(start: Option<&[u8]>) -> ScratchVolume {
    let mut dev = volume();
    for (name, data) in [("a", pattern(1, 9000)), ("z", pattern(2, 300))] {
        create_file_io(&mut dev, "/", name).unwrap();
        write_file_contents_io(&mut dev, &format!("/{name}"), &data).unwrap();
    }
    if let Some(data) = start {
        create_file_io(&mut dev, "/", "f").unwrap();
        write_file_contents_io(&mut dev, "/f", data).unwrap();
    }
    dev
}

/// `now` is `old`, or `old` with `new` partly written over it, and never
/// shorter than it was: every byte is the old one, the new one, or a zero past
/// the old end.
fn old_or_new(old: Vec<u8>, new: Vec<u8>) -> impl Fn(Option<&[u8]>) -> bool {
    move |now| {
        now.is_some_and(|now| {
            now.len() >= old.len().min(new.len())
                && now.len() <= old.len().max(new.len())
                && now.iter().enumerate().all(|(i, b)| {
                    old.get(i) == Some(b) || new.get(i) == Some(b) || (i >= old.len() && *b == 0)
                })
        })
    }
}

#[test]
fn creating_a_file_or_a_folder() {
    let empty = |now: Option<&[u8]>| now.is_none_or(|n| n.is_empty());
    sweep("create", &base(None), |d| create_file_io(d, "/", "f").map(drop), &empty);
    let mut small = base(None);
    mkdir_io(&mut small, "/", "d").unwrap();
    sweep_file("/d/f", "create in a small folder", &small, |d| create_file_io(d, "/d", "f").map(drop), &empty);
    sweep("mkdir", &base(None), |d| mkdir_io(d, "/", "g").map(drop), &empty);
}

#[test]
fn saving_over_a_file() {
    for (what, old, new, op) in [
        ("small over small", 300, 200, (|d: &mut Faults| write_file_contents_io(d, "/f", &pattern(9, 200)).map(drop)) as Op),
        ("large over small", 300, 50_000, |d| write_file_contents_io(d, "/f", &pattern(9, 50_000)).map(drop)),
        ("same size", 50_000, 50_000, |d| write_file_contents_io(d, "/f", &pattern(9, 50_000)).map(drop)),
        ("larger", 50_000, 90_000, |d| write_file_contents_io(d, "/f", &pattern(9, 90_000)).map(drop)),
        ("first large save of an empty file", 0, 90_000, |d| write_file_contents_io(d, "/f", &pattern(9, 90_000)).map(drop)),
    ] {
        let (old, new) = (pattern(8, old), pattern(9, new));
        sweep(what, &base(Some(&old)), op, &old_or_new(old.clone(), new));
    }
}

/// `/f`, with `clusters` clusters in as many pieces as its full record can
/// name, so that the next grow of it is refused for want of room there.
fn in_pieces() -> (ScratchVolume, Vec<u8>) {
    let mut dev = base(Some(&pattern(8, 4096)));
    for i in 0..8 {
        write_named_stream_io(&mut dev, "/f", &format!("s{i}"), &pattern(i, 64)).unwrap();
        let rec = resolve_path_to_record_number_io(&mut dev, "/f").unwrap();
        let (_, record) = read_mft_record_io(&mut dev, rec).unwrap();
        if u32::from_le_bytes(record[0x18..0x1C].try_into().unwrap()) > 1024 - 120 {
            break;
        }
    }
    let rec = resolve_path_to_record_number_io(&mut dev, "/f").unwrap();
    let bm = bitmap::locate_bitmap_io(&mut dev).unwrap();
    for clusters in 2.. {
        let (_, record) = read_mft_record_io(&mut dev, rec).unwrap();
        assert!(attr_io::find_attribute(&record, AttrType::AttributeList, None).is_none());
        let (lcn, n) = *nonresident_runs(&record).unwrap().last().unwrap();
        let _ = bitmap::allocate_io(&mut dev, &bm, lcn + n, 1);
        match grow_nonresident_io(&mut dev, "/f", clusters * 4096) {
            Ok(_) => {}
            Err(e) if e.contains(MAPPING_CAPACITY_EXCEEDED) => {
                let data = pattern(8, (clusters as usize - 1) * 4096);
                write_at_io(&mut dev, "/f", 0, &data).unwrap();
                return (dev, data);
            }
            Err(e) => panic!("{e}"),
        }
    }
    unreachable!()
}

/// A save too long for the pieces the record can name: the file used to be
/// emptied to try again, and stayed empty when that failed too.
#[test]
fn a_save_that_needs_one_run_keeps_the_old_content_until_it_is_whole() {
    let (dev, old) = in_pieces();
    let new = pattern(9, old.len() + 4096);
    println!("{} bytes in pieces", old.len());
    let op: Op = |d| {
        let len = content(d, "/f").unwrap().len() + 4096;
        replace_file_contents_io(d, "/f", &pattern(9, len)).map(drop)
    };
    // All of the old or all of the new: it is swapped in one write.
    let whole = |now: Option<&[u8]>| now == Some(&old) || now == Some(&new);
    sweep("in pieces", &dev, op, &whole);
    let mut dev = dev;
    let free = |dev: &mut ScratchVolume| {
        let bm = bitmap::locate_bitmap_io(dev).unwrap();
        bitmap::count_free_io(dev, &bm).unwrap()
    };
    let (mut roomy, before) = (dev.clone(), free(&mut dev));
    replace_file_contents_io(&mut roomy, "/f", &new).unwrap();
    assert_eq!(content(&mut roomy, "/f").unwrap(), new);
    assert_eq!(free(&mut roomy), before - 1);
    // No run long enough: refused, and nothing lost.
    let bm = bitmap::locate_bitmap_io(&mut dev).unwrap();
    while let Some(lcn) = bitmap::find_free_run_io(&mut dev, &bm, 2, 0).unwrap() {
        bitmap::allocate_io(&mut dev, &bm, lcn, 1).unwrap();
    }
    let e = replace_file_contents_io(&mut dev, "/f", &new).unwrap_err();
    assert_eq!(e.kind(), crate::error::Kind::NoSpace, "{e}");
    assert_eq!(content(&mut dev, "/f").unwrap(), old, "{e}");
}

/// A small file made very long does not hold its whole new length in memory,
/// and one longer than the volume is refused at once.
#[test]
fn a_small_file_grows_without_writing_its_new_length() {
    let mut dev = Faults {
        inner: base(Some(&pattern(8, 300))),
        fault: Fault::Lost,
        at: usize::MAX,
        writes: 0,
        syncs: 0,
    };
    let e = grow_nonresident_io(&mut dev, "/f", 1 << 45).unwrap_err();
    assert_eq!(e.kind(), crate::error::Kind::NoSpace, "{e}");
    assert_eq!(content(&mut dev, "/f").unwrap(), pattern(8, 300));
    grow_nonresident_io(&mut dev, "/f", 1 << 20).unwrap();
    let mut want = pattern(8, 300);
    want.resize(1 << 20, 0);
    assert_eq!(content(&mut dev, "/f").unwrap(), want);
    let rec = resolve_path_to_record_number_io(&mut dev, "/f").unwrap();
    let (_, record) = read_mft_record_io(&mut dev, rec).unwrap();
    let data = attr_io::find_attribute(&record, AttrType::Data, None).unwrap();
    let at = data.attr_offset + NONRES_INITIALIZED_LENGTH;
    assert_eq!(u64::from_le_bytes(record[at..at + 8].try_into().unwrap()), 300);
}

/// A file whose attributes take several records: its list of them is written
/// first, over the old one when that is in clusters of its own.
#[test]
fn changing_a_file_with_a_list_of_attributes() {
    let mut dev = base(Some(&pattern(8, 9000)));
    let mut in_clusters = false;
    for i in 0..400 {
        let stream = format!("stream number {i}");
        write_named_stream_io(&mut dev, "/f", &stream, &pattern(i as u8, 100)).unwrap();
        let rec = resolve_path_to_record_number_io(&mut dev, "/f").unwrap();
        let (_, record) = read_mft_record_io(&mut dev, rec).unwrap();
        if let Some(list) = attr_io::find_attribute(&record, AttrType::AttributeList, None) {
            if !list.is_resident {
                in_clusters = true;
                break;
            }
            if i % 8 == 0 {
                let op: Op = |d| write_named_stream_io(d, "/f", "new", &pattern(3, 300)).map(drop);
                let old = |now: Option<&[u8]>| now == Some(&pattern(8, 9000));
                sweep("new stream, list in the record", &dev, op, &old);
            }
        }
    }
    assert!(in_clusters);
    let ops: [(&str, Op); 4] = [
        ("new stream", |d| write_named_stream_io(d, "/f", "new", &pattern(3, 300)).map(drop)),
        ("new long stream", |d| write_named_stream_io(d, "/f", "new", &pattern(3, 30_000)).map(drop)),
        ("new name", |d| link_io(d, "/f", "/", "another name of the file").map(drop)),
        ("stream gone", |d| delete_named_stream_io(d, "/f", "stream number 7").map(drop)),
    ];
    let old = |now: Option<&[u8]>| now == Some(&pattern(8, 9000));
    for (what, op) in ops {
        sweep(what, &dev, op, &old);
    }
    let op: Op = |d| replace_file_contents_io(d, "/f", &pattern(9, 50_000)).map(drop);
    sweep("larger", &dev, op, &old_or_new(pattern(8, 9000), pattern(9, 50_000)));
}

#[test]
fn growing_a_file() {
    let old = pattern(8, 50_000);
    let mut longer = old.clone();
    longer.resize(200_000, 0);
    sweep(
        "grow in clusters",
        &base(Some(&old)),
        |d| grow_nonresident_io(d, "/f", 200_000).map(drop),
        &old_or_new(old.clone(), longer),
    );
    let old = pattern(8, 300);
    let mut longer = old.clone();
    longer.resize(200_000, 0);
    sweep(
        "grow from the record",
        &base(Some(&old)),
        |d| grow_nonresident_io(d, "/f", 200_000).map(drop),
        &old_or_new(old.clone(), longer),
    );
}

#[test]
fn saving_a_sparse_file_or_a_stream() {
    let old = pattern(8, 300);
    sweep(
        "stream",
        &base(Some(&old)),
        |d| write_named_stream_io(d, "/f", "s", &pattern(9, 20_000)).map(drop),
        &old_or_new(old.clone(), old.clone()),
    );
    let mut holes = pattern(9, 70_000);
    holes.extend(vec![0; 200_000]);
    holes.extend(pattern(9, 70_000));
    sweep(
        "sparse",
        &base(Some(&old)),
        |d| {
            let mut data = pattern(9, 70_000);
            data.extend(vec![0; 200_000]);
            data.extend(pattern(9, 70_000));
            write_sparse_file_io(d, "/f", &data)
        },
        &old_or_new(old.clone(), holes),
    );
}

/// The create that needs more records than `$MFT` has.
#[test]
fn growing_the_mft() {
    let mut dev = base(None);
    for i in 0.. {
        let mbm = crate::mft_bitmap::locate_io(&mut dev).unwrap();
        if crate::mft_bitmap::find_free_record_io(&mut dev, &mbm, 24).unwrap().is_none_or(|n| n < 24) {
            break;
        }
        create_file_io(&mut dev, "/", &format!("n{i}")).unwrap();
    }
    let empty = |now: Option<&[u8]>| now.is_none_or(|n| n.is_empty());
    sweep("create that grows $MFT", &dev, |d| create_file_io(d, "/", "f").map(drop), &empty);
}

/// The create that needs more records than `$MFT:$Bitmap` has bits for.
/// [MacOS-NTFS-Writer patch 22]
#[test]
fn growing_the_bitmap_of_the_mft() {
    let dev = crate::mft_bitmap::tests::just_before_the_bitmap_grows();
    let empty = |now: Option<&[u8]>| now.is_none_or(|n| n.is_empty());
    sweep("create that grows $MFT:$Bitmap", &dev, |d| create_file_io(d, "/", "f").map(drop), &empty);
}

/// A bitmap that calls a file's record free must not cost that file. [MacOS-NTFS-Writer patch 24]
#[test]
fn a_record_in_use_is_not_given_away() {
    let mut dev = volume();
    create_file_io(&mut dev, "/", "keep").unwrap();
    write_file_contents_io(&mut dev, "/keep", &pattern(3, 9000)).unwrap();
    let rec = resolve_path_to_record_number_io(&mut dev, "/keep").unwrap();
    let bm = crate::mft_bitmap::locate_io(&mut dev).unwrap();
    crate::mft_bitmap::free_io(&mut dev, &bm, rec).unwrap();
    let error = create_file_io(&mut dev, "/", "new").unwrap_err();
    assert!(error.contains("which holds a file"), "{error}");
    assert_eq!(content(&mut dev, "/keep").unwrap(), pattern(3, 9000));
    assert!(resolve_path_to_record_number_io(&mut dev, "/new").is_err());
    // A record whose file was deleted is given again.
    crate::mft_bitmap::allocate_io(&mut dev, &bm, rec).unwrap();
    unlink_io(&mut dev, "/keep").unwrap();
    create_file_io(&mut dev, "/", "new").unwrap();
    assert_eq!(resolve_path_to_record_number_io(&mut dev, "/new").unwrap(), rec);
}

/// [MacOS-NTFS-Writer patch 25]
#[test]
fn a_huge_file_in_many_pieces_is_not_read_into_memory() {
    let mut dev = volume();
    create_file_io(&mut dev, "/", "f").unwrap();
    let rec = resolve_path_to_record_number_io(&mut dev, "/f").unwrap();
    refuse_large_listed_io(&mut dev, rec, MAX_LISTED).unwrap();
    let error = refuse_large_listed_io(&mut dev, rec, MAX_LISTED + 1).unwrap_err();
    assert!(error.contains("too many pieces"), "{error}");
}

/// Growing went by the runs in the base record, which may be the first of several parts. And what
/// is too long to be written to is not made that long either. [MacOS-NTFS-Writer patch 25]
#[test]
fn a_file_with_a_list_grows_through_it_or_not_at_all() {
    let mut dev = volume();
    create_file_io(&mut dev, "/", "f").unwrap();
    let mut want = pattern(8, 100_000);
    write_file_contents_io(&mut dev, "/f", &want).unwrap();
    for i in 0..12 {
        write_named_stream_io(&mut dev, "/f", &format!("stream number {i}"), &pattern(i, 100)).unwrap();
    }
    let rec = resolve_path_to_record_number_io(&mut dev, "/f").unwrap();
    assert!(listed_regular_file_io(&mut dev, rec).unwrap());
    for more in [1, 5000, 300_000] {
        want.resize(want.len() + more, 0);
        grow_nonresident_io(&mut dev, "/f", want.len() as u64).unwrap();
        assert!(content(&mut dev, "/f").unwrap() == want, "{more} more bytes");
        write_at_io(&mut dev, "/f", want.len() as u64 - 1, b"x").unwrap();
        *want.last_mut().unwrap() = b'x';
        assert!(content(&mut dev, "/f").unwrap() == want);
    }
    let error = grow_nonresident_io(&mut dev, "/f", MAX_LISTED + 1).unwrap_err();
    assert!(error.contains("too many pieces"), "{error}");
    assert!(content(&mut dev, "/f").unwrap() == want);
    let found = crate::fsck::check_io(&mut dev).unwrap().findings;
    assert!(found.is_empty(), "{found:?}");
}
