//! `ntfs-ai find`: every file and folder under a folder, in one call, with
//! filters. Read-only.

use fs_ntfs::block_io::PathIo;
use fs_ntfs::facade::{FileType, Filesystem};
use std::collections::HashSet;
use unicode_normalization::UnicodeNormalization;

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Default)]
struct Filters {
    name: Option<Vec<char>>,
    ext: Vec<String>,
    min_size: Option<u64>,
    max_size: Option<u64>,
    newer: Option<i64>,
    older: Option<i64>,
    dirs: Option<bool>,
}

impl Filters {
    fn keep(&self, name: &str, dir: bool, size: u64, mtime: i64) -> bool {
        if self.dirs.is_some_and(|d| d != dir) {
            return false;
        }
        // Folders have no size or extension: a size or extension filter leaves them out.
        if dir && (self.min_size.is_some() || self.max_size.is_some() || !self.ext.is_empty()) {
            return false;
        }
        let lower = name.to_lowercase();
        if let Some(p) = &self.name {
            if !glob(p, &lower.chars().collect::<Vec<_>>()) {
                return false;
            }
        }
        if !self.ext.is_empty() && !lower.rsplit_once('.').is_some_and(|(_, e)| self.ext.iter().any(|x| x == e)) {
            return false;
        }
        self.min_size.is_none_or(|m| size >= m)
            && self.max_size.is_none_or(|m| size <= m)
            && self.newer.is_none_or(|t| mtime >= t)
            && self.older.is_none_or(|t| mtime < t)
    }
}

/// `*` (any run of characters) and `?` (one character); both sides already lowercase.
fn glob(p: &[char], s: &[char]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, si));
            pi += 1;
        } else if let Some((sp, ss)) = star {
            pi = sp + 1;
            si = ss + 1;
            star = Some((sp, ss + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// "10K", "5M", "1G", "2T" (binary units: K is 1024 bytes), or plain bytes. A trailing B is allowed.
fn size(flag: &str, v: &str) -> BoxResult<u64> {
    let t = v.trim().trim_end_matches(['B', 'b']);
    let (num, mult) = match t.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&t[..t.len() - 1], 1u64 << 10),
        Some('M') => (&t[..t.len() - 1], 1 << 20),
        Some('G') => (&t[..t.len() - 1], 1 << 30),
        Some('T') => (&t[..t.len() - 1], 1 << 40),
        _ => (t, 1),
    };
    num.parse::<u64>().ok().and_then(|n| n.checked_mul(mult))
        .ok_or_else(|| format!("{flag} takes a size such as 500, 10K, 5M or 1G, not {v}").into())
}

/// Days from 1970-01-01 to a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// "YYYY" or "YYYY-MM-DD" as Unix seconds at the start of that day (UTC).
fn date(flag: &str, v: &str) -> BoxResult<i64> {
    let bad = || -> Box<dyn std::error::Error> { format!("{flag} takes a date as YYYY or YYYY-MM-DD, not {v}").into() };
    let parts: Vec<&str> = v.split('-').collect();
    let num = |s: &str, len: usize| -> BoxResult<i64> {
        if s.len() != len || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad());
        }
        s.parse::<i64>().map_err(|_| bad())
    };
    let (y, m, d) = match parts.as_slice() {
        [y] => (num(y, 4)?, 1, 1),
        [y, m, d] => (num(y, 4)?, num(m, 2)?, num(d, 2)?),
        _ => return Err(bad()),
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(bad());
    }
    Ok(days_from_civil(y, m, d) * 86_400)
}

fn parse(rest: &[String]) -> BoxResult<(String, Filters)> {
    let mut f = Filters::default();
    let mut start = None;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        if !a.starts_with("--") {
            if start.is_some() {
                return Err(format!("find takes one folder, not {a} too; see --help").into());
            }
            if !a.starts_with('/') {
                return Err(format!("{a}: NTFS paths start with /").into());
            }
            start = Some(a.nfc().collect::<String>());
            continue;
        }
        let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
        match a.as_str() {
            "--name" => f.name = Some(v.nfc().collect::<String>().to_lowercase().chars().collect()),
            "--ext" => {
                f.ext = v.split(',').map(|e| e.trim().trim_start_matches('.').to_lowercase()).filter(|e| !e.is_empty()).collect()
            }
            "--min-size" => f.min_size = Some(size(a, v)?),
            "--max-size" => f.max_size = Some(size(a, v)?),
            "--newer" => f.newer = Some(date(a, v)?),
            "--older" => f.older = Some(date(a, v)?),
            "--type" => {
                f.dirs = Some(match v.as_str() {
                    "f" => false,
                    "d" => true,
                    _ => return Err(format!("--type takes f (files) or d (folders), not {v}").into()),
                })
            }
            _ => return Err(format!("find: unknown option {a}; see --help").into()),
        }
    }
    Ok((start.unwrap_or_else(|| "/".into()), f))
}

