# MacOS-NTFS-Writer

Write to NTFS drives on macOS. Free, open source, pure Rust, no kernel extension.

macOS reads NTFS but will not write to it. `ntfsw` fills that gap from the command line: copy files on
and off a Windows drive, make folders, rename, move and delete, straight from your Mac.

```sh
ntfsw ls   /dev/disk4s1 /Photos
ntfsw put  /dev/disk4s1 trip.mov /Videos/2024/trip.mov
ntfsw mv   /dev/disk4s1 /Videos/2024/trip.mov /Videos/Archive/trip.mov
ntfsw rm   /dev/disk4s1 /Downloads/old-installer.exe
```

## Why it is safe to point at a real drive

- **Every copy is verified.** `put` reads the file back from the drive and compares it byte for byte
  before it reports success.
- **It checks the volume before it writes.** A volume Windows left hibernated (including Fast Startup),
  marked dirty, or with work still in its journal is refused before a single byte is written, so a
  Windows session that later resumes never finds its disk changed underneath it.
- **It cannot hit the wrong drive.** Writes to a device need the volume's NTFS serial number, which
  follows the drive when disk numbers change after a replug. Drives you list in
  `~/.config/ntfsw/protected-volumes` are never written at all.
- **It never overwrites by accident.** Copying onto an existing name, removing a non-empty folder, and
  touching NTFS system files are refused.
- **Dry runs.** `--dry-run` opens the volume read-only and reports exactly what a command would do.

## Install

