# ntfs-ai

Let AI help you manage your old Windows (NTFS) hard drives.

Read and safely write NTFS drives on macOS (and Linux). Free, open source, pure Rust, no kernel extension.

macOS reads NTFS but will not write to it. `ntfs-ai` fills that gap: open a Windows drive in Finder, or
copy files on and off it, make folders, rename, move and delete from the command line.

```sh
ntfs-ai ls   /dev/disk4s1 /Photos
ntfs-ai put  /dev/disk4s1 trip.mov /Videos/2024/trip.mov
ntfs-ai mv   /dev/disk4s1 /Videos/2024/trip.mov /Videos/Archive/trip.mov
ntfs-ai rm   /dev/disk4s1 /Downloads/old-installer.exe
```

## Why it is safe to point at a real drive

- **Every copy is verified.** `put` reads the file back from the drive and compares it byte for byte
  before it reports success.
- **It checks the volume before it writes.** A volume Windows left hibernated (including Fast Startup),
  marked dirty, or with work still in its journal is refused before a single byte is written, so a
  Windows session that later resumes never finds its disk changed underneath it.
- **It cannot hit the wrong drive.** Writes to a device need the volume's NTFS serial number, which
  follows the drive when disk numbers change after a replug. Drives you list in
  `~/.config/ntfs-ai/protected-volumes` are never written at all.
- **It never overwrites by accident.** Copying onto an existing name, removing a non-empty folder, and
  touching NTFS system files are refused.
- **Dry runs.** `--dry-run` opens the volume read-only and reports exactly what a command would do.
- **An interrupted write is never mistaken for a clean one.** The drive is marked "needs checking" before
  the first write and unmarked only after everything reached the disk. Pull the cable mid-copy and
  Windows runs a full check the next time it sees the drive; `ntfs-ai` refuses to write to it until then.
- **Built for scripts and AI agents.** `--json` prints one JSON object per command (folder listings
  included), with a stable error `code` on failure, and never stops to ask a question. `find`, `batch`
  and `undo` cover whole-drive jobs in a few calls; see [AGENTS.md](AGENTS.md).
- **It warns before filling a drive.** A copy that would leave less than 5% free asks first in a
  terminal and stops in a script. `--min-free 0` turns that off, `--min-free 2` sets 2%.

## Install

Download `ntfs-ai` for macOS (Apple silicon and Intel in one binary) or Linux from the
[releases page](https://github.com/abe238/ntfs-ai/releases), check it against its `.sha256`
file, and put it on your `PATH`. A binary downloaded with a browser is quarantined by macOS; clear that
with `xattr -d com.apple.quarantine ntfs-ai`.

Or build it from source with Rust installed:

```sh
git clone https://github.com/abe238/ntfs-ai
cd ntfs-ai
cargo build --release          # target/release/ntfs-ai
```

## Use

```sh
ntfs-ai info  <volume>                         # label, serial, size, free space, writable or not
ntfs-ai ls    <volume> [path] [-l]             # list a folder
ntfs-ai get   <volume> <ntfs-path> <local>     # copy a file off the drive
ntfs-ai put   <volume> <local> <ntfs-path>     # copy a file onto the drive, then verify it
ntfs-ai mkdir <volume> <ntfs-path>
ntfs-ai mv    <volume> <old> <new>             # rename or move, files and folders
ntfs-ai rm    <volume> <ntfs-path>             # a file or an empty folder
```

`<volume>` is an NTFS disk image or an unmounted partition. For a USB drive:

```sh
diskutil unmount /dev/disk4s1
sudo ntfs-ai info /dev/disk4s1                 # shows the serial
sudo ntfs-ai --allow-device --expect-serial <serial> put /dev/disk4s1 song.flac /Music/song.flac
```

Writes go through the block device (`/dev/diskNsM`); the raw `/dev/rdiskNsM` node is not used.

### In Finder

```sh
ntfs-ai mount disk.img                         # read-only; shows up in Finder
ntfs-ai mount --write disk.img                 # read-write (preview, see below)
diskutil unmount /dev/disk4s1                # a USB drive: take it from macOS first
sudo ntfs-ai mount /dev/disk4s1
```

The drive appears in Finder like any other. Eject it in Finder (or press Ctrl-C) before unplugging;
`ntfs-ai` then checks the volume and tells you it is safe to unplug. Nothing keeps running after the
eject, and nothing needs installing: macOS's own network-drive support does the mounting, so there is
no kernel extension, driver or Apple-signed component. Finder's hidden `._*` and `.DS_Store` files are
kept off the Windows drive. On Linux, `mount` uses the kernel's own NTFS driver.

Plug-and-go on a Mac: `ntfs-ai drives` lists attached NTFS partitions, and `ntfs-ai open /dev/disk4s1`
asks for your password in the standard macOS dialog, takes macOS's read-only mount away, mounts the
volume with `ntfs-ai` (read-only unless `--write`) and shows it in Finder. `ntfs-ai autostart install` adds a
per-user LaunchAgent that only posts a notification when an NTFS drive appears, offering that command;
it mounts nothing and keeps nothing running. Protected volumes are never opened.

Read-write in Finder is a preview until it passes repeated power-cut tests, each followed by a clean
Windows `chkdsk` and every file's checksum intact. Until then it stays opt-in (`--write`, plus
`--allow-device --expect-serial <serial>` for a real drive, as for any write), and the verified `put`,
`mv` and `rm` commands are the safest way to change a drive.

