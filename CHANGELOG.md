# Changelog

## Unreleased

- The Mac app is redesigned. One panel under the menu-bar icon replaces the menu, the notices and every pop-up
  alert. It appears when you plug in a Windows drive and leaves by itself.
- Every message is rewritten in plain words, with the technical text behind Details. It asks a question only
  before something changes on the drive.
- Builds are signed with one lasting key, so macOS keeps the Full Disk Access you gave when the app updates.
  Coming from 0.2.0, remove the old ntfs-ai from that list and add the new one, one last time.
- Fixed: quitting the app cut off a drive that was still open. Quit now waits until you eject it.
- Fixed: macOS kept asking whether ntfs-ai may use removable volumes.
- Fixed: a damaged drive showed raw program text, a repair that was not enough was titled "Done", and the
  advice for unfinished Windows changes contradicted itself.

## 0.2.0

- A menu-bar app for macOS. Plug in a Windows drive, click the notice, and it opens in Finder. It also checks
  a drive's health, repairs an unfinished Windows journal (with an undo file), reverses the last batch and
  ejects safely.
- Every command takes the drive's name, such as `"OLD PC"`, in place of `/dev/disk4s1`. Two drives with the
  same name are never guessed between, and `format` still needs the device.
- `drives --json` shows where ntfs-ai has a drive open.
- Fixed: a link to a device (or a bare `disk4s1` typed inside `/dev`) was treated as an image file, which skipped
  the mounted, protected and serial checks. It is now refused.
- Fixed: `open` failed with "Resource busy" on a drive macOS had already mounted.

## 0.1.0

First public release.

- Copy files on and off NTFS volumes, make folders, rename, move and delete, on macOS and Linux.
- Every copy is read back and compared before `put` reports success. Copies stream in 8 MB chunks.
- Refuses hibernated, dirty and journaled volumes before writing; device writes need the volume's
  serial; a protected-volumes list is never written.
- `check`, a read-only check of the volume's structures.
- `replay-log` replays a journal Windows left unfinished, with an undo file; `undo-replay` reverses it.
- Pure Rust, built on the vendored rust-fs-ntfs engine.
- `windows-ready` reports what Windows would trip on (Mac clutter, names Windows can't use, case
  clashes, paths over 260 characters) and writes a fix plan to run as a batch.
- `mount` opens a volume in Finder, read-only unless `--write` is given.
- Batches, `undo`, `--json` output, label, attributes, dates, links, streams and `format`.
- Tested against Windows chkdsk, including power cuts simulated at every write of a batch.
