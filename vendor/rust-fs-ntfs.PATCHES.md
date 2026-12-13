# Local changes to vendored rust-fs-ntfs

Upstream: https://github.com/antimatter-studios/rust-fs-ntfs at b62be2b (2026-12-13).
Search the source for `[MacOS-NTFS-Writer patch N]`.

1. `promote_resident_record_data_io` (src/write.rs): when no single free run holds
   the data, allocate several runs (as `listed_nonresident_attribute_io` already
   does), write the data run by run, and map every run. Before, writing a file
   into fragmented free space was refused with "no contiguous free run".
   Covered by tests/images.rs `full_volume_and_fragmentation` with NTFSW_ENGINE=rust.
