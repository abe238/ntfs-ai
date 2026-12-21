//! `ntfs-ai windows-ready`: will Windows open this drive cleanly? Read-only.
//!
//! One pass over the volume answers it: the volume check and the dirty flag,
//! names Windows can't open, two names in one folder that differ only by
//! case (Windows sees one of them), paths too long for Explorer, and Mac
//! clutter (`._` files, `.DS_Store`, Spotlight and Trash folders). With
//! `--plan <file>` it also writes a batch file that fixes what can be fixed:
//! clutter is removed and bad names are renamed. Preview it with
//! `--dry-run batch` and run it with `batch`. `undo` never gives a file back
//! a name Windows can't use: the engine refuses to write one.

use fs_ntfs::block_io::PathIo;
use fs_ntfs::facade::Filesystem;
use std::collections::{HashMap, HashSet};

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

/// Explorer and most Windows programs stop at 260 UTF-16 units, "E:\" and
/// the final NUL included.
const MAX_PATH: usize = 260;

/// Files the Mac leaves behind that Windows has no use for.
fn clutter_file(name: &str) -> bool {
    name.starts_with("._") || matches!(name, ".DS_Store" | ".apdisk" | ".VolumeIcon.icns" | ".com.apple.timemachine.donotpresent")
}

/// Folders the Mac makes at the top of a drive. (`__MACOSX`, left by
/// unzipping a Mac zip, counts anywhere.)
fn clutter_dir(name: &str) -> bool {
    matches!(name, ".Spotlight-V100" | ".fseventsd" | ".Trashes" | ".TemporaryItems" | ".DocumentRevisions-V100")
}

#[derive(Debug, Default)]
pub(crate) struct Report {
    pub dirty: bool,
    pub check_problems: usize,
    /// (path, why, new name)
    pub bad_names: Vec<(String, String, String)>,
    /// paths whose names differ only by case from another in the same folder
    pub case_clashes: Vec<(String, String)>,
    pub long_paths: Vec<String>,
    /// what only a Windows administrator can open, folders before their contents
    pub locked: Vec<String>,
    /// clutter paths, deepest first, so a folder comes after its contents
    pub clutter: Vec<String>,
    pub unreadable: u64,
}