fn join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') { format!("{dir}{name}") } else { format!("{dir}/{name}") }
}

/// `find <volume> [folder] [filters]`: matches under `folder` (default /), each
/// folder's entries in name order, then its subfolders. Every folder is read
/// once, by record number, so a damaged volume whose folders loop cannot
/// make this run forever.
pub fn run(dev: &str, rest: &[String]) -> BoxResult<()> {
    let (start, f) = parse(rest)?;
    let fs = Filesystem::mount(dev)?;
    let top = fs.stat(&start).map_err(|e| crate::extras_write::no_such(e.into()))?;
    if top.file_type != FileType::Directory {
        return Err(format!("{start}: not a directory").into());
    }
    let mut io = PathIo::open_ro(std::path::Path::new(dev))?;
    let mut visited = HashSet::from([top.file_record_number]);
    let mut stack = vec![start];
    let (mut found, mut unreadable) = (0u64, 0u64);
    while let Some(dir) = stack.pop() {
        let mut list = match fs.read_dir(&dir) {
            Ok(l) => crate::rust_engine::visible_entries(l, &dir),
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        list.sort_by(|a, b| a.name.cmp(&b.name));
        let mut subdirs = Vec::new();
        for e in list {
            let path = join(&dir, &e.name);
            // A stale index row can name a record that no longer reads; count it and go on.
            let Ok(st) = fs_ntfs::read::read_stat(&mut io, e.file_record_number) else {
                unreadable += 1;
                continue;
            };
            let mtime = fs_ntfs::read::nt_to_unix(st.modified_nt);
            if f.keep(&e.name, st.is_dir, st.size, mtime) {
                found += 1;
                if crate::json_mode() {
                    let size = if st.is_dir { "null".to_string() } else { st.size.to_string() };
                    crate::emit_entry(format!("{{\"path\":{},\"dir\":{},\"size\":{size},\"mtime\":{mtime}}}", crate::json_str(&path), st.is_dir));
                } else {
                    let size = if st.is_dir { "-".to_string() } else { st.size.to_string() };
                    crate::emit(format!("{path}\t{size}\t{}", crate::rust_engine::utc_minute(mtime)));
                }
            }
            if st.is_dir && visited.insert(e.file_record_number) {
                subdirs.push(path);
            }
        }
        stack.extend(subdirs.into_iter().rev());
    }
    if unreadable > 0 {
        let note = format!("{unreadable} entries could not be read and were skipped (run `ntfs-ai check`)");
        if crate::json_mode() { crate::emit(note) } else { eprintln!("ntfs-ai: {note}") }
    }
    if crate::json_mode() {
        crate::emit(format!("{found} found"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matches_like_a_shell() {
        let g = |p: &str, s: &str| glob(&p.chars().collect::<Vec<_>>(), &s.chars().collect::<Vec<_>>());
        assert!(g("*.jpg", "img_1.jpg") && g("img_?.jpg", "img_1.jpg") && g("*", "") && g("a*b*c", "axxbyyc"));
        assert!(!g("*.jpg", "img_1.jpeg") && !g("img_?.jpg", "img_12.jpg") && !g("a*b", "ac"));
        assert!(g("*a*", "banana") && g("**", "x") && !g("?", ""));
    }

    #[test]
    fn sizes_and_dates() {
        assert_eq!(size("s", "10K").unwrap(), 10 << 10);
        assert_eq!(size("s", "5m").unwrap(), 5 << 20);
        assert_eq!(size("s", "1GB").unwrap(), 1 << 30);
        assert_eq!(size("s", "700").unwrap(), 700);
        assert!(size("s", "1.5G").is_err() && size("s", "x").is_err());
        assert_eq!(date("d", "1970").unwrap(), 0);
        assert_eq!(date("d", "2009-01-01").unwrap(), 1_230_768_000);
        assert_eq!(date("d", "2024-02-29").unwrap(), 1_709_164_800);
        assert!(date("d", "2009-13-01").is_err() && date("d", "09").is_err() && date("d", "2009-1-1").is_err());
    }
}
