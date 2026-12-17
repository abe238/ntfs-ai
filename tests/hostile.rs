//! A drive is untrusted: whatever its bytes say, a command that reads it ends
//! with an answer or a plain error. Small valid images get a few bytes changed
//! in the boot sector, the first file records, the index blocks and the log,
//! and every reading command runs on each. The seeds are fixed; a failure names
//! its seed, and `NTFS_AI_RANDOM_CASES=<first seed>,<how many>` runs others.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SECONDS: u32 = 20;
const MOST_MEMORY: i64 = 400 << 20;

fn bin() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ntfs-ai"));
    c.stdin(Stdio::null());
    c
}

/// Numbers from a seed (splitmix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

struct Base {
    path: PathBuf,
    /// Places to change, by kind, each of them bytes that are in use.
    places: Vec<Vec<(usize, Vec<u8>)>>,
    file: &'static str,
}

fn base(path: PathBuf, file: &'static str) -> Base {
    let image = std::fs::read(&path).unwrap();
    let num = |at: usize, n: usize| image[at..at + n].iter().rev().fold(0usize, |v, b| v << 8 | usize::from(*b));
    let cluster = num(0x0B, 2) * num(0x0D, 1);
    let record = match image[0x40] as i8 {
        clusters @ 1.. => clusters as usize * cluster,
        exponent => 1 << -exponent,
    };
    let mft = num(0x30, 8) * cluster;
    let piece = |at: usize, len: usize| (at, image[at..at + len].to_vec());
    let pages = |magic: &[u8], most: usize| -> Vec<_> {
        (0..image.len() / 4096).map(|i| i * 4096).filter(|&at| image[at..].starts_with(magic)).take(most).map(|at| piece(at, 4096)).collect()
    };
    // The newest pages of the log: what a replay reads.
    let mut log = pages(b"RCRD", usize::MAX);
    log.sort_by_key(|(at, _)| std::cmp::Reverse(num(at + 8, 8)));
    log.truncate(100);
    log.extend(pages(b"RSTR", 2));
    let records = (0..40).map(|i| piece(mft + i * record, record)).filter(|(_, b)| b.starts_with(b"FILE")).collect();
    let places = vec![vec![piece(0, 0x54)], records, pages(b"INDX", 100), log];
    assert!(places.iter().all(|p| !p.is_empty()), "{}: a kind of place is missing", path.display());
    Base { path, places, file }
}

/// The changes one seed makes: where, and what is there instead.
fn changes(base: &Base, rng: &mut Rng) -> Vec<(u64, Vec<u8>)> {
    (0..1 + rng.below(4))
        .map(|_| {
            let kind = &base.places[rng.below(base.places.len())];
            let (at, held) = &kind[rng.below(kind.len())];
            // Most of a record is zeros no reader looks at.
            let mut off = rng.below(held.len());
            for _ in 0..40 {
                if held[off] != 0 {
                    break;
                }
                off = rng.below(held.len());
            }
            let width = [1, 2, 4, 8][rng.below(4)];
            let off = off / width * width;
            let value = match rng.below(6) {
                0 => 0,
                1 => u64::MAX,
                2 => 1 << rng.below(64),
                3 => (1u64 << rng.below(64)).wrapping_sub(1),
                _ => rng.next(),
            };
            let len = width.min(held.len() - off);
            (*at as u64 + off as u64, value.to_le_bytes()[..len].to_vec())
        })
        .collect()
}

