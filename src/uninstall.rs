//! `ntfs-ai uninstall`: remove what ntfs-ai itself created on this user's machine (the plug-in
//! notice LaunchAgent, the crash note, its logs and its notice state), and say how to remove
//! the binary. The protected-volumes list is the user's own and stays.

use crate::BoxResult;
use std::path::{Path, PathBuf};

/// Remove `path` (a file, a symlink itself, or a folder), or only say so with `dry_run`.
fn remove(path: &Path, dry_run: bool) -> BoxResult<()> {
    if dry_run {
        out!("would remove {}", path.display());
        return Ok(());
    }
    let is_dir = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir());
    let done = if is_dir { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
    done.map_err(|e| format!("{}: {e}", path.display()))?;
    out!("removed {}", path.display());
    Ok(())
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Folders and files ntfs-ai wrote under `home`: `~/Library/Logs/ntfs-ai*`,
/// `~/Library/Caches/ntfs-ai` and `~/Library/Application Support/ntfs-ai` on
/// macOS, `~/.local/state/ntfs-ai` on Linux.
fn state_paths(home: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if cfg!(target_os = "macos") {
        if let Ok(entries) = std::fs::read_dir(home.join("Library/Logs")) {
            let mut names: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("ntfs-ai"))).collect();
            names.sort();
            found.extend(names);
        }
        found.push(home.join("Library/Caches/ntfs-ai"));
        found.push(home.join("Library/Application Support/ntfs-ai")); // batch undo logs
    } else {
        found.push(home.join(".local/state/ntfs-ai"));
    }
    found.into_iter().filter(|p| exists(p)).collect()
}

/// Remove the files ntfs-ai wrote under `home`, the crash `note` and the skill; returns how many.
fn clear(home: &Path, note: Option<PathBuf>, dry_run: bool) -> BoxResult<usize> {
    let mut targets = state_paths(home);
    if let Some(note) = note.filter(|n| exists(n)) {
        if !targets.iter().any(|t| note.starts_with(t)) {
            targets.insert(0, note);
        }
    }
    for t in &targets {
        remove(t, dry_run)?;
    }
    Ok(targets.len() + crate::skill::remove_installed(home, dry_run)?)
}

pub fn run(args: &[String], dry_run: bool) -> BoxResult<()> {
    if !args.is_empty() {
        return Err("uninstall takes no arguments (it accepts --dry-run and --json); see --help".into());
    }
    let home = crate::invoker::env_home().ok_or("HOME is not set")?;
    let mut found: usize = 0;
    if cfg!(target_os = "macos") {
        let agent = crate::drives::agent_path()?;
        if exists(&agent) {
            found += 1;
            if dry_run {
                out!("would remove {}", agent.display());
            } else {
                crate::drives::autostart_uninstall()?; // unloads it, then prints "removed <path>"
            }
        }
    }
    found += crate::invoker::as_invoker(&home, || clear(&home, crate::crash::note_path(), dry_run))??;
    if found == 0 {
        out!("nothing to remove: ntfs-ai has not created anything on this account");
    }
    let protected = crate::protected_list_path();
    if exists(&protected) {
        out!("left in place: {} (your protected-drives list; delete it yourself if you want it gone)", protected.display());
    }
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "ntfs-ai".into());
    out!("To finish, delete the ntfs-ai binary: {exe}");
    if exe.contains("/Cellar/") || exe.contains("/homebrew/") {
        out!("It looks like Homebrew installed it: run `brew uninstall ntfs-ai`");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_clears_the_users_files_as_the_user() {
        let root = crate::invoker::sys::PretendRoot::new("uninstall");
        let state = root.0.join(if cfg!(target_os = "macos") { "Library/Application Support/ntfs-ai" } else { ".local/state/ntfs-ai" });
        let outside = root.0.with_extension("kept");
        std::fs::create_dir_all(outside.join("undo")).unwrap();
        root.open(|| {
            std::fs::create_dir_all(&state).unwrap();
            std::os::unix::fs::symlink(&outside, state.join("link")).unwrap();
        });
        run(&[], true).unwrap();
        assert!(root.open(|| state.exists()), "a dry run removed something");
        run(&[], false).unwrap();
        assert!(!root.open(|| state.exists()));
        assert!(outside.join("undo").exists(), "followed a link out of the folder");
    }
}
