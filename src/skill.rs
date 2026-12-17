//! `ntfs-ai skill [install|uninstall] [--project <dir>]`: the agent skill
//! (skills/ntfs-ai/SKILL.md, built into the binary) printed, or copied to
//! where coding agents look for skills.
//!
//! Every agent named here reads the open Agent Skills layout
//! (`<skills dir>/ntfs-ai/SKILL.md`); they differ only in the folder:
//! - `~/.agents/skills`: Codex, OpenCode, pi, Kiro CLI 3.7.1+, Antigravity (workspace form)
//! - `~/.claude/skills`: Claude Code
//! - `~/.gemini/config/skills`: Antigravity app and CLI
//! - `~/.kiro/skills`: Kiro IDE
//!
//! The shared folder is always written; the others only when that agent's own
//! folder (`~/.claude`, `~/.gemini`, `~/.kiro`) exists. A SKILL.md that isn't
//! ours (no `name: ntfs-ai` line) is never overwritten or removed.

use std::path::{Path, PathBuf};

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

pub const SKILL: &str = include_str!("../skills/ntfs-ai/SKILL.md");

/// Skill folders under a home or project directory: (path below it, the
/// agent folder that must exist first, or "" for always, who reads it).
const TARGETS: &[(&str, &str, &str)] = &[
    (".agents/skills", "", "Codex, OpenCode, pi, Kiro CLI, Antigravity"),
    (".claude/skills", ".claude", "Claude Code"),
    (".gemini/config/skills", ".gemini", "Antigravity"),
    (".kiro/skills", ".kiro", "Kiro"),
];

/// In a project, Antigravity reads `.agents/skills`, not `.gemini/config`.
const PROJECT_TARGETS: &[(&str, &str, &str)] = &[
    (".agents/skills", "", "Codex, OpenCode, pi, Kiro CLI, Antigravity"),
    (".claude/skills", ".claude", "Claude Code"),
    (".kiro/skills", ".kiro", "Kiro"),
];

fn is_ours(text: &str) -> bool {
    text.lines().take(10).any(|l| l.trim() == "name: ntfs-ai")
}

/// The SKILL.md paths to write under `base`, with who reads each.
fn targets(base: &Path, project: bool) -> Vec<(PathBuf, &'static str)> {
    let list = if project { PROJECT_TARGETS } else { TARGETS };
    list.iter()
        .filter(|(_, need, _)| need.is_empty() || base.join(need).is_dir())
        .map(|(dir, _, who)| (base.join(dir).join("ntfs-ai").join("SKILL.md"), *who))
        .collect()
}

/// `uninstall`'s part: remove the skill from this account's agent folders.
/// Returns how many it removed (or would remove).
pub fn remove_installed(home: &Path, dry_run: bool) -> BoxResult<usize> {
    let mut n = 0;
    for (path, _) in targets(home, false) {
        if std::fs::read_to_string(&path).is_ok_and(|t| is_ours(&t)) {
            n += 1;
            if dry_run {
                out!("would remove {}", path.display());
            } else {
                std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                let _ = std::fs::remove_dir(path.parent().expect("a skill file has a folder"));
                out!("removed {}", path.display());
            }
        }
    }
    Ok(n)
}

pub fn run(args: &[String], dry_run: bool) -> BoxResult<()> {
    let mut args = args.to_vec();
    let project = match args.iter().position(|a| a == "--project") {
        Some(i) => {
            let dir = args.get(i + 1).cloned().ok_or("--project needs a folder")?;
            args.drain(i..=i + 1);
            Some(PathBuf::from(dir))
        }
        None => None,
    };
    let action = match args.as_slice() {
        [] => {
            print!("{SKILL}");
            return Ok(());
        }
        [a] if a == "install" || a == "uninstall" => a.clone(),
        _ => return Err("usage: ntfs-ai skill [install|uninstall] [--project <dir>]".into()),
    };
    let base = match &project {
        Some(p) if !p.is_dir() => return Err(format!("{}: not a folder", p.display()).into()),
        Some(p) => p.clone(),
        None => PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?),
    };
    crate::invoker::as_invoker(&base, || place(&base, project.is_some(), action == "install", dry_run))?
}

/// Copy the skill to every agent folder under `base`, or remove it from them.
fn place(base: &Path, project: bool, install: bool, dry_run: bool) -> BoxResult<()> {
    let verb = if dry_run { "would " } else { "" };
    for (path, who) in targets(base, project) {
        let existing = std::fs::read_to_string(&path).ok();
        if existing.as_deref().is_some_and(|t| !is_ours(t)) {
            out!("skipped {} ({who}): a different skill already uses that folder", path.display());
            continue;
        }
        if install {
            if existing.as_deref() == Some(SKILL) {
                out!("up to date: {} ({who})", path.display());
                continue;
            }
            if !dry_run {
                std::fs::create_dir_all(path.parent().expect("a skill file has a folder"))?;
                // Written beside it and renamed, so an agent never reads half a file.
                let tmp = path.with_extension("md.tmp");
                std::fs::write(&tmp, SKILL)?;
                std::fs::rename(&tmp, &path)?;
            }
            out!("{verb}{} {} ({who})", if existing.is_some() { "update" } else { "install" }, path.display());
        } else if existing.is_some() {
            if !dry_run {
                std::fs::remove_file(&path)?;
                let _ = std::fs::remove_dir(path.parent().expect("a skill file has a folder"));
            }
            out!("{verb}remove {} ({who})", path.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_installs_and_removes_it_as_the_user() {
        let root = crate::invoker::sys::PretendRoot::new("skill");
        let file = root.0.join(".agents/skills/ntfs-ai/SKILL.md");
        let project = ["--project".to_string(), root.0.to_string_lossy().into_owned()];
        for (action, there) in [("install", true), ("uninstall", false)] {
            run(&[&[action.to_string()], &project[..]].concat(), false).unwrap();
            assert_eq!(root.open(|| file.exists()), there, "{action}");
        }
    }

    #[test]
    fn skill_names_itself_and_lists_every_command() {
        assert!(is_ours(SKILL), "SKILL.md must start with name: ntfs-ai");
        for c in crate::help::COMMANDS {
            // Commands an agent has no use for are left to `help --json`.
            if matches!(c.name, "autostart" | "uninstall" | "demo" | "replay-log" | "undo-replay" | "open" | "format" | "rescue" | "changes" | "owner" | "xattrs" | "streams" | "stream" | "ln" | "help" | "skill" | "mcp") {
                continue;
            }
            assert!(SKILL.contains(&format!("ntfs-ai {}", c.name)) || SKILL.contains(&format!("ntfs-ai --json {}", c.name)) || SKILL.contains(&format!("ntfs-ai --dry-run {}", c.name)),
                "SKILL.md has no example of `{}`", c.name);
        }
    }

    #[test]
    fn install_skips_absent_agents_and_never_overwrites_a_stranger() {
        let home = std::env::temp_dir().join(format!("ntfs-ai-skill-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        let t = targets(&home, false);
        assert_eq!(t.len(), 2, "shared folder plus Claude Code only: {t:?}");
        std::fs::create_dir_all(t[1].0.parent().unwrap()).unwrap();
        std::fs::write(&t[1].0, "---\nname: someone-else\n---\n").unwrap();
        assert!(!is_ours(&std::fs::read_to_string(&t[1].0).unwrap()));
        std::fs::remove_dir_all(&home).unwrap();
    }
}