What to expect:

- Deleting in Finder deletes for good: Finder asks first, and there is no Trash on the drive.
- While a drive is mounted, other `ntfs-ai` commands that change it wait their turn: they refuse until it
  is ejected.
- If `ntfs-ai` is killed while a copy is running, Finder reports an error for that copy within seconds,
  and the drive stays marked "needs checking" until Windows checks it.
- A USB drive needs your password once each time you open it, as any tool reading a raw disk does.
  Disk images need nothing.

### Try it first

`ntfs-ai demo` makes a 64 MB sample NTFS image (`./ntfs-ai-demo.img`, labeled DEMO, with a few folders and text
files) and prints five commands to try on it, with the real path filled in. It never overwrites an
existing file. When you are done with `ntfs-ai`, `ntfs-ai uninstall` removes what it created on your account:
the plug-in notice agent, the crash note and its logs. Add `--dry-run` to list them first. Your
protected-volumes list stays, and it tells you where the binary is so you can delete it.

### When `ntfs-ai` refuses a drive

Every refusal says why and what to do next:

- Windows left the drive hibernated (Fast Startup) or dirty, or its journal holds unfinished work: the
  message gives the Windows command that fixes it, `powercfg /h off` or `chkdsk /f`.
- A BitLocker drive is refused until you unlock it in Windows. `ntfs-ai` can't read BitLocker drives.
- On macOS, if the system blocks the disk even under `sudo`, the message points you to System Settings >
  Privacy & Security > Full Disk Access for your terminal app.
- A new name Windows can't use is refused, in the CLI and in Finder: the characters `< > : " \ | ? *`,
  control characters, a trailing dot or space, and the reserved names CON, PRN, AUX, NUL, COM1 to COM9
  and LPT1 to LPT9 (with any extension).

### Before you eject: will Windows open it cleanly?

```sh
ntfs-ai windows-ready <volume>                    # read-only: yes, or exactly why not
ntfs-ai windows-ready <volume> --plan fix.txt     # also write a batch that fixes what it can
ntfs-ai --dry-run batch <volume> fix.txt          # preview the fixes, then run them with batch
```

One pass checks the volume and its dirty flag, names Windows can't open (another tool may have
written them), two names in one folder that differ only by case (Windows shows one of them), paths
over 260 characters (Explorer may not open them), and Mac clutter (`._` files, `.DS_Store`,
`.Spotlight-V100`, `.fseventsd`, `.Trashes`, `__MACOSX`). The plan removes the clutter and renames each bad name
to the nearest name Windows can use. `undo` never gives a file back a name Windows can't use.

### Many changes at once, and undo

```sh
ntfs-ai find  <volume> /Photos --ext jpg,heic --older 2010    # everything under a folder, filtered
ntfs-ai --dry-run batch <volume> plan.txt                     # what each line would do; writes nothing
ntfs-ai batch <volume> plan.txt                               # run it (or pipe the lines on stdin)
ntfs-ai undo  <volume>                                        # reverse the last batch
```