Download `ntfsw` for macOS (Apple silicon and Intel in one binary) or Linux from the
[releases page](https://github.com/abe238/MacOS-NTFS-Writer/releases), check it against its `.sha256`
file, and put it on your `PATH`. A binary downloaded with a browser is quarantined by macOS; clear that
with `xattr -d com.apple.quarantine ntfsw`.

Or build it from source with Rust installed:

```sh
git clone https://github.com/abe238/MacOS-NTFS-Writer
cd MacOS-NTFS-Writer
cargo build --release          # target/release/ntfsw
```

## Use

```sh
ntfsw info  <volume>                         # label, serial, size, free space, writable or not
ntfsw ls    <volume> [path] [-l]             # list a folder
ntfsw get   <volume> <ntfs-path> <local>     # copy a file off the drive
ntfsw put   <volume> <local> <ntfs-path>     # copy a file onto the drive, then verify it
ntfsw mkdir <volume> <ntfs-path>
ntfsw mv    <volume> <old> <new>             # rename or move, files and folders
ntfsw rm    <volume> <ntfs-path>             # a file or an empty folder
```

`<volume>` is an NTFS disk image or an unmounted partition. For a USB drive:

```sh
diskutil unmount /dev/disk4s1
sudo ntfsw info /dev/disk4s1                 # shows the serial
sudo ntfsw --allow-device --expect-serial <serial> put /dev/disk4s1 song.flac /Music/song.flac
```

Writes go through the block device (`/dev/diskNsM`); the raw `/dev/rdiskNsM` node is not used.

### Drives Windows did not shut down cleanly

Pull a drive out of a Windows PC without ejecting it and NTFS keeps the unfinished work in its journal.
Windows replays that journal the next time it mounts the drive. `ntfsw` does the same replay on your
Mac, with a safety net:

```sh
ntfsw check <volume>                              # read-only check of the volume's structures
ntfsw --dry-run replay-log <volume>               # how much the replay will write
ntfsw replay-log <volume> --undo replay.undo      # replay, saving every byte it overwrites
ntfsw undo-replay <volume> replay.undo            # put the volume back exactly as it was
```

After a replay, `ntfsw` checks that the drive holds exactly what it planned to write. The replay is
the same one Windows performs: on volumes Windows was cut off while writing to, every file comes back
identical to what Windows itself recovered. A volume marked dirty still wants Windows' `chkdsk /f`,
since that flag asks for a full repair pass.

### First time on a new drive

`scripts/real-drive-trial.sh` is a guided first run. It backs up the volume's metadata (reading only),
rehearses a full round of mkdir, copy, rename and delete on a copy of the drive's real structures, and
only then repeats it on the drive with a test file, checking the volume after each step. It finishes
with a timed write. `scripts/replay-log-trial.sh` does the same for a drive whose journal needs a
replay first.

## How it works

`ntfsw` is built on [rust-fs-ntfs](https://github.com/antimatter-studios/rust-fs-ntfs), a pure-Rust NTFS
engine, vendored in `vendor/rust-fs-ntfs`. This project adds the macOS device layer (disk sizes and
cache flushes on `/dev/disk*`), writing into fragmented free space, full support for Windows 8.3 short
names, folder moves, and the read-only safety checks; the changes are listed in
`vendor/rust-fs-ntfs.PATCHES.md`. File names are stored in the composed Unicode form Windows uses, so a
name typed on a Mac matches the same name typed on a PC.

A mount (FSKit or FUSE) can sit on top of the same core.

`put` copies and verifies in 8 MB chunks, so memory use does not grow with the file: a 4.4 GB copy
onto a copy of a real 500 GB drive's structures peaked at 30 MB. The copy is written under a temporary name,
`.ntfsw-partial-<number>`, and gets its real name only after it reads back identical, so a copy that
is cut off is easy to spot.

Current limit: a file that would be scattered into more than about 100 fragments is refused cleanly,
leaving nothing behind on the drive.

## Testing

```sh
git submodule update --init    # ntfs-3g sources, for the reference tools only
scripts/build-ntfsprogs.sh     # reference tools for the tests (mkntfs, ntfsfix, ntfsclone, ...)
cargo build --release --examples
cargo test --release
```

The tests keep 5% of the disk that holds the temp folder free: they refuse to start below that, and
stop any image restore that would bring free space under it. Set `NTFSW_TEST_FREE_PCT` to another
percentage, or 0 to turn the floor off.

Every test builds a fresh NTFS volume, runs the real `ntfsw` binary against it, and after each step
checks the volume four independent ways:

1. `ntfsfix -n`, the ntfs-3g project's checker;
2. `ntfsresize --info`, which rebuilds cluster allocation from every file and compares it with the
   volume's bitmap;
3. a second, independent NTFS parser (the `ntfs` crate) that walks every folder and compares every file
   with what the test expects;
4. a name check: every folder entry against every file's names, link counts and 8.3 partners.

The suite covers Unicode names, a 3,000-file folder, a full and then fragmented volume, free space
split into single clusters, 512-byte clusters, Windows 8.3 names, folder moves, hibernated and dirty
volumes, and journal replay on a volume Windows itself wrote (`tests/fixtures`). One test damages
volumes on purpose to prove the checks catch it.

On real hardware, the guided first run has passed end to end on two USB drives: a 2 TB drive formatted
at the factory, on macOS, and a 500 GB drive Windows had used for years, on Linux, after Windows
`chkdsk` repaired it. Each run did a rehearsal, then copy, verify, rename and delete on the drive
itself, then a timed 128 MB write, with every check clean afterward.

Real volumes keep the check honest too. When the read-only check stops a trial, the script saves the
volume's metadata (reading only). If Windows `chkdsk` passes that volume, the file goes into a private
corpus folder outside the repository (`~/ntfsw-trials/corpus`, or `NTFSW_CORPUS`), and the test
`chkdsk_passed_corpus_checks_clean` requires `ntfsw check` to pass every volume there from then on.

The ntfs-3g tools serve only as an outside referee in the tests. They are not part of `ntfsw`.

## License

`ntfsw` is licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option. The vendored rust-fs-ntfs engine uses the same terms (its license files are in
`vendor/rust-fs-ntfs`).

Unless you explicitly state otherwise, any contribution you submit for inclusion in this project, as
defined in the Apache-2.0 license, is dual licensed as above, without any additional terms or
conditions.

Test tooling only: the ntfs-3g submodule (`vendor/ntfs-3g`) and the test helper
`tests/tools/ntfs-set-dosname.c`, which links it, are GPL-2.0-or-later (see
[tests/tools/COPYING](tests/tools/COPYING)). They build the reference checkers for the test suite and
are never linked into `ntfsw`.
