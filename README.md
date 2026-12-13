# MacOS-NTFS-Writer

Free read-write access to NTFS volumes on macOS, from the command line.

Status: early development. Do not use it on a drive whose data exists nowhere else.

## Approach

macOS mounts NTFS read-only. This project writes to NTFS from user space, with no kernel extension:

- A Rust command-line tool (`ntfsw`) opens an NTFS volume from a disk image file or a raw device
  (`/dev/rdiskNsM`, volume unmounted) and runs one operation: list, copy out, copy in, mkdir, remove, move.
- The write path uses a mature NTFS library (libntfs-3g, from the ntfs-3g project) through FFI, because
  NTFS metadata updates (MFT records, bitmaps, directory index B-trees, the MFT mirror, the log file) are
  where a new implementation is most likely to corrupt a volume.
- The tool refuses volumes that are dirty, hibernated, or were not cleanly unmounted by Windows.

A mount (FSKit or FUSE) may sit on top of the same core later.

Why not pure Rust: the most complete pure-Rust NTFS writer found (rust-fs-ntfs, late 2026) could not yet
delete entries from directories large enough to use `$INDEX_ALLOCATION`, which is most folders on a
well-used drive. libntfs-3g has handled those for many years. The C shim (`csrc/shim.c`) mirrors what
the ntfs-3g FUSE driver does for the same operations.

## Build

```sh
git clone --recursive <this repo>
cargo build --release            # builds libntfs-3g from vendor/ntfs-3g and the ntfsw binary
```

## Use

```sh
ntfsw ls    vol.img /             # list
ntfsw put   vol.img photo.jpg /Pictures/photo.jpg    # copy in, then read back and compare
ntfsw mv    vol.img /Pictures/photo.jpg /Pictures/2007/photo.jpg
ntfsw rm    vol.img /Pictures/old.jpg
ntfsw --dry-run rm vol.img /Pictures/old.jpg         # opens read-only, says what it would do
```

On a drive: unmount the NTFS partition (`diskutil unmount /dev/diskNsM`), then run with `sudo` and
`--allow-device` on `/dev/rdiskNsM`. Before the first write to any drive, run
`scripts/real-drive-trial.sh` (below).

Refused on purpose: overwriting an existing name, removing a non-empty directory, NTFS metadata files,
a mounted device, and writing to a volume that Windows left hibernated (Fast Startup), dirty, or with an
unclean journal. For those, boot Windows, shut it down fully, or run chkdsk.

## Testing

All development and tests run on NTFS disk images created for the purpose, never on real drives.

```sh
scripts/build-ntfsprogs.sh       # reference tools: mkntfs, ntfsfix, ntfsclone, ...
cargo test --release
```

Each test formats a fresh image with mkntfs, runs the real binary, and after every phase checks the
image with `ntfsfix -n` and with an independent parser (the pure-Rust `ntfs` crate, which shares no
code with libntfs-3g) that walks every directory and compares every file with the expected contents.
The tests cover Unicode names, a 3,000-entry directory, a full and then fragmented volume, 512-byte
clusters, and hibernated or dirty volumes. One test corrupts images on purpose to prove the checks fail.

Not covered: Windows `chkdsk` (no Windows machine in the loop), compressed and encrypted files,
and volumes with an unclean journal (refused, not repaired).

### First write to a real drive

`sudo scripts/real-drive-trial.sh /dev/diskNsM` backs up the volume's metadata with ntfsclone (reading
only), restores that backup into a sparse image, and rehearses mkdir, put, mv and rm on that copy of the
real structures. Only if every check passes does it repeat the same steps on the drive with one 1 MB
test file, then check the drive again. The metadata backup can restore the volume's metadata with
`ntfsclone --restore-image --overwrite`.

## License

GPL-2.0-or-later, as libntfs-3g.
