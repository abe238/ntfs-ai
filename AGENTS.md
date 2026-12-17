# ntfs-ai for AI agents

Install the agent skill with `ntfs-ai skill install` (Claude Code, Codex, OpenCode, pi, Kiro,
Antigravity); it carries the essentials of this page.

`ntfs-ai` reads and writes NTFS volumes (Windows drives, or NTFS image files) on macOS and Linux from
the command line. There is no server and no plan format: just commands, `--json` and `--dry-run`.
`<volume>` is an image file, an UNMOUNTED partition such as `/dev/disk4s1`, or a drive's name such as
`"OLD PC"` (any case; `ntfs-ai --json drives` lists them). Two drives with the same name fail with
`ambiguous_name`: use the device. `format` never takes a name.

## Golden rules

1. **Dry run first, then show the user.** Run every write with `--dry-run` first, show the user what
   it says, and run it for real only after they agree.
2. **Real disks need the serial.** Read it with `sudo ntfs-ai info /dev/diskNsM`, then pass
   `--allow-device --expect-serial <serial>` on every write. Disk numbers change on replug; the serial
   does not.
3. **Never write to a protected drive.** A `protected` error is final. Do not edit
   `~/.config/ntfs-ai/protected-volumes` to get around it.
4. **One `find`, one `batch`.** List with `find` instead of walking folders with `ls`, and write with
   one `batch` instead of a loop of `mv`/`mkdir` calls. A batch checks every line first and holds one
   lock.
5. **Use `--json` and branch on `code`.** Never parse the English text. On failure, the object has
   `ok:false`, `code`, `message` and sometimes `fix` (tell the user the `fix` line as it is).
6. **Never retry a refusal blindly.** `hibernated`, `dirty`, `journal_pending` and `bitlocker` need the
   user to do something in Windows. `busy` means wait. `mounted` means `diskutil unmount` first.

## Commands, one example each

```sh
ntfs-ai help --json                                  # every command: args, flags, writes or not
ntfs-ai --json info  VOL                             # label, serial, size, free, writable
ntfs-ai --json ls    VOL /Photos -l                  # one folder
ntfs-ai --json find  VOL /Photos --ext jpg,heic --older 2010 --type f   # recursive, filtered
ntfs-ai get   VOL /Docs/a.pdf ~/Downloads/a.pdf      # copy off (never overwrites)
ntfs-ai put   VOL ~/x.mov /Videos/x.mov              # copy on, verified (never overwrites)
ntfs-ai mkdir VOL /Photos/2009
ntfs-ai mv    VOL /old.txt /Archive/old.txt          # rename or move (never overwrites)
ntfs-ai rm    VOL /Downloads/setup.exe               # a file or an EMPTY folder; permanent
ntfs-ai touch VOL /a.txt --mtime 1240000000          # set times (Unix seconds)
ntfs-ai attrib VOL /a.txt +h                         # hidden, read-only, system
ntfs-ai label VOL BACKUP
ntfs-ai --dry-run batch VOL plan.txt                 # check and describe every line
ntfs-ai batch VOL plan.txt                           # run them (or pipe lines on stdin: batch VOL -)
ntfs-ai undo  VOL                                    # reverse the last batch
ntfs-ai check VOL                                    # read-only structure check
ntfs-ai --json windows-ready VOL --plan fix.txt      # will Windows open it cleanly? plan = fix batch
```

`find` filters: `--name` glob (`*`, `?`, any case), `--ext a,b`, `--min-size`/`--max-size` (`10K`
`5M` `1G`, K = 1024), `--newer`/`--older` (`YYYY` or `YYYY-MM-DD`, UTC, on/after and before),
`--type f|d`. JSON entries: `{path, dir, size, mtime}` (size null for folders, mtime Unix seconds).

`windows-ready` JSON entries: `{kind, path}` with kind `dirty`, `bad_name` (plus `why`, `rename_to`),
`case_clash` (plus `clashes_with`), `long_path` or `mac_clutter`; the first message is
`Windows-ready: yes` or `Windows-ready: no, N problem(s)`. Run the `--plan` file with `batch`.