/// Run one command, and say what it did that no command may.
fn run(args: &[&str], home: &Path) -> Option<String> {
    let mut command = bin();
    // A panic leaves a note at home for the next run: not in the user's.
    command.env("HOME", home).args(args).stdout(Stdio::null()).stderr(Stdio::piped());
    // SAFETY: `alarm` is async-signal-safe. It ends a command that hangs.
    unsafe {
        command.pre_exec(|| {
            libc::alarm(SECONDS);
            Ok(())
        });
    }
    #[allow(clippy::zombie_processes)] // waited for below, with its memory use
    let mut child = command.spawn().unwrap();
    let mut said = String::new();
    child.stderr.take().unwrap().read_to_string(&mut said).unwrap_or(0);
    let (mut status, mut used) = (0, std::mem::MaybeUninit::<libc::rusage>::zeroed());
    // SAFETY: the child is ours and not waited for yet; both pointers are live.
    let used = unsafe {
        assert_eq!(libc::wait4(child.id() as i32, &mut status, 0, used.as_mut_ptr()), child.id() as i32);
        used.assume_init()
    };
    let status = std::process::ExitStatus::from_raw(status);
    let memory = used.ru_maxrss * if cfg!(target_os = "macos") { 1 } else { 1024 };
    let bad = match (status.code(), status.signal()) {
        (_, Some(libc::SIGALRM)) => format!("ran for over {SECONDS} seconds"),
        (_, Some(signal)) => format!("ended by signal {signal}"),
        (Some(101), _) => "panicked".into(),
        _ if memory > MOST_MEMORY => format!("held {} MiB", memory >> 20),
        _ => return None,
    };
    let said: Vec<&str> = said.lines().filter(|l| !l.is_empty()).take(3).collect();
    Some(format!("{bad}: {}", said.join(" / ")))
}

fn cases(base: &Base, seeds: impl Iterator<Item = u64>, dir: &Path, worker: usize) -> Vec<String> {
    let copy = dir.join(format!("case{worker}.img"));
    let out = dir.join(format!("out{worker}"));
    std::fs::copy(&base.path, &copy).unwrap();
    let mut image = File::options().read(true).write(true).open(&copy).unwrap();
    let (vol, out) = (copy.to_str().unwrap(), out.to_str().unwrap());
    let mut bad = Vec::new();
    for seed in seeds {
        let mut undo = Vec::new();
        for (at, bytes) in changes(base, &mut Rng(seed)) {
            let mut held = vec![0; bytes.len()];
            image.seek(SeekFrom::Start(at)).unwrap();
            image.read_exact(&mut held).unwrap();
            undo.push((at, held));
            image.seek(SeekFrom::Start(at)).unwrap();
            image.write_all(&bytes).unwrap();
        }
        for args in [
            &["info", vol][..],
            &["check", vol],
            &["ls", vol, "/"],
            &["find", vol, "/"],
            &["get", vol, base.file, out],
            &["changes", vol],
            &["--dry-run", "replay-log", vol],
        ] {
            if let Some(what) = run(args, dir) {
                bad.push(format!("seed {seed} on {}: {}: {what}", base.path.display(), args.join(" ")));
            }
            std::fs::remove_file(out).ok();
        }
        for (at, held) in undo.iter().rev() {
            image.seek(SeekFrom::Start(*at)).unwrap();
            image.write_all(held).unwrap();
        }
    }
    bad
}

/// The Windows volume with work left in its log.
fn unpack_windows(to: &Path) {
    let gz = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/windows-interrupted-1.img.gz");
    assert!(Command::new("gunzip").arg("-c").arg(gz).stdout(File::create(to).unwrap()).status().unwrap().success());
}

