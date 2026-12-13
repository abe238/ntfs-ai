# Changelog

## 0.1.0

First public release.

- Copy files on and off NTFS volumes, make folders, rename, move and delete, on macOS and Linux.
- Every copy is read back and compared before `put` reports success. Copies stream in 8 MB chunks.
- Refuses hibernated, dirty and journaled volumes before writing; device writes need the volume's
  serial; a protected-volumes list is never written.
- `check`, a read-only check of the volume's structures.
- `replay-log` replays a journal Windows left unfinished, with an undo file; `undo-replay` reverses it.
- Pure Rust, built on the vendored rust-fs-ntfs engine.
