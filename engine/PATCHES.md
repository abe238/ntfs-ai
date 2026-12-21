# Our changes to rust-fs-ntfs (engine/)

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

4. `file_or_device_size` and `sync_file_or_device` (src/block_io.rs, used by
   src/fsck.rs too): a macOS disk device reports a size of 0 from `stat` and
   refuses F_FULLFSYNC with ENOTTY. Its size now comes from the disk driver
   (DKIOCGETBLOCKCOUNT times DKIOCGETBLOCKSIZE), and it is flushed with fsync
   plus DKIOCSYNCHRONIZECACHE. Before, every operation on /dev/diskNsM failed,
   and a write that had already landed reported failure at its final flush.
   Tested end to end on an NTFS partition of an attached disk image.

5. `check_rw_mount_readonly` (src/lib.rs): the read-write mount checks on a
   read-only handle, so ntfsw can run them for --dry-run and before every write.
   Also: `rmdir` drops a folder's 8.3 alias (part of patch 2), and
   `block_io::sync_file_or_device` is public so ntfsw can test a disk's flush
   before writing anything.

6. `check_link_count` (src/fsck.rs): a file whose long name and DOS 8.3 name are
   two separate `$FILE_NAME` attributes may carry a link count that includes the
   8.3 name. ntfs-3g writes it that way, and so do drives formatted at the
   factory; Windows `chkdsk` reports no problem with either count. Before, the
   check flagged every such file as LinkCountDrift, which stopped ntfsw before
   writing to a drive chkdsk calls clean. Covered by `windows_style_short_names`,
   which now runs `ntfsw check` on its volume.

7. `load_for_directory_check_io` (src/idx_block.rs): a folder's `$Bitmap:$I30`
   may be longer than its index allocation needs, and Windows chkdsk passes such
   a volume (likely left by a shrink that kept the bitmap's length).
   A longer bitmap is now accepted when every bit past the last index block is
   clear (a set one is reported), up to a 1 MiB cap that bounds the read. Before,
   the check reported such folders as DirectoryIndexUnreadable and stopped ntfsw
   before writing to a drive chkdsk had just repaired and passed. Covered by the
   private real-volume corpus test (chkdsk_passed_corpus_checks_clean), which
   fails on that drive's metadata with this patch reverted; no crafted image yet.
8. `begin_write_session_io`, `end_write_session_io` and `prepare_rw_mount_as` (src/fsck.rs):
   a write session sets the volume's dirty flag before its first write and clears it only
   after every write reached the disk, so a write cut off part way leaves the volume asking
   Windows for a full check. The read-write mount checks still refuse a dirty volume, except
   the one volume (by serial) whose flag this process set itself.
9. `add_file_name_io` (src/write.rs): a name added by a move or a hard link gets the file's
   sizes in its directory entry. It was written with size 0, which Windows `dir` and Explorer
   show until something on Windows opens the file. Found by Windows on a real USB stick.
10. `format_with_plan` (src/mkfs.rs): the first MiB is zeroed before the volume is written, so
   a previous file system leaves no boot signature behind. An exFAT backup boot region at
   sectors 12..24 made macOS call a freshly formatted stick exFAT.
11. `refresh_directory_entry_sizes_io`, `set_times`, `set_file_attributes`, `rename_replace_io`,
   `move_to_io` (src/write.rs, src/index_io.rs): a file's directory entries carry its times and
   flags as well as its sizes, refreshed after a path-based times or flags change and after a
   rename or move, as Windows refreshes them when the last handle closes. Windows `dir` and
   Explorer list the entry: a file hidden on the Mac showed as visible, and a copied file showed
   the copy time instead of its own date. Found by Windows on a real USB stick.
12. `crash_gate` (src/block_io.rs, src/fsck.rs), feature `crash-test`, off by default: power-cut
   simulation for scripts/tests only. Lets N writes land, then ends the process at write N+1 after
   landing only part of it, so every cut point of a command can be checked.
13. `rename_replace_unstamped_io` (src/write.rs): a rename to a longer name in a folder whose index
   is still all in its record, when the record can't hold it, moves the entry the way an indexed
   folder does, through the insert that moves the root into INDX blocks. On a Windows-formatted
   volume (1 KB records) a new folder took about six copied files, since every copy is renamed from
   a longer temporary name; the seventh was refused with "exceeds record capacity".
14. `grow` in src/mft_bitmap.rs: when the MFT grows, `$MFT:$Bitmap`'s length is rounded up to a
   multiple of 8 bytes, as Windows keeps it. Windows chkdsk reported "the master file table's
   (MFT) BITMAP attribute is incorrect" on Windows-formatted volumes after ntfs-ai added enough
   files to grow the MFT. Found by chkdsk on a power-cut test image; ntfsfix doesn't check it.
15. `read_nonresident_range` (src/read.rs): clusters next to each other on the disk are read in one
   request instead of one 4 KB read per cluster. Copying a file off a USB stick ran at about half
   the stick's read speed.
16. Renames, moves and rmdir (src/write.rs, tests in src/test_rename_names.rs). A rename that moves a
   name to another place in the index now swaps it in one write when both places are in the same
   node, and otherwise puts the new entry in before it takes the old one out; it used to take the
   old one out first, and a drive pulled between the two left the file in no folder. A move that
   could not drop the old name no longer takes the new one back out when the old one is already
   gone, and a name whose record could not be changed gets its index entry back. The 8.3 alias
   (patch 2) goes only after every check that can refuse, and a move onto the same file's own name
   leaves it. Renaming a file by its alias renames the long name; it used to leave only a DOS name.
   A replacing rename that changes only capitals renames, where it did nothing.
17. Saves that fail part way (src/write.rs, src/error.rs, src/mft_io.rs, src/idx_block.rs,
   src/attr_list.rs, src/mft_bitmap.rs, tests in src/test_failed_writes.rs). Once the write of a
   record, an index block or an attribute list was tried, an error carries that (`Error::after_write`),
   and the clusters and the record slot it may name are left allocated: a write reported as failed
   may have landed, and the next file was given the same clusters. Leaked space is safe, and chkdsk
   takes it back. A refusal before that write gives everything back as before. `replace_file_contents_io`
   no longer empties a file whose pieces its record can't name: the new content goes whole into one new
   run, which takes the place of the old in one write of the record. `grow_nonresident_io` moves a
   small file into clusters as it is, where it held the whole new length in memory and wrote it out.
   `unlink` drops the 8.3 alias (patch 2) only after every check that can refuse.
18. `Pin` (src/block_io.rs): while one is held on a path, each open of that path reads the serial
   number through the new handle and refuses another volume, and errors the system gives for the
   drive are remembered (`Pin::failed`), apart from what the engine refuses. A drive's name can pass
   to the next one plugged in between two steps of one command. The facade's `Error` carries the
   engine's `Kind`, so callers need not read the message.
19. `Stat::sequence` (src/read.rs) and `Attr::sequence` (src/facade.rs): a lookup by path also gives the
   record's sequence number. A record number alone names whichever file has the record now, so a file
   handle or an undo log kept past a delete could reach the file that took its place.
20. Replay of a crafted log (src/logfile_replay.rs, src/fsck.rs). Offsets and lengths a record states
   are added, subtracted and multiplied with checks, and an index block is changed only past its header:
   a release build wrapped, and read byte 0 for a cluster number past the volume. Nothing outside the
   volume is read, and so planned as a write: a log naming a cluster past the volume and inside the
   device was replayed there. The records rolled back are together no longer than the log, a plan holds
   at most 1 GiB, and a page's cluster numbers are shared instead of copied for each cluster (268 MB
   for one entry).
