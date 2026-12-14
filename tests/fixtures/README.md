# Test fixtures

From rust-fs-ntfs (https://github.com/antimatter-studios/rust-fs-ntfs, `test-disks/`, rev b62be2b),
MIT OR Apache-2.0:

- `windows-interrupted-1.img.gz`: a 128 MB NTFS volume Windows was writing to when the machine was
  cut off, so its journal ($LogFile) holds work that was never checkpointed.
- `windows-interrupted-1.recovered.manifest`: every file on that volume after Windows itself
  mounted it and recovered the journal: path, size and SHA-256, tab-separated.

`replay_log_matches_windows_recovery` in tests/images.rs replays the journal with `ntfs-ai replay-log`
and checks every file against what Windows recovered.
