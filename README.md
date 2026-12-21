<h1 align="center">ntfs-ai</h1>

<p align="center"><b>Old drive in. Memories out.</b><br>Let AI help you manage your old Windows (NTFS) hard drives.</p>

<p align="center">
  <img src="assets/brand/old-drive-in.gif" alt="You ask your agent to find every photo from the 2000s on your old drive. It finds 1,284 and asks before copying them. You say yes, the photos fly from the drive into Pictures, and the drive is untouched." width="640"><br>
  <sub>An illustration. Your agent's words will vary.</sub>
</p>

<p align="center">
  <a href="https://ntfs-ai.abediaz.ai"><b>Website</b></a> ·
  <a href="#quick-start"><b>Quick start</b></a> ·
  <a href="#for-ai-agents"><b>For AI agents</b></a> ·
  <a href="#what-leaves-your-computer"><b>Privacy</b></a> ·
  <a href="#commands"><b>Commands</b></a> ·
  <a href="#how-it-compares"><b>How it compares</b></a> ·
  <a href="docs/guide.md"><b>Guide</b></a>
</p>

<p align="center">
  <img alt="License: MIT or Apache-2.0" src="https://img.shields.io/badge/license-MIT%20%7C%20Apache--2.0-2BA39A">
  <img alt="Pure Rust" src="https://img.shields.io/badge/pure-Rust-F2A541">
  <img alt="macOS and Linux" src="https://img.shields.io/badge/runs%20on-macOS%20%7C%20Linux-1D2F4A">
  <img alt="Agent skill and MCP" src="https://img.shields.io/badge/AI%20agents-skill%20%2B%20MCP-D9776B">
</p>

Somewhere in a drawer there's a drive you haven't plugged in for years. It holds a life: photos from
past decades, the home video of a birthday nobody remembers filming, the movie you forgot you
downloaded, school papers, the family recipes. `ntfs-ai` lets your AI agent open that drive, find what
matters and bring it back, with every change checked first, and nothing on the drive touched when you're
only looking.

It also lets you clean up. Delete the .mp3s you regret ever having without reformatting and erasing
the whole drive, and without digging out an old Windows computer to boot it up.

<p align="center">
  <img src="assets/brand/memories.jpg" alt="Old photos, a home video, a burned CD and a recipe card, rediscovered" width="80%">
</p>

### What it looks like

You just talk to your agent. It does the careful work.

> **You:** Find every photo from the 2000s on my old drive and copy them to my Mac.
>
> **Agent:** Your drive "OLD PC" has 1,284 photos from 2000 to 2009, mostly in My Pictures. I'll copy
> them to Pictures/Recovered on your Mac. Nothing on the drive will change. Go ahead?
>
> **You:** Yes.
>
> **Agent:** Done. All 1,284 photos are in Pictures/Recovered, sorted by year. The drive is untouched.

> **You:** Delete the old .mp3s in the Music folder. I don't want them anymore.
>
> **Agent:** That's 3,402 files, 14 GB. Here's the list. Deleting can't be undone, so please confirm.
>
> **You:** Delete them.
>
> **Agent:** Done. 14 GB freed, everything else exactly as it was. No reformat, no Windows PC needed.

<sub>These conversations are examples. Your agent's words will vary.</sub>

<details>
<summary>What the agent runs behind the scenes</summary>

```sh
sudo ntfs-ai --json find "OLD PC" / --ext jpg,jpeg --newer 2000 --older 2010 --type f
sudo ntfs-ai get "OLD PC" "/My Pictures/2004/beach.jpg" ~/Pictures/Recovered/2004/beach.jpg
```

One `find` lists every match, then one `get` per photo copies it off. Reading never changes the drive.
Deleting goes through `batch` with a dry run first. You never have to type any of this.

</details>

Your agent plans, `ntfs-ai` does the disk work, and every change is dry-run first, verified after,
and undoable where possible. Free, open source, pure Rust. Runs on macOS and Linux, with no driver
or kernel extension.

## How it works