21. Sizes stated on the drive (src/mft_io.rs, src/read.rs, src/upcase.rs, src/usn_image.rs, src/sds.rs,
   src/fsck.rs, tests in src/test_declared_sizes.rs). The boot sector parser refuses sectors outside 512
   to 4096 bytes, clusters over 2 MiB and a record size that is not a power of two. Attribute kinds with a
   ceiling of their own are not read past it (256 KiB of attribute list or of EAs). Of `$UpCase` and
   `$UsnJrnl:$Max` only the bytes used are read; `$SDS` stops at 1 GiB and `$LogFile` at 4 GiB. `check_io`
   reads no more records than the device has room for, and stops at 100,000 findings. A volume that says it
   is larger than the device or image holding it is read as before, since Windows' own raw images do that,
   and is no longer written or replayed.
22. `grow_io`, `with_room_for_growth_io` (src/mft_bitmap.rs): `$MFT:$Bitmap` gets more clusters when the
   records need more bits than its clusters hold, and the MFT grows by an eighth (64 records to 16,384),
   after its last run when that is free. A volume formatted here could not pass 32,768 files (4,096 with
   512-byte clusters), and stopped near 10,000 to 13,000 before that, when record zero had no room left to
   name another 64-record piece of the MFT.
23. `read_bitmap_bytes_io` (src/mft_bitmap.rs): the search for a free record and the count of them read
   `$MFT:$Bitmap` a cluster at a time, where each bit took a read of its own.
24. `next_sequence_for_allocation_io` (src/mft_io.rs): a record that the bitmap calls free and that holds a
   file in use is not written over. The new file is refused instead.
25. `refuse_large_listed_io` (src/write.rs): a change in place of a file with an `$ATTRIBUTE_LIST` of more
   than 1 GiB is refused. The file was read into memory whole for each write. Cutting one to nothing no
   longer reads it. Such a file is also made longer through its list: `grow` went by the runs in the base
   record, which may be only the first of them.
26. `find_or_grow_free_record_io` (src/mft_bitmap.rs): a `$MFT` with an `$ATTRIBUTE_LIST` is not made longer.
   Its length was worked out from the runs in record zero alone, which would have cut off the rest.
27. `new_security_id_io`, `put_in_sds_io` (src/write.rs), src/secure.rs, `ROOT_SD` (src/mkfs.rs), tests in
   src/test_child_security.rs: a new file or folder gets the permissions its folder hands down, as Windows
   works them out, and a descriptor the volume does not have yet is added to `$Secure`. It got the folder's
   own security id, or 0x100 (the descriptor for system files) in the root of any volume Windows formatted,
   so no ordinary Windows user could open it. The root of a volume formatted here gets the descriptor
   Windows 11 gives one, id 0x101, where it had 0x100 too. When `$Secure` is spread over an
   `$ATTRIBUTE_LIST` or its record is full, the old choice stays.
   `replace_system_security_ids` corrects what earlier versions made: a file, folder or root with the
   security id of `$MFT`, which Windows gives to nothing people made.