impl Report {
    /// Things that make Windows complain, hide a file or refuse one.
    pub fn problems(&self) -> usize {
        usize::from(self.dirty) + self.check_problems + self.bad_names.len() + self.case_clashes.len() + self.locked.len()
    }
    pub fn ready(&self) -> bool {
        self.problems() == 0
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

/// A name Windows can use, as close to `name` as possible.
pub(crate) fn windows_name(name: &str) -> String {
    let mut n: String = name
        .chars()
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32 { '_' } else { c })
        .collect();
    while n.ends_with('.') || n.ends_with(' ') {
        n.pop();
    }
    if n.is_empty() {
        n.push('_');
    }
    if crate::names::problem(&n).is_some() {
        n.insert(0, '_'); // only a reserved name is left: "_CON.txt"
    }
    n
}

/// `name`, or "stem (2).ext", "stem (3).ext"... until it clashes with nothing in `taken` (upper case).
fn unique(name: String, taken: &HashSet<String>) -> String {
    if !taken.contains(&name.to_uppercase()) {
        return name;
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    (2..).map(|i| format!("{stem} ({i}){ext}")).find(|n| !taken.contains(&n.to_uppercase())).unwrap()
}

/// Walk the volume once. Every folder is read once, by record number, so a
/// damaged volume whose folders loop cannot make this run forever.
pub(crate) fn scan(dev: &str) -> BoxResult<Report> {
    let mut io = PathIo::open_ro(std::path::Path::new(dev))?;
    let check = fs_ntfs::fsck::check_io(&mut io)?;
    let mut r = Report { dirty: check.dirty, check_problems: check.findings.len(), ..Report::default() };
    // Versions before 0.4 gave files the permissions meant for system files.
    let system = fs_ntfs::secure::system_security_id_io(&mut io)?;
    let is_locked = |io: &mut PathIo, rec: u64| system.is_some() && fs_ntfs::write::read_security_id_of_record_io(io, rec).is_ok_and(|id| id == system);
    let mut locked: Vec<(usize, String)> = Vec::new();
    let fs = Filesystem::mount(dev)?;
    let root = fs.stat("/")?;
    if is_locked(&mut io, root.file_record_number) {
        locked.push((0, "/".into()));
    }
    let mut visited = HashSet::from([root.file_record_number]);
    // (folder, inside a clutter folder)
    let mut stack = vec![("/".to_string(), false)];
    let mut renames: Vec<(usize, String, String, String)> = Vec::new(); // (depth, path, why, new name)
    let mut clutter: Vec<(usize, String)> = Vec::new();
    while let Some((dir, in_clutter)) = stack.pop() {
        let Ok(list) = fs.read_dir(&dir) else {
            r.unreadable += 1;
            continue;
        };
        let mut list = crate::rust_engine::visible_entries(list, &dir);
        list.sort_by(|a, b| a.name.cmp(&b.name));
        let depth = dir.matches('/').count();
        let mut taken: HashSet<String> = list.iter().map(|e| e.name.to_uppercase()).collect();
        let mut seen: HashMap<String, String> = HashMap::new();
        for e in &list {
            let path = join(&dir, &e.name);
            let Ok(st) = fs_ntfs::read::read_stat(&mut io, e.file_record_number) else {
                r.unreadable += 1;
                continue;
            };
            if is_locked(&mut io, e.file_record_number) {
                locked.push((depth, path.clone()));
            }
            let junk = in_clutter || (!st.is_dir && clutter_file(&e.name)) || (st.is_dir && ((dir == "/" && clutter_dir(&e.name)) || e.name == "__MACOSX"));
            if junk {
                clutter.push((depth, path.clone()));
            } else {
                if let Some(first) = seen.insert(e.name.to_uppercase(), path.clone()) {
                    r.case_clashes.push((first, path.clone()));
                }
                if let Some(why) = crate::names::problem(&e.name) {
                    let new = unique(windows_name(&e.name), &taken);
                    taken.insert(new.to_uppercase());
                    renames.push((depth, path.clone(), why, new));
                } else if 2 + path.encode_utf16().count() + 1 > MAX_PATH {
                    r.long_paths.push(path.clone());
                }
            }
            if st.is_dir && visited.insert(e.file_record_number) {
                stack.push((path, junk));
            }
        }
    }
    // Deepest first: a folder's contents go before the folder, and a renamed
    // folder's contents are renamed while their old path still holds.
    clutter.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    renames.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    locked.sort();
    r.locked = locked.into_iter().map(|(_, p)| p).collect();
    r.clutter = clutter.into_iter().map(|(_, p)| p).collect();
    r.bad_names = renames.into_iter().map(|(_, p, w, n)| (p, w, n)).collect();
    Ok(r)
}

/// A batch word for `s`: single quotes, and a quote inside as '\''.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn parent(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

/// The fix plan: remove clutter, then rename what Windows can't open.
pub(crate) fn plan(r: &Report) -> String {
    let mut s = String::from(
        "# ntfs-ai windows-ready fix plan. Preview: ntfs-ai --dry-run batch <volume> <this file>\n\
         # Run: ntfs-ai batch <volume> <this file>. Renamed files keep their contents. Undo can't\n\
         # give a file back a name Windows can't use, and removed Mac clutter can't come back\n\
         # (the Mac makes it again; Windows has no use for it).\n",
    );
    for p in &r.clutter {
        s.push_str(&format!("rm {}\n", quote(p)));
    }
    for (p, _, new) in &r.bad_names {
        s.push_str(&format!("mv {} {}\n", quote(p), quote(&join(parent(p), new))));
    }
    s
}

fn kind_entry(kind: &str, path: &str, extra: &str) -> String {
    format!("{{\"kind\":{},\"path\":{}{extra}}}", crate::json_str(kind), crate::json_str(path))
}

/// `windows-ready <volume> [--plan <file>]`
pub fn run(dev: &str, rest: &[String]) -> BoxResult<()> {
    let plan_file = match rest {
        [] => None,
        [f, p] if f == "--plan" => Some(p.clone()),
        _ => return Err("windows-ready takes only --plan <file>; see --help".into()),
    };
    let r = scan(dev)?;
    let fixable = r.clutter.len() + r.bad_names.len();
    if let Some(p) = &plan_file {
        if fixable > 0 {
            use std::io::Write;
            let mut f = crate::invoker::as_invoker(std::path::Path::new(p), || std::fs::OpenOptions::new().write(true).create_new(true).open(p))?.map_err(|e| format!("{p}: {e} (the plan never overwrites a file)"))?;
            f.write_all(plan(&r).as_bytes())?;
        }
    }
    let json = crate::json_mode();
    let show = |n: usize, what: &str| out!("{what}: {n}");
    if json {
        if r.dirty {
            crate::emit_entry(kind_entry("dirty", "/", ""));
        }
        for (p, why, new) in &r.bad_names {
            crate::emit_entry(kind_entry("bad_name", p, &format!(",\"why\":{},\"rename_to\":{}", crate::json_str(why), crate::json_str(&join(parent(p), new)))));
        }
        for (a, b) in &r.case_clashes {
            crate::emit_entry(kind_entry("case_clash", b, &format!(",\"clashes_with\":{}", crate::json_str(a))));
        }
        for p in &r.long_paths {
            crate::emit_entry(kind_entry("long_path", p, ""));
        }
        for p in &r.locked {
            crate::emit_entry(kind_entry("locked", p, ""));
        }
        for p in &r.clutter {
            crate::emit_entry(kind_entry("mac_clutter", p, ""));
        }
    }
    if r.ready() {
        out!("Windows-ready: yes");
    } else {
        out!("Windows-ready: no, {} problem(s)", r.problems());
    }
    out!("volume check: {}", if r.check_problems == 0 { "clean".to_string() } else { format!("{} problem(s); run ntfs-ai check", r.check_problems) });
    out!("dirty flag: {}", if r.dirty { "set (Windows will check the drive when it's plugged in)" } else { "clear" });
    show(r.bad_names.len(), "names Windows can't open");
    if !json {
        for (p, why, new) in r.bad_names.iter().take(20) {
            out!("  {p} ({why}); rename to {new}");
        }
    }
    show(r.case_clashes.len(), "names that differ only by case (Windows shows one)");
    if !json {
        for (a, b) in r.case_clashes.iter().take(20) {
            out!("  {b} and {a}");
        }
    }
    show(r.long_paths.len(), "paths over 260 characters (Explorer may not open them)");
    if !json {
        for p in r.long_paths.iter().take(20) {
            out!("  {p}");
        }
    }
    show(r.locked.len(), "files and folders only a Windows administrator can open");
    if !r.locked.is_empty() {
        if !json {
            for p in r.locked.iter().take(20) {
                out!("  {p}");
            }
        }
        out!("  an earlier ntfs-ai made them; to give them the usual permissions: ntfs-ai fix-permissions {dev}");
    }
    show(r.clutter.len(), "Mac clutter (._ files, .DS_Store, Spotlight and Trash folders)");
    if r.unreadable > 0 {
        out!("{} entries could not be read and were skipped (run ntfs-ai check)", r.unreadable);
    }
    match (&plan_file, fixable) {
        (_, 0) => {}
        (Some(p), _) => out!("fix plan for {fixable} item(s) written to {p}; preview: ntfs-ai --dry-run batch {dev} {p}; run: ntfs-ai batch {dev} {p}"),
        (None, _) => out!("{fixable} item(s) can be fixed: add --plan <file> for a fix plan to run with batch"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_names() {
        assert_eq!(windows_name("a:b?.txt"), "a_b_.txt");
        assert_eq!(windows_name("notes. "), "notes");
        assert_eq!(windows_name("..."), "_");
        assert_eq!(windows_name("con.txt"), "_con.txt");
        assert_eq!(windows_name("ok.jpg"), "ok.jpg");
        let taken: HashSet<String> = ["A_B.TXT", "A_B (2).TXT"].iter().map(|s| s.to_string()).collect();
        assert_eq!(unique("a_b.txt".into(), &taken), "a_b (3).txt");
        assert_eq!(quote("it's"), r"'it'\''s'");
    }
}
