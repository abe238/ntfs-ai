# Changelog

## Unreleased

- Fixed: files and folders saved with ntfs-ai could be opened in Windows only by an administrator, when they were
  saved at the top of a drive, or anywhere on a drive that `format` made. They got the permissions Windows keeps
  for its own system files. New files and folders now get what their folder hands down, as in Windows, and a
  drive that `format` makes gets the permissions Windows 11 gives one.
- New: `fix-permissions` corrects what 0.3 and earlier saved, and `windows-ready` counts it. It does not change
  permissions that Windows, or you, have set since.
- Fixed: after a USB stick was pulled out while Windows was saving to it, the app offered to finish the save, which
  it can't do for the older journal Windows keeps on sticks. It now says to plug the stick into a Windows PC.
- `scripts/usb-stick-checks.sh` checks repair, undo and a pulled stick on a real USB stick.

## 0.3.0

- The Mac app is redesigned. One panel under the menu-bar icon replaces the menu, the notices and every pop-up
  alert. It appears when you plug in a Windows drive and leaves by itself.
- Every message is rewritten in plain words, with the technical text behind Details. It asks a question only
  before something changes on the drive.
- The app asks for your password once, until you quit it, instead of for every step. It does not ask again for
  another drive. The [guide](docs/guide.md#in-finder) says what that allows. A copy you build yourself still
  asks each time.
- Before the app starts anything with your password, it checks that this is the program it was built with.
- With your password, an eject is refused for a drive that is not a Windows drive, and for another drive that
  took the place of yours.
- Builds are signed with one lasting key, so macOS keeps the Full Disk Access you gave when the app updates.
  Coming from 0.2.0, remove the old ntfs-ai from that list and add the new one, one last time.
- Fixed: quitting the app cut off a drive that was still open. Quit now waits until you eject it.
- Fixed: macOS kept asking whether ntfs-ai may use removable volumes.
- Fixed: a damaged drive showed raw program text, a repair that was not enough was titled "Done", and the
  advice for unfinished Windows changes contradicted itself.
- `open` takes `--expect-serial`, and the app passes the serial number of the drive you were shown: if another
  drive takes its place while the password box is up, it is refused. `open --dry-run` is refused instead of
  opening the drive for real.
- Fixed: a volume UUID on the protected list was skipped without a word when it could not be compared, which is
  every time macOS has no mount of the drive. Writes to a real drive are now refused until the entry is replaced
  with `serial:` and the drive's serial number. Reading still works.
- Fixed: the serial number and the protected list were checked before ntfs-ai had the volume to itself, so a
  drive swapped in that moment could be written to. They are checked again after.
- Fixed: with sudo, files that `stream get`, `windows-ready --plan`, `rescue` and `demo` make in your home
  folder, and the file `stream put` reads, were handled as root. They are handled as you.
- Fixed: the MCP server called `get` and `windows_ready` read-only, though they can make a file on the Mac, and
  passed any word in the attrib flags on to the command line.
- Fixed: the app said "The save is finished" when a repair gave no clear answer, took an unclear test of Full
  Disk Access for a yes, and kept quiet about a pulled drive while any other drive was being ejected.
- Fixed: saving a big file in Finder could hang for good when the drive stopped answering for a while. It now
  waits and carries on. `mount --write` needs macOS 13.3 or later.
- Fixed: `undo` deleted a file the batch had made even if you had changed it since. Such a file now stays, and
  so does one from a batch run by 0.2.0 or before, which did not note what was in it.
- Fixed: `format` took a drive whose first sector could not be read for an empty one. It refuses it now.
- Fixed: a file whose accented name another program had stored in a different way could not be opened in Finder,
  and with both spellings in one folder the wrong file could be deleted.
- Fixed: a request that Finder sent twice after a broken connection was carried out twice.
- Fixed: on a drive with a damaged list of free records, a new file could be written over an existing one. On a
  full drive whose file table lies in many pieces, a new file could cut the table short. Both are refused.
- Fixed: changing part of a very large file in many pieces could use up the Mac's memory. Above 1 GB that is
  refused, with what to do instead.
- Fixed: if ntfs-ai crashed while a program was saving to the drive, that program waited for good. It now gets an
  error within seconds, and the dead folder goes away.
- If the app keeps ending right after it starts, or a drive keeps coming and going, it stops trying by itself
  and waits for your click.
- Fixed: a drive pulled while it was open left an empty folder in Finder and could not be opened again. It is let
  go at once now.
- The app says when a drive waits its turn, and mentions your password only when macOS asks for it.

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
