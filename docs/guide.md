# ntfs-ai guide

The details behind the [README](../README.md): Finder, refusals, batches and undo, error codes,
journal replay, first runs and testing. For agents, see [AGENTS.md](../AGENTS.md).
## In Finder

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

On a Mac, the menu-bar app does all of this with a click: its panel appears when you plug in a Windows drive,
and Open shows the files in Finder. It also checks a drive's health, finishes work Windows left in the journal
(keeping an undo file), reverses the last batch, and ejects safely. Every change asks first, and it can open
at login. Protected drives are never opened. In Finder, right-click a drive and look under Services.

The app asks for your password once, the first time a step needs it, and not again until you quit the app or
the Mac is switched to another user. What that means:

- From the password until you quit, whoever can press the app's buttons can check, open, repair or undo on any
  attached drive that is not protected, without another password. That is anyone at your Mac, and any program
  you gave the Accessibility permission. Quit the app to end it.
- The two entries under Services in Finder can only open a drive for looking and eject it. They use the same
  password.
- The app checks that its own parts are the ones it was built with before it starts anything with your password.
  It can't help if a program replaced the whole app before you typed it. That is true of every app in
  Applications that asks for a password.
- Nothing is installed, and nothing keeps running after you quit the app. If the check can't be done, as in a
  copy you built yourself, the app asks for your password for each step instead.

The same from the command line: `ntfs-ai drives` lists attached NTFS partitions, and `ntfs-ai open "OLD PC"`
asks for your password in the standard macOS dialog, takes macOS's read-only mount away, mounts the
volume with `ntfs-ai` (read-only unless `--write`) and shows it in Finder. `ntfs-ai autostart install` adds a
per-user LaunchAgent that only posts a notification when an NTFS drive appears, offering that command;
the app replaces it. It mounts nothing and keeps nothing running. Protected volumes are never opened.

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
- A USB drive needs your password each time you open it from the command line, as any tool reading a raw disk
  does. The app asks once, until you quit it.
  Disk images need nothing.

## When `ntfs-ai` refuses a drive

Every refusal says why and what to do next:

- Windows left the drive hibernated (Fast Startup) or dirty, or its journal holds unfinished work: the
  message gives the Windows command that fixes it, `powercfg /h off` or `chkdsk /f`.
- A BitLocker drive is refused until you unlock it in Windows. `ntfs-ai` can't read BitLocker drives.
- On macOS, if the system blocks the disk even under `sudo`, the message points you to System Settings >
  Privacy & Security > Full Disk Access for your terminal app.
- A new name Windows can't use is refused, in the CLI and in Finder: the characters `< > : " \ | ? *`,
  control characters, a trailing dot or space, and the reserved names CON, PRN, AUX, NUL, COM1 to COM9
  and LPT1 to LPT9 (with any extension).

## Before you eject: will Windows open it cleanly?

```sh
ntfs-ai windows-ready <volume>                    # read-only: yes, or exactly why not
ntfs-ai windows-ready <volume> --plan fix.txt     # also write a batch that fixes what it can
ntfs-ai fix-permissions <volume>                  # let every Windows user open what 0.3 and earlier saved
ntfs-ai --dry-run batch <volume> fix.txt          # preview the fixes, then run them with batch
```

One pass checks the volume and its dirty flag, names Windows can't open (another tool may have
written them), two names in one folder that differ only by case (Windows shows one of them), paths
over 260 characters (Explorer may not open them), and Mac clutter (`._` files, `.DS_Store`,
`.Spotlight-V100`, `.fseventsd`, `.Trashes`, `__MACOSX`). The plan removes the clutter and renames each bad name
to the nearest name Windows can use. `undo` never gives a file back a name Windows can't use.

## Many changes at once, and undo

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

## Error codes (`--json`)

On failure the JSON object has `"ok":false`, `error` (the full text), `code`, `message` (the text
without the how-to-fix line) and `fix` when there is one. Codes:

| code | meaning |
|---|---|
| `hibernated` | Windows is hibernated or used Fast Startup on this volume (`fix` says what to run) |
| `dirty` | the volume is marked for a check (`fix`: chkdsk) |
| `journal_pending` | the Windows journal holds unfinished work (`fix`: chkdsk) |
| `bitlocker` | a BitLocker drive; unlock it in Windows |
| `full_disk_access` | macOS blocked the disk; give ntfs-ai, or the terminal you run it in, Full Disk Access |
| `protected` | the drive is on `~/.config/ntfs-ai/protected-volumes`; with a `fix`, the list has a UUID that cannot be compared with this drive |
| `serial_mismatch` | `--expect-serial` (or an undo file) names a different volume |
| `mounted` | the device is mounted; unmount it first |
| `busy` | another ntfs-ai command or mount holds the volume |
| `not_found` | the path, drive name or undo log does not exist |
| `ambiguous_name` | two attached drives have that name; use the `/dev` path |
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

## Drives Windows did not shut down cleanly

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

## First time on a new drive

`scripts/real-drive-trial.sh` is a guided first run. It backs up the volume's metadata (reading only),
rehearses a full round of mkdir, copy, rename and delete on a copy of the drive's real structures, and
only then repeats it on the drive with a test file, checking the volume after each step. It finishes
with a timed write. `scripts/replay-log-trial.sh` does the same for a drive whose journal needs a
replay first.

## How copies work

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

## Testing

Every change runs against freshly built NTFS volumes, and each volume is checked several independent
ways after every step. The suite covers Unicode names, a 3,000-file folder, full and fragmented
volumes, Windows 8.3 short names, folder moves, hibernated and dirty volumes, and journal replay on a
volume Windows itself wrote.

On real hardware, the guided first run has passed end to end on two USB drives: a 2 TB drive formatted
at the factory, on macOS, and a 500 GB drive Windows had used for years, on Linux. Each run did a
rehearsal, then copy, verify, rename and delete on the drive itself, then a timed 128 MB write, with
every check clean afterward. Details for contributors are in [TESTING.md](../TESTING.md).
