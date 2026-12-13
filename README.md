# MacOS-NTFS-Writer

Free read-write access to NTFS volumes on macOS, from the command line.

Status: early development. Do not use it on a drive whose data exists nowhere else.

## Approach

macOS mounts NTFS read-only. This project writes to NTFS from user space, with no kernel extension:

- A Rust command-line tool (`ntfsw`) opens an NTFS volume from a disk image file or a device
  (`/dev/diskNsM`, volume unmounted) and runs one operation: list, copy out, copy in, mkdir, remove, move.
- Everything is pure Rust. The NTFS engine is [rust-fs-ntfs](https://github.com/antimatter-studios/rust-fs-ntfs)
  (MIT OR Apache-2.0), vendored in `vendor/rust-fs-ntfs` with local fixes listed in
  `vendor/rust-fs-ntfs.PATCHES.md` (writing into scattered free space, files and folders with DOS 8.3
  names, moving folders, disk devices on macOS, read-only safety checks).
- The tool refuses volumes that are dirty, hibernated (including Fast Startup), or whose `$LogFile`
  may hold work, before anything is written.
- The ntfs-3g project's tools (mkntfs, ntfsfix, ntfsclone, ...) are used only by the tests and the
  trial script, as an independent maker and checker of volumes. They are not part of `ntfsw`.

A mount (FSKit or FUSE) may sit on top of the same core later.

Known limits: `put` reads the whole file into memory, and a file whose run list does not fit one MFT
record (more than about 100 scattered fragments) is refused, with nothing written.

## Build

```sh
git clone --recursive <this repo>   # the ntfs-3g submodule is only for the test tools
cargo build --release            # the ntfsw binary (pure Rust)
```

## Use

```sh
ntfsw ls    vol.img /             # list
ntfsw put   vol.img photo.jpg /Pictures/photo.jpg    # copy in, then read back and compare
ntfsw mv    vol.img /Pictures/photo.jpg /Pictures/2007/photo.jpg
ntfsw rm    vol.img /Pictures/old.jpg
ntfsw --dry-run rm vol.img /Pictures/old.jpg         # opens read-only, says what it would do
ntfsw check vol.img                                  # read-only check of the volume's structures
ntfsw --dry-run replay-log vol.img                   # what finishing the Windows journal would write
ntfsw replay-log vol.img --undo replay.undo         # finish it, as Windows does when it mounts the volume
ntfsw undo-replay vol.img replay.undo                # put back every byte that replay overwrote
```

On a drive: unmount the NTFS partition (`diskutil unmount /dev/diskNsM`), read its label and NTFS
serial number with `sudo ntfsw info /dev/diskNsM`, then write with
`sudo ntfsw --allow-device --expect-serial <serial> ...`. Disk numbers change when drives are replugged;
the serial does not, so a write never lands on the wrong drive. The raw `/dev/rdiskNsM` node is refused: it needs sector-aligned
I/O; use the block node. Before the first write to any drive, run
`scripts/real-drive-trial.sh` (below).

Volumes listed in `~/.config/ntfsw/protected-volumes` (outside the repository) are never written.
One entry per line: `label:<volume label>`, `serial:<NTFS serial>`, or a volume UUID as `diskutil info`
shows it while macOS has the volume mounted.

Refused on purpose: overwriting an existing name, removing a non-empty directory, NTFS metadata files,
a mounted device, and writing to a volume that Windows left hibernated (Fast Startup), dirty, or with an
unclean journal. These are checked on a read-only mount before the volume is opened for writing;
`ntfsw info` and `--dry-run` report them. For those, boot Windows, shut it down fully, or run chkdsk.

An unclean journal alone (the dirty flag clear) can be finished on the Mac: `ntfsw replay-log` redoes what
the journal holds, as Windows does when it mounts the volume, and leaves it clean. Use it only when no
Windows PC is asleep or hibernated with the volume attached. The dirty flag is never cleared: that needs
chkdsk. Before writing, the replay saves every byte it will overwrite to the undo file, and afterwards
verifies the volume holds exactly what it planned. `scripts/replay-log-trial.sh` backs the volume up first, replays, checks, and then runs the write
trial below.

## Testing

All development and tests run on NTFS disk images created for the purpose, never on real drives.

```sh
scripts/build-ntfsprogs.sh       # reference tools: mkntfs, ntfsfix, ntfsclone, ..., and a helper that adds 8.3 names
cargo test --release
```

Each test formats a fresh image with mkntfs, runs the real binary, and after every phase checks the
image with `ntfsfix -n`, with `ntfsresize --info` (which rebuilds cluster allocation from every file's
run list and compares it with `$Bitmap`; read-only), and with an independent parser (the pure-Rust `ntfs` crate, which shares no
code with rust-fs-ntfs or libntfs-3g) that walks every directory and compares every file with the expected contents.
A fourth check compares every directory entry with every file's names, link counts and 8.3 partners.
The tests cover Unicode names, a 3,000-entry directory, a full and then fragmented volume, free space
in single clusters, 512-byte clusters, Windows-style 8.3 names, folder moves, hibernated or dirty
volumes, and replaying the journal of a volume Windows was cut off while writing to (every file must
match what Windows itself recovered; fixture in `tests/fixtures`). One test corrupts images on purpose to prove the checks fail.

Not covered: Windows `chkdsk` (no Windows machine in the loop), and compressed and encrypted files.

### First write to a real drive

`sudo scripts/real-drive-trial.sh /dev/diskNsM <serial>` saves the volume's metadata with ntfsclone
(reading only), restores it into a sparse image, and rehearses mkdir, put, mv and rm on that copy of the
real structures, including renaming and deleting an existing file in the volume's largest folder. Only if every check passes does it repeat the same steps on the drive with one 1 MB
test file, then check the drive again. The metadata backup is a record for diagnosis, not a rollback:
ntfsclone leaves out small files' contents and timestamps. The script has been run end to end against
an NTFS partition on an attached disk image (`hdiutil attach -nomount`), through the same block-device
path a USB drive uses.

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
[tests/tools/COPYING](tests/tools/COPYING)). They build reference checkers for the test suite. They are
not part of `ntfsw` and are never linked into it.
