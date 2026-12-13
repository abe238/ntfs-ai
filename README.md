# MacOS-NTFS-Writer

Free read-write access to NTFS volumes on macOS, from the command line.

Status: early development. Do not use it on a drive whose data exists nowhere else.

## Approach

macOS mounts NTFS read-only. This project writes to NTFS from user space, with no kernel extension:

- A Rust command-line tool (`ntfsw`) opens an NTFS volume from a disk image file or a raw device
  (`/dev/rdiskNsM`, volume unmounted) and runs one operation: list, copy in, copy out, mkdir, remove, rename.
- The write path uses a mature NTFS library (libntfs-3g, from the ntfs-3g project) through FFI, because
  NTFS metadata updates (MFT records, bitmaps, directory index B-trees, the MFT mirror, the log file) are
  where a new implementation is most likely to corrupt a volume.
- The tool refuses volumes that are dirty, hibernated, or were not cleanly unmounted by Windows.

A mount (FSKit or FUSE) may sit on top of the same core later.

## Testing

All development and tests run on NTFS disk images created for the purpose, never on real drives.
After every write test the image is checked by independent readers.
