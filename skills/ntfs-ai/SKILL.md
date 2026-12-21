---
name: ntfs-ai
description: Read and safely write Windows (NTFS) drives and NTFS disk images from macOS or Linux with the ntfs-ai command. Use when the user wants to look through, search, copy from, copy to, organize, rename, sort or clean up files on an old Windows hard drive, USB stick or external disk (photos, videos, documents), check whether a drive will open cleanly on Windows, or undo such changes. Do not use for APFS, HFS+, exFAT or FAT drives.
license: MIT OR Apache-2.0
compatibility: Needs the ntfs-ai binary on PATH (macOS or Linux). Real disks need root (sudo); image files do not.
---

# ntfs-ai: let agents handle old Windows drives safely

`ntfs-ai` reads and writes NTFS volumes from the command line: no kernel extension, no server. You
drive it with plain commands, `--json` output and `--dry-run`. `VOL` below is an NTFS image file,
an UNMOUNTED partition such as `/dev/disk4s1`, or the drive's name such as `"OLD PC"` (any case). When two
drives share a name the command fails with `ambiguous_name`: use the device. `format` never takes a name.

Start with `ntfs-ai help --json`: it lists every command, its arguments and flags, and whether it
changes the volume.

## Golden rules

1. **Dry run first, then show the user.** Run every write with `--dry-run`, show the user what it
   says, and run it for real only after they agree.
2. **Real disks need the serial.** Find the drive with `ntfs-ai --json drives`, read its serial with
   `sudo ntfs-ai --json info VOL`, then pass `--allow-device --expect-serial <serial>` on
   every write. Disk numbers change on replug; the serial does not.
3. **Never write to a protected drive.** A `protected` error is final. Never edit
   `~/.config/ntfs-ai/protected-volumes` to get around it. If it comes with a `fix`, show it to the
   user: the list is theirs to change.
4. **One `find`, one `batch`.** List with `find`, not a walk of `ls` calls. Write with one `batch`,
   not a loop of `mv`/`mkdir` calls: a batch checks every line first, holds one lock, and can be undone.
5. **Use `--json` and branch on `code`.** Never parse the English text. A failure has `ok:false`,
   `code`, `message` and sometimes `fix`: tell the user the `fix` line as it is.
6. **Never retry a refusal blindly.** `hibernated`, `dirty`, `journal_pending` and `bitlocker` need the
   user to do something in Windows. `busy` means wait. `mounted` means `diskutil unmount` first.
7. **Never overwrite, never guess.** `get`, `put` and `mv` refuse to overwrite. `rm` is permanent and
   can't be undone: confirm each one with the user.

## Commands

```sh
ntfs-ai --json drives                                # NTFS drives plugged in, with serials
ntfs-ai --json info  VOL                             # label, serial, size, free, writable
ntfs-ai --json ls    VOL /Photos -l                  # one folder
ntfs-ai --json find  VOL /Photos --ext jpg,heic --older 2010 --type f   # recursive, filtered
ntfs-ai get   VOL /Docs/a.pdf ~/Downloads/a.pdf      # copy off (never overwrites)
ntfs-ai put   VOL ~/x.mov /Videos/x.mov              # copy on, read back and compared (never overwrites)
ntfs-ai mkdir VOL /Photos/2009
ntfs-ai mv    VOL /old.txt /Archive/old.txt          # rename or move (never overwrites)
ntfs-ai rm    VOL /Downloads/setup.exe               # a file or an EMPTY folder; permanent
ntfs-ai touch VOL /a.txt --mtime 1240000000          # set times (Unix seconds)
ntfs-ai attrib VOL /a.txt +h                         # hidden, read-only, system
ntfs-ai label VOL BACKUP
ntfs-ai fix-permissions VOL                          # let every Windows user open what 0.3 and earlier saved
ntfs-ai --dry-run batch VOL plan.txt                 # check and describe every line
ntfs-ai batch VOL plan.txt                           # run them (or pipe lines on stdin: batch VOL -)
ntfs-ai undo  VOL                                    # reverse the last batch
ntfs-ai check VOL                                    # read-only structure check
ntfs-ai --json windows-ready VOL --plan fix.txt      # will Windows open it cleanly? plan = fix batch
ntfs-ai mount VOL                                    # open in Finder, read-only (--write to allow writes; needs macOS 13.3 or later)
```

`find` filters: `--name` glob (`*`, `?`, any case), `--ext a,b`, `--min-size`/`--max-size` (`10K`
`5M` `1G`, K = 1024), `--newer`/`--older` (`YYYY` or `YYYY-MM-DD`, UTC), `--type f|d`. JSON entries:
`{path, dir, size, mtime}` (size null for folders, mtime in Unix seconds).

## Batch files

One command per line, as on the command line minus `ntfs-ai` and the volume. Allowed: `mkdir`, `mv`,
`put`, `rm`, `touch`, `attrib`, `label`, `ln`, `ln -s`, `stream put`, `stream rm`. Quote names with
spaces: `mv "/My Photos/a b.jpg" "/Sorted/a b.jpg"`; inside double quotes write `\"` and `\\`. Lines
starting with `#` are comments. Paths start with `/`. One bad line refuses the whole batch, with its
line number, before anything is written. `entries` in the JSON says which lines ran.

`ntfs-ai undo VOL` reverses the last batch (one level). `rm` and `stream` lines can't be undone, and
`batch` says so before it runs: tell the user.

## Recipe: sort photos into folders by year

```sh
ntfs-ai --json find VOL / --ext jpg,jpeg,heic --type f > photos.json
python3 - <<'PY' > plan.txt
import json, time
q = lambda p: '"' + p.replace('\\', '\\\\').replace('"', '\\"') + '"'
years = {}
for e in json.load(open("photos.json"))["entries"]:
    if not e["path"].startswith("/Photos/"):
        years.setdefault(time.gmtime(e["mtime"]).tm_year, []).append(e["path"])
if years:
    print("mkdir /Photos")  # drop this line if /Photos already exists
for y, paths in sorted(years.items()):
    print(f"mkdir /Photos/{y}")
    for p in paths:
        print(f"mv {q(p)} {q(f'/Photos/{y}/' + p.rsplit('/', 1)[1])}")
PY
ntfs-ai --dry-run batch VOL plan.txt    # show the user first
ntfs-ai batch VOL plan.txt
```

More recipes (copy every big video off, find duplicates across two drives, rename camera files by
date) are in the project's AGENTS.md.

## Codes to branch on

`hibernated` `dirty` `journal_pending` `bitlocker` `full_disk_access` `protected` `serial_mismatch`
`mounted` `busy` `not_found` `exists` `not_empty` `windows_name` `no_space` `invalid_args`
`undo_incomplete` `other`. Exit status: 0 done, 1 failed, 2 bad arguments.

## MCP (optional)

`ntfs-ai mcp` runs the same commands as an MCP server over stdio, with writes defaulting to dry
runs. The CLI above is the primary interface; use MCP only when your agent can't run commands.
