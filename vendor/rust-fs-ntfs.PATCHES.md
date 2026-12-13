# Local changes to vendored rust-fs-ntfs

Upstream: https://github.com/antimatter-studios/rust-fs-ntfs at b62be2b (2026-12-13).
Search the source for `[MacOS-NTFS-Writer patch N]`.

1. `promote_resident_record_data_io` (src/write.rs): when no single free run holds
   the data, allocate several runs (as `listed_nonresident_attribute_io` already
   does), write the data run by run, and map every run. Before, writing a file
   into fragmented free space was refused with "no contiguous free run".
   Covered by tests/images.rs `full_volume_and_fragmentation` with NTFSW_ENGINE=rust.

2. `drop_name_partner_io` (src/write.rs), called by unlink, rename and move: when
   the named file has a WIN32 + DOS 8.3 name pair, drop the other half first, as
   ntfs-3g does. Before, deleting the long name of such a file (common on volumes
   older Windows wrote) dropped only that name: the file, its clusters and its
   8.3 name stayed, and the delete still reported success. Moving such a file to
   another folder was refused. Covered by `windows_style_short_names` and the
   name check (`names_consistent`) in tests/images.rs.

3. `move_to_io` and `add_file_name_io` (src/write.rs): move a directory into
   another directory. The new name and index entry keep the directory flag, and
   a move into the directory itself or below it is refused by walking the new
   parent's ancestors by record number (so a case-changed path cannot slip
   past). Before, any directory move across folders was refused.