`find` prints one line per match, `path TAB size TAB YYYY-MM-DD HH:MM` (UTC; a folder's size is `-`).
Filters: `--name` (a glob with `*` and `?`, any case), `--ext jpg,png`, `--min-size`/`--max-size`
(bytes, or `10K` `5M` `1G` with K = 1024), `--newer`/`--older` (`YYYY` or `YYYY-MM-DD`, UTC: on or
after, and before, that day), `--type f|d`.

A batch file holds one command per line, written as on the command line without `ntfs-ai` and the
volume: `mkdir`, `mv`, `put`, `rm`, `touch`, `attrib`, `label`, `ln`, `ln -s`, `stream put`,
`stream rm`. Names with spaces go in double quotes or take a backslash; a line starting with `#` is a
comment. Every line is checked before anything is written, and one bad line refuses the whole batch
with its line number. The volume is then locked and checked once, the lines run in order inside one
write session, and the batch stops at the first line that fails, saying how many ran.

Each batch keeps an undo log on the Mac, never on the drive:
`~/Library/Application Support/ntfs-ai/undo/<serial>.json` (Linux: `~/.local/state/ntfs-ai/undo/`).
`undo` reverses the last batch, newest line first: folders it made are removed if still empty, moves
go back, copies it made are deleted, and times, attributes and the label are restored. `rm` and
`stream` lines can't be undone; `batch` says so before it runs. A line whose undo is blocked by a later
change is listed and kept in the log to try again; the log is deleted once everything is reversed.

### Error codes (`--json`)

On failure the JSON object has `"ok":false`, `error` (the full text), `code`, `message` (the text
without the how-to-fix line) and `fix` when there is one. Codes:

| code | meaning |
|---|---|
| `hibernated` | Windows is hibernated or used Fast Startup on this volume (`fix` says what to run) |
| `dirty` | the volume is marked for a check (`fix`: chkdsk) |
| `journal_pending` | the Windows journal holds unfinished work (`fix`: chkdsk) |
| `bitlocker` | a BitLocker drive; unlock it in Windows |
| `full_disk_access` | macOS blocked the disk; give the terminal Full Disk Access |
| `protected` | the drive is on `~/.config/ntfs-ai/protected-volumes` |
| `serial_mismatch` | `--expect-serial` (or an undo file) names a different volume |
| `mounted` | the device is mounted; unmount it first |
| `busy` | another ntfs-ai command or mount holds the volume |
| `not_found` | the path (or undo log) does not exist |
| `exists` | the new name is taken |
| `not_empty` | the folder is not empty |
| `windows_name` | Windows can't use the new name |
| `no_space` | not enough room, or the copy would leave less than `--min-free` (5%) free |
| `invalid_args` | wrong command, options or arguments |
| `undo_incomplete` | `undo` could not reverse every line; the rest stay in the log |
| `other` | anything else; read `message` |

`batch` and `undo` also list each line in `entries` as `{line, cmd, ok, error, code}`; an undo line
that can never be reversed has code `irreversible`, one blocked for now `undo_blocked`.
`ntfs-ai help --json` lists every command with its arguments, flags and whether it writes.

Exit status: 0 when the command did what it was asked, 1 when it failed or refused, 2 when the
arguments were wrong before the command started (a flag missing its value, no volume given). Other
argument errors exit 1 with code `invalid_args`, so branch on `code`, not on the status.

### Agent skill (Claude Code, Codex, OpenCode, pi, Kiro, Antigravity)

```sh
ntfs-ai skill install                  # for every agent on this account
ntfs-ai skill install --project .      # or for one project only
```

This adds the `ntfs-ai` skill (the open Agent Skills format, built into the binary) to
`~/.agents/skills`, which Codex, OpenCode, pi and Kiro CLI read, and to the Claude Code, Antigravity and
Kiro skill folders when those agents are installed. It teaches an agent the safe way to work: dry run
first, the serial for real disks, one `find`, one `batch`, and `--json` codes. `ntfs-ai skill` prints
it; `ntfs-ai uninstall` removes it. A skill of the same name that isn't ours is never overwritten.

### MCP server (optional)

`ntfs-ai mcp` runs a small [MCP](https://modelcontextprotocol.io) server on stdin and stdout, for AI
clients that prefer tools to a shell. It is optional: the CLI with `--json` stays the primary
interface, and the server only wraps it. Each tool call runs this same `ntfs-ai` binary with `--json`
and returns its JSON as the result (`isError` is true when `ok` is false), so every guard still
applies: serial check, protected drives, dirty and hibernation refusals, locks.

Add it to a client:

```sh
claude mcp add ntfs-ai -- ntfs-ai mcp      # Claude Code
codex mcp add ntfs-ai -- ntfs-ai mcp       # Codex
```

Any other client takes a JSON config: `{"mcpServers":{"ntfs-ai":{"command":"ntfs-ai","args":["mcp"]}}}`

Tools: `drives`, `info`, `ls`, `find`, `check`, `windows_ready`, `get`, `help` (read-only), and
`put`, `mkdir`, `mv`, `rm`, `touch`, `attrib`, `label`, `batch`, `undo` (writes). **Every write tool
runs as a dry run unless `dry_run` is false**, so show the user the dry run first. A real disk also
needs `expect_serial` (read it with `info`). Real disks still need root, as with the CLI, so a
server started without it can work on image files but not on `/dev` devices.

### Drives Windows did not shut down cleanly

Pull a drive out of a Windows PC without ejecting it and NTFS keeps the unfinished work in its journal.
Windows replays that journal the next time it mounts the drive. `ntfs-ai` does the same replay on your
Mac, with a safety net:

```sh
ntfs-ai check <volume>                              # read-only check of the volume's structures
ntfs-ai --dry-run replay-log <volume>               # how much the replay will write
ntfs-ai replay-log <volume> --undo replay.undo      # replay, saving every byte it overwrites
ntfs-ai undo-replay <volume> replay.undo            # put the volume back exactly as it was
```

After a replay, `ntfs-ai` checks that the drive holds exactly what it planned to write. The replay is
the same one Windows performs: on volumes Windows was cut off while writing to, every file comes back
identical to what Windows itself recovered. A volume marked dirty still wants Windows' `chkdsk /f`,
since that flag asks for a full repair pass.

### First time on a new drive

`scripts/real-drive-trial.sh` is a guided first run. It backs up the volume's metadata (reading only),
rehearses a full round of mkdir, copy, rename and delete on a copy of the drive's real structures, and
only then repeats it on the drive with a test file, checking the volume after each step. It finishes
with a timed write. `scripts/replay-log-trial.sh` does the same for a drive whose journal needs a
replay first.

## How it works

File names are stored in the composed Unicode form Windows uses, so a name typed on a Mac matches the
same name typed on a PC.

`put` copies and verifies in 8 MB chunks, so memory use does not grow with the file: a 4.4 GB copy
onto a copy of a real 500 GB drive's structures peaked at 30 MB. The copy is written under a temporary name,
`.ntfs-ai-partial-<number>`, and gets its real name only after it reads back identical, so a copy that
is cut off is easy to spot.

Current limit: a file that would be scattered into more than about 100 fragments is refused cleanly,
leaving nothing behind on the drive.

What it does not do (the NTFS engine does not support these yet): write into files Windows stored
compressed, open EFS-encrypted files or BitLocker drives, resize a volume, or undelete files.

## Tested on real drives

Every change runs against freshly built NTFS volumes, and each volume is checked several independent
ways after every step. The suite covers Unicode names, a 3,000-file folder, full and fragmented
volumes, Windows 8.3 short names, folder moves, hibernated and dirty volumes, and journal replay on a
volume Windows itself wrote.

On real hardware, the guided first run has passed end to end on two USB drives: a 2 TB drive formatted
at the factory, on macOS, and a 500 GB drive Windows had used for years, on Linux. Each run did a
rehearsal, then copy, verify, rename and delete on the drive itself, then a timed 128 MB write, with
every check clean afterward. Details for contributors are in [TESTING.md](TESTING.md).

## License

`ntfs-ai` is licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option. The vendored rust-fs-ntfs engine uses the same terms (its license files are in
`engine/`). The vendored nfsserve is BSD-3-Clause (`vendor/nfsserve/LICENSE`).

Unless you explicitly state otherwise, any contribution you submit for inclusion in this project, as
defined in the Apache-2.0 license, is dual licensed as above, without any additional terms or
conditions.

The test suite uses separate tools under their own licenses; see [TESTING.md](TESTING.md).

## Credits

The NTFS engine inside `ntfs-ai` is [rust-fs-ntfs](https://github.com/antimatter-studios/rust-fs-ntfs)
by antimatter-studios, a pure-Rust NTFS library (MIT or Apache-2.0). `ntfs-ai` carries a few fixes to
it, listed in `engine/PATCHES.md`, and keeps the engine with its history and tests in `engine/`.

The Finder mount is served by [nfsserve](https://github.com/huggingface/nfsserve) from Hugging Face
(BSD-3-Clause), with the changes in `vendor/nfsserve.PATCHES.md`.

Thanks also to the [ntfs-3g](https://github.com/tuxera/ntfs-3g) project, whose tools check our work in
the test suite, and to the [`ntfs`](https://crates.io/crates/ntfs) crate by Colin Finck, which reads
every test volume back independently.

## Trademarks

NTFS, Windows and Microsoft are trademarks of Microsoft Corporation. `ntfs-ai` is an independent project that
works with NTFS volumes; it is not made, sponsored or endorsed by Microsoft.
