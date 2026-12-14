# Testing

```sh
git submodule update --init    # ntfs-3g sources, for the reference tools only
scripts/build-ntfsprogs.sh     # reference tools for the tests (mkntfs, ntfsfix, ntfsclone, ...)
cargo build --release --examples
cargo test --release
```

The tests keep 5% of the disk that holds the temp folder free: they refuse to start below that, and
stop any image restore that would bring free space under it. Set `NTFSW_TEST_FREE_PCT` to another
percentage, or 0 to turn the floor off.

Every test builds a fresh NTFS volume, runs the real `ntfs-ai` binary against it, and after each step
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
corpus folder outside the repository (`~/ntfsw-trials/corpus`, or `NTFSW_CORPUS`) (set `NTFS_AI_REQUIRE_CORPUS=1` on a machine that has one, so a missing folder fails instead of skipping), and the test
`chkdsk_passed_corpus_checks_clean` requires `ntfs-ai check` to pass every volume there from then on.

The ntfs-3g tools serve only as an outside referee in the tests. They are not part of `ntfs-ai`.

## Licenses of the test tooling

Test tooling only: the ntfs-3g submodule (`vendor/ntfs-3g`) and the test helper
`tests/tools/ntfs-set-dosname.c`, which links it, are GPL-2.0-or-later (see
[tests/tools/COPYING](tests/tools/COPYING)). They build the reference checkers for the test suite and
are never linked into `ntfs-ai`.

## The engine

The engine is rust-fs-ntfs, kept in `engine/` with its own history and tests (its captured test disks are not included). Our changes (the macOS device layer,
writing into fragmented free space, Windows 8.3 short names, folder moves, and the read-only safety
checks) are listed in `engine/PATCHES.md`.