<p align="center">
  <picture>
    <source media="(max-width: 600px)" srcset="assets/brand/how-it-works-phone.png">
    <img src="assets/brand/how-it-works.png" alt="Five steps. You ask: sort my photos by year. Your agent plans: it searches the drive and lists every change. Dry run: ntfs-ai checks every line and writes nothing. You say yes, or no. Sorted: one undo puts it all back." width="100%">
  </picture>
</p>

This is the routine the ntfs-ai skill teaches your agent. Deleting is the exception: it's permanent, and
the dry run says so before you agree.

## Why agents can trust it with your drives

These are memories that exist nowhere else, so every write is built to be careful.

- **Dry run first.** Every write takes `--dry-run`, which opens the drive read-only and reports exactly
  what would change. The MCP server's write tools do a dry run unless told otherwise.
- **Never the wrong drive.** Writes to a real disk need the drive's NTFS serial number, so a replug that
  renumbers disks can't redirect them. Drives on your protected list are never written.
- **Never overwrites.** Copying onto an existing name, removing a non-empty folder or touching NTFS
  system files is refused.
- **Every file it writes is verified.** `put` reads the file back and compares it byte for byte before it says done.
- **Windows-safe.** A drive Windows left hibernated, dirty or mid-journal is refused before any byte is
  written. `windows-ready` tells you if Windows will open the drive cleanly, and why not.
- **Undo.** `batch` runs many changes under one lock and keeps an undo log on the Mac, never on the drive.
- **Power-cut tested.** Writes were cut off at random points and each image went to Windows `chkdsk`:
  every volume came back clean, with no file lost.

## What leaves your computer

- **ntfs-ai sends nothing.** No account, no telemetry, no update checks. If it crashes, it offers you a
  link to a bug report with names and paths removed, and nothing goes anywhere unless you open it.
- **Your AI agent sends what it reads to help you.** That usually means the names, sizes and dates of the
  files it finds, plus anything it opens to look inside. That goes to the company that runs its AI model.
  Copying a photo with ntfs-ai doesn't show the photo to the model.

Want it all to stay home? Use an agent with a model that runs on your own computer, or run the commands
yourself.

## Quick start

**The Mac app.** Plug in a Windows drive, press Open, and it opens in Finder.

```sh
curl -fsSL https://github.com/abe238/ntfs-ai/releases/latest/download/ntfs-ai-app-macos.tar.gz |
  tar -xz -C /Applications && open /Applications/ntfs-ai.app
```

It lives in your menu bar: open a drive, check it, undo the last changes, and eject safely. Opening
is read-only unless you choose Change files. The app asks for your password once, until you quit it, because
reading a raw disk needs it. The first time, macOS also wants ntfs-ai turned on in System Settings > Privacy &
Security > Full Disk Access; the app takes you there. Updating from 0.2.0 or older, remove it from that list
and add it again, one last time.

**The command line,** for your AI agent and for you.

```sh
sudo mkdir -p /usr/local/bin
curl -fsSL https://github.com/abe238/ntfs-ai/releases/latest/download/ntfs-ai-macos-universal.tar.gz |
  sudo tar -xz -C /usr/local/bin ./ntfs-ai     # Linux: use ntfs-ai-linux-x86_64.tar.gz

ntfs-ai skill install              # teach your agents (Claude Code, Codex, OpenCode, pi, Kiro, Antigravity)
ntfs-ai demo                       # make a sample NTFS image to try commands on
```

