//! `ntfs-ai help [--json]`: the usage text, or every command as data for a
//! program (an AI agent) to read: name, arguments, its own flags, whether it
//! changes the volume, and one line on what it does.

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

pub struct Command {
    pub name: &'static str,
    pub args: &'static str,
    pub flags: &'static [&'static str],
    pub writes: bool,
    pub summary: &'static str,
}

const fn c(name: &'static str, args: &'static str, flags: &'static [&'static str], writes: bool, summary: &'static str) -> Command {
    Command { name, args, flags, writes, summary }
}

/// Flags every command that changes a volume takes. `--json` works everywhere.
const W: &[&str] = &["--dry-run", "--allow-device", "--expect-serial <serial>"];

/// Every command, in the order the usage text lists them. A unit test keeps
/// this, the usage text and the crash report's command list in step.
pub const COMMANDS: &[Command] = &[
    c("info", "<volume>", &[], false, "volume label, serial, size, free space, and whether it can be written"),
    c("ls", "<volume> [path]", &["-l"], false, "list a directory (default /)"),
    c("find", "<volume> [dir]", &["--name <glob>", "--ext <a,b>", "--min-size <n>", "--max-size <n>", "--newer <date>", "--older <date>", "--type f|d"], false, "list everything under a directory, recursively, with filters"),
    c("windows-ready", "<volume>", &["--plan <file>"], false, "will Windows open this drive cleanly? names, case clashes, long paths, permissions, Mac clutter, dirty flag; --plan writes a fix batch"),
    c("get", "<volume> <ntfs-path> <local>", &[], false, "copy a file out (refuses to overwrite <local>)"),
    c("streams", "<volume> <path>", &[], false, "list a file's named data streams with sizes"),
    c("stream", "get|put|rm <volume> <path> <name> [<local>]", W, true, "copy a named stream out (get, read-only), write one in (put) or remove one (rm)"),
    c("xattrs", "<volume> <path>", &[], false, "list extended attributes"),
    c("owner", "<volume> <path>", &[], false, "the file's Windows owner, group and permissions"),
    c("changes", "<volume>", &["--since <usn>", "--limit <n>"], false, "the change journal: what changed, when, why"),
    c("rescue", "<device-or-image> <out-image>", &["--map <file>", "--resume"], false, "copy every readable byte of a failing drive to a new image"),
    c("put", "<volume> <local> <ntfs-path>", &["--dry-run", "--allow-device", "--expect-serial <serial>", "--min-free <pct>"], true, "copy a file in (refuses to overwrite), then verify it"),
    c("mkdir", "<volume> <ntfs-path>", W, true, "make one directory"),
    c("rm", "<volume> <ntfs-path>", W, true, "remove a file or an empty directory"),
    c("mv", "<volume> <old> <new>", W, true, "rename or move (refuses to overwrite)"),
    c("fix-permissions", "<volume>", W, true, "let every Windows user open what ntfs-ai 0.3 and earlier saved"),
    c("label", "<volume> <new-label>", W, true, "set the volume label"),
    c("attrib", "<volume> <path> [+h|-h] [+r|-r] [+s|-s]", W, true, "set or clear hidden, read-only, system; with no flags, print them (read-only)"),
    c("touch", "<volume> <path>", &["--mtime <unix-seconds>", "--ctime-created <unix-seconds>", "--dry-run", "--allow-device", "--expect-serial <serial>"], true, "set the modification and/or creation time"),
    c("ln", "<volume> <existing> <new> | -s <volume> <target> <new>", W, true, "make a hard link, or with -s a symbolic link"),
    c("batch", "<volume> [file|-]", &["--dry-run", "--allow-device", "--expect-serial <serial>", "--min-free <pct>"], true, "run many write commands, one per line (stdin by default), checked first, with one lock; undoable"),
    c("undo", "<volume>", W, true, "reverse the last batch on this volume, where it can be reversed"),
    c("format", "<image-or-device>", &["--label <label>", "--cluster <bytes>", "--force", "--erase <device>", "--dry-run", "--allow-device"], true, "make a new, empty NTFS volume (erases the target)"),
    c("drives", "", &[], false, "list attached NTFS partitions (macOS, needs sudo)"),
    c("open", "<drive>", &["--write", "--expect-serial <serial>"], false, "open a drive in Finder in one step (macOS)"),
    c("autostart", "install|uninstall|status", &[], false, "a LaunchAgent that offers `ntfs-ai open` when an NTFS drive is plugged in (macOS)"),
    c("demo", "[path]", &[], false, "make a small sample NTFS image to try commands on"),
    c("uninstall", "", &["--dry-run"], false, "remove what ntfs-ai created on this account"),
    c("mount", "<volume> [mountpoint]", &["--write", "--allow-device", "--expect-serial <serial>"], false, "show the volume in Finder; read-only unless --write"),
    c("check", "<volume>", &[], false, "read-only check of the volume's structures"),
    c("replay-log", "<volume>", &["--undo <file>", "--dry-run"], true, "redo what the Windows journal holds, saving what it overwrites to <file>"),
    c("undo-replay", "<volume> <file>", &[], true, "put back what a replay-log overwrote"),
    c("help", "", &["--json"], false, "this list; with --json, as data"),
    c("skill", "[install|uninstall]", &["--project <dir>", "--dry-run"], false, "print the agent skill, or add it to Claude Code, Codex, OpenCode, pi, Kiro and Antigravity"),
    c("mcp", "", &[], false, "an MCP server on stdin/stdout: these commands as tools for AI clients; writes are dry runs unless dry_run is false"),
];

pub fn run(rest: &[String]) -> BoxResult<()> {
    if !rest.is_empty() {
        return Err("help takes no arguments (add --json for the list as data); see --help".into());
    }
    if !crate::json_mode() {
        print!("{}", crate::USAGE);
        return Ok(());
    }
    for c in COMMANDS {
        let flags: Vec<String> = c.flags.iter().map(|f| crate::json_str(f)).collect();
        crate::emit_entry(format!(
            "{{\"name\":{},\"args\":{},\"flags\":[{}],\"writes\":{},\"summary\":{}}}",
            crate::json_str(c.name), crate::json_str(c.args), flags.join(","), c.writes, crate::json_str(c.summary)
        ));
    }
    crate::emit("every command takes --json; write commands take --dry-run; a /dev volume needs --allow-device --expect-serial <serial> to write".into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::COMMANDS;

    /// The table, the usage text and the crash report's list name the same commands.
    #[test]
    fn table_usage_and_crash_list_agree() {
        let names: Vec<&str> = COMMANDS.iter().map(|c| c.name).collect();
        for n in crate::crash::COMMANDS {
            assert!(names.contains(n), "{n} is dispatched (crash list) but missing from help --json");
        }
        for n in &names {
            assert!(crate::crash::COMMANDS.contains(n), "{n} is in help --json but not in the crash list");
            let in_usage = crate::USAGE.lines().any(|l| l.trim_start().starts_with(&format!("{n} ")) || l.trim() == *n);
            assert!(in_usage, "{n} is missing from USAGE");
        }
    }

    /// The README's command table names every command, so the docs can't fall behind.
    #[test]
    fn readme_lists_every_command() {
        let readme = include_str!("../README.md");
        let rows: Vec<&str> = readme.lines().filter(|l| l.starts_with("| `")).collect();
        for c in COMMANDS {
            let n = c.name;
            let listed = rows.iter().any(|r| {
                r.contains(&format!("`{n} ")) || r.contains(&format!("`{n}`")) || r.contains(&format!("/ `{n} "))
            });
            assert!(listed, "{n} is missing from the README's command table");
        }
    }
}
