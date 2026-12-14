# ntfsw for AI agents

`ntfsw` reads and writes NTFS volumes (Windows drives, or NTFS image files) on macOS and Linux from
the command line. There is no server and no plan format: just commands, `--json` and `--dry-run`.
`<volume>` is an image file or an UNMOUNTED partition such as `/dev/disk4s1`.

## Golden rules

1. **Dry run first, then show the user.** Run every write with `--dry-run` first, show the user what
   it says, and run it for real only after they agree.
2. **Real disks need the serial.** Read it with `sudo ntfsw info /dev/diskNsM`, then pass
   `--allow-device --expect-serial <serial>` on every write. Disk numbers change on replug; the serial
   does not.
3. **Never write to a protected drive.** A `protected` error is final. Do not edit
   `~/.config/ntfsw/protected-volumes` to get around it.
4. **One `find`, one `batch`.** List with `find` instead of walking folders with `ls`, and write with
   one `batch` instead of a loop of `mv`/`mkdir` calls. A batch checks every line first and holds one
   lock.
5. **Use `--json` and branch on `code`.** Never parse the English text. On failure, the object has
   `ok:false`, `code`, `message` and sometimes `fix` (tell the user the `fix` line as it is).
6. **Never retry a refusal blindly.** `hibernated`, `dirty`, `journal_pending` and `bitlocker` need the
   user to do something in Windows. `busy` means wait. `mounted` means `diskutil unmount` first.

## Commands, one example each

```sh
ntfsw help --json                                  # every command: args, flags, writes or not
ntfsw --json info  VOL                             # label, serial, size, free, writable
ntfsw --json ls    VOL /Photos -l                  # one folder
ntfsw --json find  VOL /Photos --ext jpg,heic --older 2010 --type f   # recursive, filtered
ntfsw get   VOL /Docs/a.pdf ~/Downloads/a.pdf      # copy off (never overwrites)
ntfsw put   VOL ~/x.mov /Videos/x.mov              # copy on, verified (never overwrites)
ntfsw mkdir VOL /Photos/2009
ntfsw mv    VOL /old.txt /Archive/old.txt          # rename or move (never overwrites)
ntfsw rm    VOL /Downloads/setup.exe               # a file or an EMPTY folder; permanent
ntfsw touch VOL /a.txt --mtime 1240000000          # set times (Unix seconds)
ntfsw attrib VOL /a.txt +h                         # hidden, read-only, system
ntfsw label VOL BACKUP
ntfsw --dry-run batch VOL plan.txt                 # check and describe every line
ntfsw batch VOL plan.txt                           # run them (or pipe lines on stdin: batch VOL -)
ntfsw undo  VOL                                    # reverse the last batch
ntfsw check VOL                                    # read-only structure check
```

`find` filters: `--name` glob (`*`, `?`, any case), `--ext a,b`, `--min-size`/`--max-size` (`10K`
`5M` `1G`, K = 1024), `--newer`/`--older` (`YYYY` or `YYYY-MM-DD`, UTC, on/after and before),
`--type f|d`. JSON entries: `{path, dir, size, mtime}` (size null for folders, mtime Unix seconds).

## Batch files

One command per line, as on the command line minus `ntfsw` and the volume. Allowed: `mkdir`, `mv`,
`put`, `rm`, `touch`, `attrib` (with flags), `label`, `ln`, `ln -s`, `stream put`, `stream rm`.
Quote names with spaces: `mv "/My Photos/a b.jpg" "/Sorted/a b.jpg"`. Inside double quotes write `\"`
for a quote and `\\` for a backslash. A line starting with `#` is a comment. Paths start with `/`.
One bad line refuses the whole batch with its number and nothing is written. At run time the batch
stops at the first failing line; `entries` says which lines ran (`{line, cmd, ok, error, code}`).

## Recipes

**Sort photos into folders by year.**

```sh
ntfsw --json find VOL / --ext jpg,jpeg,heic --type f > photos.json
python3 - <<'PY' > plan.txt
import json, time
q = lambda p: '"' + p.replace('\\', '\\\\').replace('"', '\\"') + '"'
years = {}
for e in json.load(open("photos.json"))["entries"]:
    if e["path"].startswith("/Photos/"):
        continue
    years.setdefault(time.gmtime(e["mtime"]).tm_year, []).append(e["path"])
if years:
    print("mkdir /Photos")  # drop this line if /Photos already exists
for y, paths in sorted(years.items()):
    print(f"mkdir /Photos/{y}")
    for p in paths:
        print(f"mv {q(p)} {q(f'/Photos/{y}/' + p.rsplit('/', 1)[1])}")
PY
ntfsw --dry-run batch VOL plan.txt    # show the user; two photos with the same name fail here
ntfsw batch VOL plan.txt
```

**Copy every video over 1 GB to the Mac.** Reading needs no batch; `get` never overwrites.

```sh
ntfsw --json find VOL / --ext mp4,mov,mkv,avi --min-size 1G --type f > big.json
python3 -c 'import json; [print(e["path"]) for e in json.load(open("big.json"))["entries"]]' |
  while IFS= read -r p; do ntfsw get VOL "$p" ~/Movies/"${p##*/}"; done
```

**List two drives and find duplicates by name and size.**

```sh
ntfsw --json find VOL1 / --type f > a.json
ntfsw --json find VOL2 / --type f > b.json
python3 - <<'PY'
import json
key = lambda e: (e["path"].rsplit("/", 1)[1].lower(), e["size"])
a = {key(e): e["path"] for e in json.load(open("a.json"))["entries"]}
for e in json.load(open("b.json"))["entries"]:
    if key(e) in a:
        print(a[key(e)], "<->", e["path"])
PY
```

**Rename camera files by date** (`IMG_0412.JPG` to `2009-04-17_IMG_0412.JPG`).

```sh
ntfsw --json find VOL /DCIM --name 'IMG_*' --type f > cam.json
python3 - <<'PY' > plan.txt
import json, time
q = lambda p: '"' + p.replace('\\', '\\\\').replace('"', '\\"') + '"'
for e in json.load(open("cam.json"))["entries"]:
    d, n = e["path"].rsplit("/", 1)
    print(f"mv {q(e['path'])} {q(d + '/' + time.strftime('%Y-%m-%d', time.gmtime(e['mtime'])) + '_' + n)}")
PY
ntfsw --dry-run batch VOL plan.txt && ntfsw batch VOL plan.txt
```

## Undo

`ntfsw undo VOL` reverses the last `batch` on that volume, newest line first (one level only; the next
batch that changes anything replaces the log). It removes folders the batch made (if still empty), moves files back, deletes
files `put` and `ln` made, and restores times, attributes and the label. `rm` and `stream` lines can't
be undone: `batch` prints `line N can't be undone (rm)` before it runs, so tell the user then. Run
`ntfsw --dry-run undo VOL` first. If a later change is in the way, undo reverses the rest, exits with
code `undo_incomplete` and keeps the blocked lines in the log to try again. The log lives on the Mac
(`~/Library/Application Support/ntfsw/undo/<serial>.json`), never on the drive.

`undo` is not `undo-replay`: that one reverses `replay-log` from a file given with `--undo`.

## Codes to branch on

`hibernated` `dirty` `journal_pending` `bitlocker` `full_disk_access` `protected` `serial_mismatch`
`mounted` `busy` `not_found` `exists` `not_empty` `windows_name` `no_space` `invalid_args`
`undo_incomplete` `other`. Meanings are in README.md. Exit status: 0 done, 1 failed, 2 bad arguments.
