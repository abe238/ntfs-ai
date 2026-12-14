//! Independent check of an NTFS volume or image: walks every directory and
//! reads every file's $DATA with the pure-Rust `ntfs` crate, which shares no
//! code with libntfs-3g. Prints counts; exits nonzero on the first error.
//!
//!   cargo run --release --example walk -- [--no-data] <image-or-device>
//!
//! --no-data walks names and file records only (fast on a slow USB drive).
//! --largest also prints the directory with the most files and its first file.

use ntfs::{Ntfs, NtfsFile, NtfsReadSeek};
use std::fs::File;
use std::io::{BufReader, Read, Seek};

#[derive(Default)]
struct Counts {
    dirs: u64,
    files: u64,
    bytes: u64,
    largest: (u64, String, String), // (files, dir path, first file name)
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let before = args.len();
    args.retain(|a| a != "--no-data");
    let read_data = args.len() == before;
    let before = args.len();
    args.retain(|a| a != "--largest");
    let largest = args.len() != before;
    let path = args.first().expect("usage: walk [--no-data] <image-or-device>").clone();
    let mut fs = BufReader::with_capacity(1 << 20, File::open(&path).expect("open"));
    let mut ntfs = Ntfs::new(&mut fs).expect("boot sector");
    ntfs.read_upcase_table(&mut fs).expect("upcase table");
    let root = ntfs.root_directory(&mut fs).expect("root directory");
    let mut c = Counts::default();
    if let Err(e) = walk(&ntfs, &mut fs, &root, &mut c, "", read_data) {
        eprintln!("walk: ERROR after {} dirs, {} files: {e}", c.dirs, c.files);
        std::process::exit(1);
    }
    println!("walk: ok, {} directories, {} files, {} bytes read", c.dirs, c.files, c.bytes);
    if largest {
        println!("largest-dir: {}", c.largest.1);
        println!("largest-first-file: {}", c.largest.2);
        println!("largest-count: {}", c.largest.0);
    }
}

fn walk<T: Read + Seek>(ntfs: &Ntfs, fs: &mut T, dir: &NtfsFile, c: &mut Counts, path: &str, read_data: bool) -> Result<(), String> {
    let depth = if path.is_empty() { 0 } else { 1 };
    let mut here = 0u64;
    let mut first = String::new();
    let index = dir.directory_index(fs).map_err(|e| e.to_string())?;
    let mut iter = index.entries();
    while let Some(entry) = iter.next(fs) {
        let entry = entry.map_err(|e| e.to_string())?;
        let key = entry.key().ok_or("index entry without key")?.map_err(|e| e.to_string())?;
        if key.namespace() == ntfs::structured_values::NtfsFileNamespace::Dos {
            continue;
        }
        let rec = entry.file_reference().file_record_number();
        let name = key.name().to_string_lossy();
        if std::env::var_os("WALK_INDEX_ATTRS").is_some() {
            println!("index-attrs {path}/{name} {:#x}", key.file_attributes().bits());
        }
        if (depth == 0 && rec < 24) || name == "." {
            continue;
        }
        let file = entry.to_file(ntfs, fs).map_err(|e| e.to_string())?;
        if key.is_directory() {
            c.dirs += 1;
            walk(ntfs, fs, &file, c, &format!("{path}/{name}"), read_data)?;
        } else {
            c.files += 1;
            here += 1;
            if first.is_empty() {
                first = name.clone();
            }
            if !read_data {
                continue;
            }
            if let Some(item) = file.data(fs, "") {
                let item = item.map_err(|e| e.to_string())?;
                let attr = item.to_attribute().map_err(|e| e.to_string())?;
                let mut value = attr.value(fs).map_err(|e| e.to_string())?;
                if std::env::var_os("WALK_INDEX_SIZES").is_some() && key.data_size() != value.len() {
                    println!("index-size-mismatch {path}/{name} index={} real={}", key.data_size(), value.len());
                }
                // read only the first and last 64 KB: enough to resolve the run list
                let mut buf = vec![0u8; 1 << 16];
                let n = value.read(fs, &mut buf).map_err(|e| e.to_string())?;
                c.bytes += n as u64;
                let len = value.len();
                if len > (1 << 17) {
                    value.seek(fs, std::io::SeekFrom::Start(len - (1 << 16))).map_err(|e| e.to_string())?;
                    c.bytes += value.read(fs, &mut buf).map_err(|e| e.to_string())? as u64;
                }
            }
        }
    }
    if here > c.largest.0 {
        c.largest = (here, if path.is_empty() { "/".into() } else { path.to_string() }, first);
    }
    Ok(())
}