/// A log that names a cluster the device has and the volume does not: what
/// lies past the volume is another's, and a replay wrote there.
#[test]
fn a_replay_writes_nothing_past_the_volume() {
    let dir = std::env::temp_dir().join(format!("ntfs-ai-hostile-past-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (vol, undo) = (dir.join("v.img"), dir.join("undo.bin"));
    unpack_windows(&vol);
    let mut image = std::fs::read(&vol).unwrap();
    // The volume ends at cluster 12,000, after all it has in use here, and the
    // page of $Bitmap at cluster 10,830 is said to be at cluster 20,000.
    image[0x28..0x30].copy_from_slice(&(12_000u64 * 8).to_le_bytes());
    let log = image.chunks(4096).position(|page| page.starts_with(b"RSTR")).unwrap() * 4096;
    let mut named = 0;
    for at in (log..log + (2 << 20)).step_by(8) {
        // Six bytes: the last two may be a sector's check value.
        if image[at..at + 6] == 10_830u64.to_le_bytes()[..6] {
            image[at..at + 6].copy_from_slice(&20_000u64.to_le_bytes()[..6]);
            named += 1;
        }
    }
    assert!(named > 200, "{named}");
    std::fs::write(&vol, &image).unwrap();
    let serial = format!("{:016X}", u64::from_le_bytes(image[0x48..0x50].try_into().unwrap()));
    let args = ["replay-log", vol.to_str().unwrap(), "--expect-serial", &serial, "--undo", undo.to_str().unwrap()];
    let done = bin().env("HOME", &dir).args(args).output().unwrap();
    let said = String::from_utf8_lossy(&done.stderr).into_owned();
    let same = std::fs::read(&vol).unwrap() == image;
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(same, "the image was written to: {said}");
    assert!(!done.status.success() && said.contains("on a volume of 49152000 bytes"), "{said}");
}

#[test]
fn a_damaged_volume_gets_an_answer_or_an_error() {
    let dir = std::env::temp_dir().join(format!("ntfs-ai-hostile-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // One Windows left with work in its log, and one of ours with a folder
    // too large for its record.
    let windows = dir.join("windows.img");
    unpack_windows(&windows);
    let ours = dir.join("ours.img");
    File::create(&ours).unwrap().set_len(16 << 20).unwrap();
    std::fs::write(dir.join("data"), [7; 20_000]).unwrap();
    let mut plan = format!("mkdir /folder\nput {} /folder/data\n", dir.join("data").display());
    for i in 0..60 {
        plan += &format!("mkdir \"/folder/a name long enough to fill the block {i}\"\n");
    }
    std::fs::write(dir.join("plan"), plan).unwrap();
    for args in [vec!["format", ours.to_str().unwrap()], vec!["batch", ours.to_str().unwrap(), dir.join("plan").to_str().unwrap()]] {
        let done = bin().env("HOME", &dir).args(&args).output().unwrap();
        assert!(done.status.success(), "{args:?}: {}", String::from_utf8_lossy(&done.stderr));
    }
    // And the Windows one again with its log replayed, so that its files show.
    let replayed = dir.join("replayed.img");
    std::fs::copy(&windows, &replayed).unwrap();
    let mut serial = [0; 8];
    std::os::unix::fs::FileExt::read_exact_at(&File::open(&replayed).unwrap(), &mut serial, 0x48).unwrap();
    let serial = format!("{:016X}", u64::from_le_bytes(serial));
    let undo = dir.join("undo.bin");
    let args = ["replay-log", replayed.to_str().unwrap(), "--expect-serial", &serial, "--undo", undo.to_str().unwrap()];
    assert!(bin().env("HOME", &dir).args(args).output().unwrap().status.success());
    let bases = [base(windows, "/nothing"), base(ours, "/folder/data"), base(replayed, "/d000/f0000064.bin")];

    let (first, count) = match std::env::var("NTFS_AI_RANDOM_CASES") {
        Ok(v) => v.split_once(',').map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap())).expect("<first seed>,<how many>"),
        Err(_) => (1, 300u64),
    };
    const WORKERS: usize = 6;
    let bad: Vec<String> = std::thread::scope(|s| {
        let work: Vec<_> = (0..WORKERS)
            .map(|w| {
                let (dir, base) = (&dir, &bases[w % bases.len()]);
                s.spawn(move || cases(base, (first..first + count).skip(w).step_by(WORKERS), dir, w))
            })
            .collect();
        work.into_iter().flat_map(|w| w.join().unwrap()).collect()
    });
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(bad.is_empty(), "{} of {count} cases:\n{}", bad.len(), bad.join("\n"));
}