Both macOS downloads run on Apple silicon and Intel. Checksums are on the
[releases page](https://github.com/abe238/ntfs-ai/releases). On a Mac, use the commands above: macOS
blocks copies downloaded with a browser, because they are not signed with an Apple Developer ID.

To build it yourself with [Rust](https://rustup.rs) instead:

```sh
git clone https://github.com/abe238/ntfs-ai
cargo install --locked --path ntfs-ai          # installs to ~/.cargo/bin
```

## Use it on a real drive

```sh
ntfs-ai drives                                    # the Windows drives plugged in, by name
diskutil unmount "OLD PC"                         # take the drive from macOS first
sudo ntfs-ai info "OLD PC"                        # size, free space, serial
sudo ntfs-ai --allow-device --expect-serial <serial> put "OLD PC" song.flac /Music/song.flac
```

`<volume>` in every command is the drive's name, its unmounted partition (`/dev/diskNsM`) or an NTFS
image file. If two drives share a name, `ntfs-ai` lists them and stops; it never picks one for you. Reading
a real disk needs `sudo`. To keep a drive safe from all writes, add a `label:<name>` or
`serial:<serial>` line to `~/.config/ntfs-ai/protected-volumes`.

## For AI agents

- **Skill:** `ntfs-ai skill install` adds the ntfs-ai skill to every agent it finds on your account
  (`--project <dir>` for one project). It teaches the safe workflow: dry run, serial, one `find`, one
  `batch`, branch on `--json` error codes.
- **MCP server (optional):** `claude mcp add ntfs-ai -- ntfs-ai mcp`, `codex mcp add ntfs-ai -- ntfs-ai mcp`,
  or `{"mcpServers":{"ntfs-ai":{"command":"ntfs-ai","args":["mcp"]}}}` for any other client.
- **Shell:** `--json` prints one JSON object per command with a stable error `code`, and never stops to
  ask a question. `ntfs-ai help --json` lists every command as data.

Recipes (sort photos by year, copy every large video, find duplicates across drives) are in
[AGENTS.md](AGENTS.md).

## Commands

| Command | What it does |
|---|---|
| `info <volume>` | Label, serial, size, free space, and whether it can be written |
| `ls <volume> [path] [-l]` | List a folder |
| `find <volume> [dir]` | Everything under a folder, recursively. Filters: `--name`, `--ext`, `--min-size`, `--max-size`, `--newer`, `--older`, `--type f\|d` |
| `get <volume> <ntfs-path> <local>` | Copy a file to the Mac (never overwrites) |
| `put <volume> <local> <ntfs-path>` | Copy a file onto the drive, then verify it (never overwrites) |
| `mkdir <volume> <ntfs-path>` | Make a folder |
| `mv <volume> <old> <new>` | Rename or move a file or folder |
| `rm <volume> <ntfs-path>` | Remove a file or an empty folder (permanent) |
| `batch <volume> [file\|-]` | Run many write commands, one per line, all checked first |
| `undo <volume>` | Reverse the last batch where it can be reversed |
| `windows-ready <volume> [--plan <file>]` | Will Windows open this drive cleanly? `--plan` writes a fix batch |
| `fix-permissions <volume>` | Let every Windows user open what ntfs-ai 0.3 and earlier saved |
| `label <volume> <new-label>` | Set the volume label |
| `touch <volume> <path> --mtime <secs>` | Set modification or creation time (`--ctime-created`) |
| `attrib <volume> <path> [+h\|-h] [+r\|-r] [+s\|-s]` | Hidden, read-only and system flags |
| `ln <volume> <existing> <new>` | Hard link, or symbolic link with `-s` |
| `streams` / `stream get\|put\|rm` | List, copy out, write or remove named data streams |
| `xattrs <volume> <path>` | List extended attributes |
| `owner <volume> <path>` | Windows owner, group and permissions |
| `changes <volume>` | The change journal: what changed, when, why (`--since`, `--limit`) |
| `check <volume>` | Read-only check of the volume's structures |
| `replay-log <volume> --undo <file>` | Finish the work Windows left in the journal, saving what it overwrites |
| `undo-replay <volume> <file>` | Put back what `replay-log` overwrote |
| `rescue <device> <out-image>` | Copy every readable byte of a failing drive to an image (`--map`, `--resume`) |
| `format <image-or-device>` | Make a new, empty NTFS volume (erases the target) |
| `mount <volume> [mountpoint]` | Show the volume in Finder; read-only unless `--write` (preview; on a Mac it needs macOS 13.3 or later) |
| `drives` | List attached NTFS partitions (macOS) |
| `open <drive>` | Open a drive in Finder in one step (macOS) |
| `autostart install\|uninstall\|status` | Notify when an NTFS drive is plugged in (macOS) |
| `skill [install\|uninstall]` | Print the agent skill, or add it to your agents |
| `mcp` | Run the MCP server on stdin and stdout |
| `demo [path]` | Make a 64 MB sample NTFS image |
| `uninstall` | Remove what ntfs-ai created on your account |
| `help [--json]` | Every command, as text or data |

**Global options:** `--json` (machine-readable output), `--dry-run` (report, write nothing),
`--allow-device --expect-serial <serial>` (required to write to a real disk), `--min-free <pct>`
(keep this much of the drive free, default 5).

Finder mounting, refusals and their fixes, batch files, error codes, journal replay and testing are
in the [guide](docs/guide.md).

## How it compares

| | ntfs-ai | Paragon NTFS for Mac | Tuxera NTFS for Mac | iBoysoft NTFS for Mac | Mounty + macFUSE |
|---|---|---|---|---|---|
| Price (Dec 2026) | Free | $29.95 once | $28.95 once | $19.95 a year | Free |
| Open source | Yes | No | No | No | Partly (ntfs-3g) |
| Installs a driver | No | Yes | Yes | Yes | Yes (macFUSE) |
| Built for AI agents (skill, MCP, `--json`) | Yes | No | No | No | No |
| Dry run, verified copies, batch undo | Yes | No | No | No | No |
| Full read-write in Finder | Preview | Yes | Yes | Yes | Yes |

Where the others win: they are finished Finder drivers that mount automatically, with no password.
The `ntfs-ai` app asks once each time it starts, and the command line each time you open a USB drive.
`ntfs-ai` is agent first; its Finder write mode is still a preview. It can't yet write into
files Windows stored compressed, open EFS-encrypted files or BitLocker drives, or write a file that
would need more than about 100 fragments (it refuses cleanly).

## FAQ

**Can it wreck my drive?** Looking and copying files off never changes the drive. For changes, ntfs-ai
refuses when something looks wrong: the wrong drive, a drive you've protected, a file that already exists,
or a drive Windows didn't shut down cleanly. Any tool that writes to a disk carries some risk, so if a file
exists nowhere else, copy it off first.

**Can I undo it?** Yes, for the last batch of moves, renames, new folders and copies: `ntfs-ai undo`.
Deletes are permanent, and the dry run tells you which lines can't be undone before you agree.

**Do I need a Windows PC?** Usually not. The exception is a drive Windows left hibernated, or one that
needs a repair. ntfs-ai won't write to it until Windows has finished with it, and it tells you exactly what
to run there.

**Will my photos be uploaded?** Not by ntfs-ai. Your AI agent does send what it reads to its model, such as
file names. See [What leaves your computer](#what-leaves-your-computer).

**Do I have to know any commands?** No. Install it, run `ntfs-ai skill install` once, then ask your agent in
plain words.

**My drive is failing. Can it help?** If it clicks, grinds or keeps dropping out and the files matter, stop
and talk to a data recovery service first. Every extra read can make it worse. If it still reads,
`ntfs-ai rescue` copies every readable byte to an image file, so you can work from the copy.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT),
at your option. Copyright 2026 the ntfs-ai contributors. Any contribution you submit is licensed the
same way, without additional terms.

Third-party code and its licenses are listed in [NOTICE](NOTICE) and
[THIRD-PARTY-LICENSES.md](THIRD-PARTY-LICENSES.md).

## Credits

The NTFS engine is [rust-fs-ntfs](https://github.com/antimatter-studios/rust-fs-ntfs) by Chris Thomas
(antimatter-studios), with our changes in `engine/PATCHES.md`. The Finder mount uses
[nfsserve](https://github.com/huggingface/nfsserve) from Hugging Face. Thanks to the
[ntfs-3g](https://github.com/tuxera/ntfs-3g) project and Colin Finck's
[`ntfs`](https://crates.io/crates/ntfs) crate, which check our work in the tests.

## Trademarks

NTFS, Windows, BitLocker and Microsoft are trademarks of Microsoft Corporation. Apple, Mac, macOS and
Finder are trademarks of Apple Inc., registered in the U.S. and other countries. Linux is the
registered trademark of Linus Torvalds in the U.S. and other countries. All other product names,
including the AI agents and NTFS tools named above, are trademarks of their respective owners.
`ntfs-ai` is an independent project and is not made, sponsored or endorsed by any of them.