## Batch files

One command per line, as on the command line minus `ntfs-ai` and the volume. Allowed: `mkdir`, `mv`,
`put`, `rm`, `touch`, `attrib` (with flags), `label`, `ln`, `ln -s`, `stream put`, `stream rm`.
Quote names with spaces: `mv "/My Photos/a b.jpg" "/Sorted/a b.jpg"`. Inside double quotes write `\"`
for a quote and `\\` for a backslash. A line starting with `#` is a comment. Paths start with `/`.
One bad line refuses the whole batch with its number and nothing is written. At run time the batch
stops at the first failing line; `entries` says which lines ran (`{line, cmd, ok, error, code}`).

## Recipes

**Sort photos into folders by year.**

```sh
ntfs-ai --json find VOL / --ext jpg,jpeg,heic --type f > photos.json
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
ntfs-ai --dry-run batch VOL plan.txt    # show the user; two photos with the same name fail here
ntfs-ai batch VOL plan.txt
```

**Copy every video over 1 GB to the Mac.** Reading needs no batch; `get` never overwrites.

```sh
ntfs-ai --json find VOL / --ext mp4,mov,mkv,avi --min-size 1G --type f > big.json
python3 -c 'import json; [print(e["path"]) for e in json.load(open("big.json"))["entries"]]' |
  while IFS= read -r p; do ntfs-ai get VOL "$p" ~/Movies/"${p##*/}"; done
```

**List two drives and find duplicates by name and size.**

```sh
ntfs-ai --json find VOL1 / --type f > a.json
ntfs-ai --json find VOL2 / --type f > b.json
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
ntfs-ai --json find VOL /DCIM --name 'IMG_*' --type f > cam.json
python3 - <<'PY' > plan.txt
import json, time
q = lambda p: '"' + p.replace('\\', '\\\\').replace('"', '\\"') + '"'
for e in json.load(open("cam.json"))["entries"]:
    d, n = e["path"].rsplit("/", 1)
    print(f"mv {q(e['path'])} {q(d + '/' + time.strftime('%Y-%m-%d', time.gmtime(e['mtime'])) + '_' + n)}")
PY
ntfs-ai --dry-run batch VOL plan.txt && ntfs-ai batch VOL plan.txt
```

## Undo

`ntfs-ai undo VOL` reverses the last `batch` on that volume, newest line first (one level only; the next
batch that changes anything replaces the log). It removes folders the batch made (if still empty), moves files back, deletes
files `put` and `ln` made, and restores times, attributes and the label. `rm` and `stream` lines can't
be undone: `batch` prints `line N can't be undone (rm)` before it runs, so tell the user then. Run
`ntfs-ai --dry-run undo VOL` first. If a later change is in the way, undo reverses the rest, exits with
code `undo_incomplete` and keeps the blocked lines in the log to try again. The log lives on the Mac
(`~/Library/Application Support/ntfs-ai/undo/<serial>.json`), never on the drive.

`undo` is not `undo-replay`: that one reverses `replay-log` from a file given with `--undo`.

## MCP server (optional)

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

Tools: `drives`, `info`, `ls`, `find`, `check`, `help` (read-only), `get` and `windows_ready` (never
change the volume, but can make a new file on the Mac), and `put`, `mkdir`, `mv`, `rm`, `touch`, `attrib`, `label`, `batch`, `undo` (writes). **Every write tool
runs as a dry run unless `dry_run` is false**, so show the user the dry run first. A real disk also
needs `expect_serial` (read it with `info`). Real disks still need root, as with the CLI, so a
server started without it can work on image files but not on `/dev` devices.

## Codes to branch on

`hibernated` `dirty` `journal_pending` `bitlocker` `full_disk_access` `protected` `serial_mismatch`
`mounted` `busy` `not_found` `ambiguous_name` `exists` `not_empty` `windows_name` `no_space` `invalid_args`
`undo_incomplete` `other`. Meanings are in [docs/guide.md](docs/guide.md). Exit status: 0 done, 1 failed, 2 bad arguments.
