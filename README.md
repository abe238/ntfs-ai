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
in single clusters, 512-byte clusters, Windows-style 8.3 names, folder moves, and hibernated or dirty
volumes. One test corrupts images on purpose to prove the checks fail.

Not covered: Windows `chkdsk` (no Windows machine in the loop), compressed and encrypted files,
and volumes with an unclean journal (refused, not repaired).

### First write to a real drive

`sudo scripts/real-drive-trial.sh /dev/diskNsM <serial>` saves the volume's metadata with ntfsclone
(reading only), restores it into a sparse image, and rehearses mkdir, put, mv and rm on that copy of the
real structures, including renaming and deleting an existing file in the volume's largest folder. Only if every check passes does it repeat the same steps on the drive with one 1 MB
test file, then check the drive again. The metadata backup is a record for diagnosis, not a rollback:
ntfsclone leaves out small files' contents and timestamps. The script has been run end to end against
an NTFS partition on an attached disk image (`hdiutil attach -nomount`), through the same block-device
path a USB drive uses.

## License

GPL-2.0-or-later for now. `ntfsw` itself no longer links any GPL code; the GPL parts left are the
ntfs-3g submodule and `tests/tools/ntfs-set-dosname.c`, used only for testing. The vendored
rust-fs-ntfs is MIT OR Apache-2.0 (its license files are in `vendor/rust-fs-ntfs`).
