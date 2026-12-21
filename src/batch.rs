//! `ntfs-ai batch` runs many write commands on one volume in one go, and
//! `ntfs-ai undo` reverses the last batch.
//!
//! A batch reads one command per line, written as on the command line
//! without `ntfs-ai` and the volume. Every line is checked before anything is
//! written (a bad line refuses the whole batch), then main.rs's safety gate
//! runs once (lock, device identity, Windows state) and the lines run in
//! order inside one write session, stopping at the first failure. Each line
//! that succeeds is recorded in an undo log kept on this computer, never on
//! the drive, under the volume's serial number.

use crate::extras_write::{self, Op};
use crate::invoker::as_invoker;
use crate::rust_engine::{self, split};
use crate::ux::{self, Coded};
use crate::{emit_entry, json_str};
use fs_ntfs::facade::{Attr, FileType, Filesystem};
use fs_ntfs::write::{self, FileAttributesChange, FileTimes};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

const ALLOWED: &str = "mkdir, mv, put, rm, touch, attrib, label, ln, ln -s, stream put, stream rm";

fn coded(code: &'static str, message: String) -> Box<dyn std::error::Error> {
    Box::new(Coded { code, message })
}

fn code_of(msg: &str) -> &'static str {
    let e: Box<dyn std::error::Error> = msg.into();
    ux::error_code(e.as_ref())
}

fn nfc(s: &str) -> String {
    s.nfc().collect()
}

/// One line of a batch: its number in the file, its text, the command and its arguments.
struct Line {
    no: usize,
    text: String,
    cmd: String,
    args: Vec<String>,
}

/// Split a line into words: whitespace separates them, "double" or 'single'
/// quotes keep spaces in one, and a backslash takes the next character as it
/// is (outside single quotes).
fn words(line: &str) -> Result<Vec<String>, String> {
    let (mut out, mut cur, mut in_word, mut quote) = (Vec::new(), String::new(), false, None::<char>);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some('\''), '\'') => quote = None,
            (Some('\''), c) => cur.push(c),
            (Some(_), '"') => quote = None,
            (_, '\\') => {
                cur.push(chars.next().ok_or("the line ends with a lone backslash")?);
                in_word = true;
            }
            (None, '"' | '\'') => {
                quote = Some(c);
                in_word = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            (_, c) => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err("a quote is not closed".into());
    }
    if in_word {
        out.push(cur);
    }
    Ok(out)
}

fn local_file(p: &str) -> Result<(), String> {
    match as_invoker(Path::new(p), || std::fs::metadata(p)).map_err(|e| e.to_string())? {
        Ok(m) if m.is_file() => Ok(()),
        Ok(_) => Err(format!("{p}: not a regular file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(format!("{p}: No such file or directory")),
        Err(e) => Err(format!("{p}: {e}")),
    }
}

/// Check one line without touching the volume: a batch command, the right
/// arguments, NTFS paths that start with /, names Windows can use, and the
/// local files `put` and `stream put` read.
fn check_line(cmd: &str, args: &[String]) -> Result<(), String> {
    let count = |n: usize| if args.len() == n { Ok(()) } else { Err(format!("{cmd} takes {n} argument(s) in a batch; see --help")) };
    let mut paths: Vec<String> = Vec::new();
    match cmd {
        "mkdir" | "rm" => {
            count(1)?;
            paths.push(args[0].clone());
        }
        "mv" => {
            count(2)?;
            paths.extend(args.iter().cloned());
        }
        "put" => {
            count(2)?;
            local_file(&args[0])?;
            paths.push(args[1].clone());
        }
        "label" | "attrib" | "touch" | "ln" | "stream" => match extras_write::parse(cmd, args).map_err(|e| e.to_string())? {
            Op::ShowAttrib(_) => return Err("attrib in a batch needs a change such as +h or -r; see --help".into()),
            Op::FixPermissions => unreachable!("not one of these commands"),
            Op::Label(_) => {}
            Op::Attrib { path, .. } | Op::Touch { path, .. } | Op::StreamRm { path, .. } => paths.push(path),
            Op::Link { existing, new } => paths.extend([existing, new]),
            Op::Symlink { new, .. } => paths.push(new),
            Op::StreamPut { path, local, .. } => {
                local_file(&local)?;
                paths.push(path);
            }
        },
        _ => return Err(format!("{cmd}: not a batch command (these are: {ALLOWED}); see --help")),
    }
    if let Some(p) = paths.iter().find(|p| !p.starts_with('/')) {
        return Err(format!("{p}: NTFS paths start with /"));
    }
    crate::names::check_command(cmd, args).map_or(Ok(()), Err)
}

/// Every line, or every bad line with why. Blank lines and lines starting with # are skipped.
fn parse_script(text: &str) -> Result<Vec<Line>, Vec<(usize, String, String)>> {
    let (mut lines, mut bad) = (Vec::new(), Vec::new());
    for (i, raw) in text.lines().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let checked = words(t).and_then(|w| {
            let (cmd, args) = w.split_first().map(|(c, a)| (c.clone(), a.to_vec())).ok_or("empty line")?;
            check_line(&cmd, &args).map(|()| (cmd, args))
        });
        match checked {
            Ok((cmd, args)) => lines.push(Line { no: i + 1, text: t.to_string(), cmd, args }),
            Err(e) => bad.push((i + 1, t.to_string(), e)),
        }
    }
    if bad.is_empty() { Ok(lines) } else { Err(bad) }
}

/// What a line's undo log entry says when it can't be undone, or None if it can.
fn irreversible(l: &Line) -> Option<String> {
    match l.cmd.as_str() {
        "rm" => Some("rm".into()),
        "stream" => Some(format!("stream {}", l.args[0])),
        _ => None,
    }
}

fn entry(no: usize, cmd: &str, err: Option<(&str, &str)>) {
    let tail = err.map(|(m, c)| format!(",\"error\":{},\"code\":{}", json_str(m), json_str(c))).unwrap_or_default();
    emit_entry(format!("{{\"line\":{no},\"cmd\":{},\"ok\":{}{tail}}}", json_str(cmd), err.is_none()));
}

/// `batch <volume> [file|-]`. main.rs has already made the write checks once
/// (and, unless `dry_run`, holds the volume's lock).
pub fn run(dev: &str, rest: &[String], dry_run: bool, serial: &str) -> BoxResult<()> {
    let text = match rest {
        [] => read_stdin()?,
        [f] if f == "-" => read_stdin()?,
        [f] => as_invoker(Path::new(f), || std::fs::read_to_string(f))?.map_err(|e| format!("{f}: {e}"))?,
        _ => return Err(coded("invalid_args", "batch takes one file (or - for stdin) after the volume; see --help".into())),
    };
    let lines = match parse_script(&text) {
        Ok(l) => l,
        Err(bad) => {
            for (no, t, e) in &bad {
                out!("line {no}: {e}");
                entry(*no, t, Some((e, code_of(e))));
            }
            let (no, _, first) = &bad[0];
            return Err(coded(code_of(first), format!("{} bad line(s), the first is line {no}: {first}; nothing written", bad.len())));
        }
    };
    if lines.is_empty() {
        return Err(coded("invalid_args", "the batch has no commands; nothing written".into()));
    }
    for l in &lines {
        if let Some(what) = irreversible(l) {
            out!("line {} can't be undone ({what})", l.no);
        }
    }
    if dry_run {
        return dry(dev, &lines);
    }
    let log = UndoLog::new(serial, dev);
    log.check_writable()?;
    let _pin = rust_engine::begin_write_session(dev, Some(serial))?;
    let result = run_lines(dev, &lines, log);
    if let Err(e) = rust_engine::end_write_session(dev, result.is_ok()) {
        if result.is_ok() {
            return Err(e);
        }
        eprintln!("ntfs-ai: {e}");
    }
    if result.is_ok() {
        if lines.iter().all(|l| irreversible(l).is_some()) {
            out!("batch done: {} lines; none can be undone", lines.len());
        } else {
            out!("batch done: {} lines; to reverse it: ntfs-ai undo {dev}", lines.len());
        }
    }
    result
}

fn read_stdin() -> BoxResult<String> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s)?;
    Ok(s)
}

fn run_lines(dev: &str, lines: &[Line], mut log: UndoLog) -> BoxResult<()> {
    let fs = Filesystem::mount_rw(dev)?;
    for (done, l) in lines.iter().enumerate() {
        // A stream changes the date of the file it is put in.
        let streamed = || (l.cmd == "stream").then(|| raw_stat(dev, &nfc(l.args.get(1)?)).ok()).flatten();
        let before = streamed();
        let undo = match step(&fs, dev, l) {
            Ok(u) => u,
            Err(e) => {
                let code = ux::error_code(e.as_ref());
                entry(l.no, &l.text, Some((&e.to_string(), code)));
                return Err(coded(code, format!("line {} ({}) failed: {e}; {done} of {} lines were done before it and none after", l.no, l.text, lines.len())));
            }
        };
        log.steps.push(Step { line: l.no, cmd: l.text.clone(), undo });
        if let (Some((no, old)), Some((_, new))) = (before, streamed()) {
            for st in &mut log.steps {
                match &mut st.undo {
                    Undo::Unlink { rec, was: Some(w), .. } if rec.no == no && w.mtime == old.modified_nt => w.mtime = new.modified_nt,
                    Undo::Times { rec, set: Some(t), .. } if rec.no == no && *t == old.modified_nt => *t = new.modified_nt,
                    _ => {}
                }
            }
        }
        log.save().map_err(|e| format!("line {} was done, but the undo log could not be saved ({e}); stopped there", l.no))?;
        entry(l.no, &l.text, None);
        out!("line {} ok: {}", l.no, l.text);
    }
    Ok(())
}

/// Read a file's times as NTFS stores them (100 ns since 1601), to put them back exactly.
fn raw_stat(dev: &str, path: &str) -> BoxResult<(u64, fs_ntfs::read::Stat)> {
    let mut io = fs_ntfs::block_io::PathIo::open_ro(Path::new(dev))?;
    let rec = fs_ntfs::read::resolve_path(&mut io, path)?;
    Ok((rec, fs_ntfs::read::read_stat(&mut io, rec)?))
}

/// The undo of a line that made the file `path`.
fn made(dev: &str, path: String, link: bool) -> BoxResult<Undo> {
    let (no, st) = raw_stat(dev, &path)?;
    Ok(Undo::Unlink { path, rec: Rec { no, seq: Some(st.sequence) }, was: Some(Was { size: st.size, mtime: st.modified_nt }), link })
}

/// Run one line, reading first what its undo needs.
fn step(fs: &Filesystem, dev: &str, l: &Line) -> BoxResult<Undo> {
    let a = &l.args;
    let rec = |p: &str| -> BoxResult<Rec> { Ok(Rec::of(&fs.stat(p)?)) };
    if matches!(l.cmd.as_str(), "mkdir" | "put" | "mv" | "rm") {
        rust_engine::exec(fs, &l.cmd, dev, a, false).map_err(extras_write::no_such)?;
        return Ok(match l.cmd.as_str() {
            "mkdir" => Undo::Rmdir { rec: rec(&nfc(&a[0]))?, path: nfc(&a[0]) },
            "put" => made(dev, nfc(&a[1]), false)?,
            "mv" => Undo::Mv { rec: rec(&nfc(&a[1]))?, from: nfc(&a[1]), to: nfc(&a[0]) },
            _ => Undo::Never,
        });
    }
    let op = extras_write::parse(&l.cmd, a)?;
    let mut before = match &op {
        Op::Touch { path, mtime, created } => {
            let (rec, st) = raw_stat(dev, path).map_err(extras_write::no_such)?;
            Undo::Times { path: path.clone(), rec: Rec { no: rec, seq: Some(st.sequence) }, mtime: mtime.map(|_| st.modified_nt), created: created.map(|_| st.created_nt), set: None }
        }
        Op::Attrib { path, add, remove } => {
            let st = fs.stat(path).map_err(|e| extras_write::no_such(e.into()))?;
            let changed = add | remove;
            Undo::Attrib { path: path.clone(), rec: Rec::of(&st), add: st.attributes & changed, remove: changed & !st.attributes }
        }
        Op::Label(_) => Undo::Label { label: fs.volume_info()?.volume_name },
        _ => Undo::Never,
    };
    extras_write::apply(fs, dev, &op).map_err(extras_write::no_such)?;
    if let Undo::Times { path, mtime: Some(_), set, .. } = &mut before {
        *set = Some(raw_stat(dev, path)?.1.modified_nt);
    }
    Ok(match &op {
        Op::Link { new, .. } => made(dev, new.clone(), true)?,
        Op::Symlink { new, .. } => made(dev, new.clone(), false)?,
        _ => before,
    })
}

// ---------------------------------------------------------------------------
// Dry runs: what each line would do, given what the lines before it did.

/// What happened to a path during the batch so far.
enum Ev {
    Gone,
    Made(bool),
    /// Moved here from this path.
    Moved(String),
}

/// Where a path stands: gone, made by the batch (a directory or not), or on
/// the volume under this real path.
enum At {
    Gone,
    New(bool),
    Real(Attr),
}

/// The volume as it would be after the lines so far, without writing: real
/// lookups, overlaid with what earlier lines made, removed and moved. Each
/// event has a sequence number; a path is decided by the latest event on it
/// or on a folder above it, and a moved folder's contents are looked up
/// where they were just before the move.
struct Sim<'a> {
    fs: &'a Filesystem,
    ev: HashMap<String, (String, Vec<(usize, Ev)>)>,
    seq: usize,
}

impl<'a> Sim<'a> {
    fn new(fs: &'a Filesystem) -> Self {
        Sim { fs, ev: HashMap::new(), seq: 0 }
    }

    fn look(&self, p: &str) -> At {
        self.look_before(p, usize::MAX)
    }

    /// The latest event before `before` on `p` or a folder above it: its
    /// sequence number, the length of the path it is on, and the event.
    fn latest(&self, p: &str, before: usize) -> Option<(usize, usize, &Ev)> {
        let mut best: Option<(usize, usize, &Ev)> = None;
        let mut cut = p.len();
        loop {
            if let Some((_, evs)) = self.ev.get(&p[..cut].to_lowercase()) {
                if let Some((s, e)) = evs.iter().rev().find(|(s, _)| *s < before) {
                    if best.is_none_or(|b| *s > b.0) {
                        best = Some((*s, cut, e));
                    }
                }
            }
            match p[..cut].rfind('/') {
                Some(i) if i > 0 => cut = i,
                _ => return best,
            }
        }
    }

    fn look_before(&self, p: &str, before: usize) -> At {
        match self.latest(p, before) {
            None => self.fs.stat(p).map(At::Real).unwrap_or(At::Gone),
            Some((_, _, Ev::Gone)) => At::Gone,
            Some((_, cut, Ev::Made(dir))) => if cut == p.len() { At::New(*dir) } else { At::Gone },
            Some((s, cut, Ev::Moved(from))) => self.look_before(&format!("{from}{}", &p[cut..]), s),
        }
    }

    /// Where the file that is at `p` now lies on the volume itself.
    fn real(&self, p: &str) -> Option<String> {
        let (mut p, mut before) = (p.to_string(), usize::MAX);
        loop {
            match self.latest(&p, before) {
                None => return Some(p),
                Some((s, cut, Ev::Moved(from))) => {
                    p = format!("{from}{}", &p[cut..]);
                    before = s;
                }
                Some(_) => return None,
            }
        }
    }

    /// Some(is a directory) if `p` exists.
    fn exists(&self, p: &str) -> Option<bool> {
        match self.look(p) {
            At::Gone => None,
            At::New(dir) => Some(dir),
            At::Real(a) => Some(a.file_type == FileType::Directory),
        }
    }

    /// Whether the folder `p` holds anything: its real entries (where it was
    /// before any moves) and what earlier lines put in it under any of the
    /// names it has had, each checked as it stands now.
    fn has_children(&self, p: &str) -> bool {
        let join = |name: &str| if p == "/" { format!("/{name}") } else { format!("{p}/{name}") };
        let mut names: Vec<String> = Vec::new();
        let (mut path, mut before) = (p.to_string(), usize::MAX);
        loop {
            let alias = path.to_lowercase();
            for (orig, _) in self.ev.values() {
                if let Ok((parent, name)) = split(orig) {
                    if parent.to_lowercase() == alias {
                        names.push(name.to_string());
                    }
                }
            }
            match self.latest(&path, before) {
                Some((s, cut, Ev::Moved(from))) => {
                    path = format!("{from}{}", &path[cut..]);
                    before = s;
                }
                None => {
                    if let Ok(list) = self.fs.read_dir(&path) {
                        names.extend(rust_engine::visible_entries(list, &path).into_iter().map(|e| e.name));
                    }
                    break;
                }
                _ => break,
            }
        }
        names.iter().any(|n| self.exists(&join(n)).is_some())
    }

    fn push(&mut self, p: &str, e: Ev) {
        self.ev.entry(p.to_lowercase()).or_insert_with(|| (p.to_string(), Vec::new())).1.push((self.seq, e));
    }

    fn made(&mut self, p: &str, dir: bool) {
        self.push(p, Ev::Made(dir));
        self.seq += 1;
    }

    fn gone(&mut self, p: &str) {
        self.push(p, Ev::Gone);
        self.seq += 1;
    }

    fn moved(&mut self, from: &str, to: &str) {
        self.push(from, Ev::Gone);
        self.push(to, Ev::Moved(from.to_string()));
        self.seq += 1;
    }

    fn present(&self, p: &str) -> BoxResult<bool> {
        self.exists(p).ok_or_else(|| format!("{p}: No such file or directory").into())
    }

    fn absent(&self, p: &str) -> BoxResult<()> {
        if self.exists(p).is_some() {
            return Err(format!("{p}: already exists").into());
        }
        let (parent, _) = split(p)?;
        match self.exists(parent) {
            Some(true) => Ok(()),
            Some(false) => Err(format!("{parent}: not a directory").into()),
            None => Err(format!("{parent}: No such file or directory").into()),
        }
    }
}

/// `batch --dry-run`: check every line against the volume as the lines
/// before it would leave it, and say what it would do. Writes nothing.
fn dry(dev: &str, lines: &[Line]) -> BoxResult<()> {
    let fs = Filesystem::mount(dev)?;
    let mut sim = Sim::new(&fs);
    let mut put_bytes = 0u64;
    let mut fails: Vec<(usize, String)> = Vec::new();
    for l in lines {
        match plan(&fs, dev, &mut sim, l, &mut put_bytes) {
            Ok(what) => {
                out!("line {}: would {what}", l.no);
                entry(l.no, &l.text, None);
            }
            Err(e) => {
                let m = e.to_string();
                out!("line {}: would fail: {m}", l.no);
                entry(l.no, &l.text, Some((&m, ux::error_code(e.as_ref()))));
                fails.push((l.no, m));
            }
        }
    }
    match fails.first() {
        None => {
            out!("{} lines checked; nothing written", lines.len());
            Ok(())
        }
        Some((no, m)) => Err(coded(code_of(m), format!("{} of {} lines would fail, the first is line {no}: {m}; nothing written", fails.len(), lines.len()))),
    }
}

fn plan(fs: &Filesystem, dev: &str, sim: &mut Sim, l: &Line, put_bytes: &mut u64) -> BoxResult<String> {
    let a = &l.args;
    match l.cmd.as_str() {
        "mkdir" => {
            let p = nfc(&a[0]);
            sim.absent(&p)?;
            sim.made(&p, true);
            Ok(format!("create directory {p}"))
        }
        "put" => {
            let p = nfc(&a[1]);
            let len = as_invoker(Path::new(&a[0]), || std::fs::metadata(&a[0]))?.map_err(|e| format!("{}: {e}", a[0]))?.len();
            sim.absent(&p)?;
            *put_bytes += len;
            rust_engine::check_space(fs, dev, *put_bytes, &p)?;
            sim.made(&p, false);
            Ok(format!("copy {} ({len} bytes) to {p}", a[0]))
        }
        "rm" => {
            let p = nfc(&a[0]);
            if sim.present(&p)? && sim.has_children(&p) {
                return Err(format!("{p}: directory not empty").into());
            }
            sim.gone(&p);
            Ok(format!("remove {p}"))
        }
        "mv" => {
            let (from, to) = (nfc(&a[0]), nfc(&a[1]));
            if to.to_lowercase().starts_with(&format!("{}/", from.to_lowercase())) {
                return Err(format!("{from} -> {to}: Invalid argument (a directory cannot move into itself)").into());
            }
            sim.present(&from)?;
            sim.absent(&to)?;
            sim.moved(&from, &to);
            Ok(format!("move {from} to {to}"))
        }
        _ => Ok(match extras_write::parse(&l.cmd, a)? {
            Op::Label(x) => format!("set the label to \"{x}\""),
            Op::Attrib { path, .. } => {
                sim.present(&path)?;
                format!("change the attributes of {path}")
            }
            Op::Touch { path, .. } => {
                sim.present(&path)?;
                format!("set the times of {path}")
            }
            Op::Link { existing, new } => {
                sim.present(&existing)?;
                sim.absent(&new)?;
                sim.made(&new, false);
                format!("link {new} to {existing}")
            }
            Op::Symlink { target, new } => {
                sim.absent(&new)?;
                sim.made(&new, false);
                format!("create symlink {new} -> {target}")
            }
            Op::StreamPut { path, name, local } => {
                sim.present(&path)?;
                format!("write {local} to stream {path}:{name}")
            }
            Op::StreamRm { path, name } => {
                sim.present(&path)?;
                format!("remove stream {path}:{name}")
            }
            Op::ShowAttrib(_) | Op::FixPermissions => unreachable!("refused when the batch was checked"),
        }),
    }
}

// ---------------------------------------------------------------------------
// The undo log and `undo`.

/// Which file an undo is for: its record on the drive, and the record's sequence number,
/// which is another once the record is another file's. None in a log of 0.2 and before.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rec {
    no: u64,
    seq: Option<u16>,
}

impl Rec {
    fn of(a: &Attr) -> Rec {
        Rec { no: a.file_record_number, seq: Some(a.sequence) }
    }

    fn is(&self, a: &Attr) -> bool {
        a.file_record_number == self.no && self.seq.is_none_or(|s| s == a.sequence)
    }
}

/// As the undo log has it, after `"rec":`.
impl std::fmt::Display for Rec {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.no)?;
        self.seq.map_or(Ok(()), |s| write!(f, ",\"seq\":{s}"))
    }
}

/// What a file made by the batch held when the batch was done with it: its size, and when it was
/// last changed, as NTFS stores that. Undo deletes it only while it still is that file.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Was {
    size: u64,
    mtime: u64,
}

/// How to reverse one line. Every path-based undo names the file record it
/// expects, so it never acts on a different file that took the name since.
enum Undo {
    Rmdir { path: String, rec: Rec },
    /// `was` is None in a log of 0.2 and before. `link`: another name for a file that was there.
    Unlink { path: String, rec: Rec, was: Option<Was>, link: bool },
    Mv { from: String, to: String, rec: Rec },
    /// `set` is the changed-time the line gave it; None in a log of 0.2 and before.
    Times { path: String, rec: Rec, mtime: Option<u64>, created: Option<u64>, set: Option<u64> },
    Attrib { path: String, rec: Rec, add: u32, remove: u32 },
    Label { label: String },
    Never,
}

struct Step {
    line: usize,
    cmd: String,
    undo: Undo,
}

impl Step {
    fn to_json(&self) -> String {
        let s = json_str;
        let rest = match &self.undo {
            Undo::Rmdir { path, rec } => format!("\"undo\":\"rmdir\",\"path\":{},\"rec\":{rec}", s(path)),
            Undo::Unlink { path, rec, was, link } => {
                let link = if *link { ",\"link\":1" } else { "" };
                let was = was.map(|w| format!(",\"size\":{},\"mtime\":{}", w.size, w.mtime)).unwrap_or_default();
                format!("\"undo\":\"unlink\",\"path\":{},\"rec\":{rec}{was}{link}", s(path))
            }
            Undo::Mv { from, to, rec } => format!("\"undo\":\"mv\",\"from\":{},\"to\":{},\"rec\":{rec}", s(from), s(to)),
            Undo::Times { path, rec, mtime, created, set } => {
                let opt = |k: &str, v: &Option<u64>| v.map(|n| format!(",\"{k}\":{n}")).unwrap_or_default();
                format!("\"undo\":\"times\",\"path\":{},\"rec\":{rec}{}{}{}", s(path), opt("mtime", mtime), opt("created", created), opt("set", set))
            }
            Undo::Attrib { path, rec, add, remove } => format!("\"undo\":\"attrib\",\"path\":{},\"rec\":{rec},\"add\":{add},\"remove\":{remove}", s(path)),
            Undo::Label { label } => format!("\"undo\":\"label\",\"label\":{}", s(label)),
            Undo::Never => "\"undo\":\"none\"".into(),
        };
        format!("{{\"line\":{},\"cmd\":{},{rest}}}", self.line, s(&self.cmd))
    }

    fn from_json(line: &str) -> Option<Step> {
        let m = flat(line)?;
        let get = |k: &str| m.get(k).cloned();
        let num = |k: &str| m.get(k).and_then(|v| v.parse::<u64>().ok());
        let path = || get("path");
        let rec = || Some(Rec { no: num("rec")?, seq: num("seq").and_then(|s| s.try_into().ok()) });
        let undo = match get("undo")?.as_str() {
            "rmdir" => Undo::Rmdir { path: path()?, rec: rec()? },
            "unlink" => Undo::Unlink { path: path()?, rec: rec()?, was: num("size").zip(num("mtime")).map(|(size, mtime)| Was { size, mtime }), link: num("link") == Some(1) },
            "mv" => Undo::Mv { from: get("from")?, to: get("to")?, rec: rec()? },
            "times" => Undo::Times { path: path()?, rec: rec()?, mtime: num("mtime"), created: num("created"), set: num("set") },
            "attrib" => Undo::Attrib { path: path()?, rec: rec()?, add: u32::try_from(num("add")?).ok()?, remove: u32::try_from(num("remove")?).ok()? },
            "label" => Undo::Label { label: get("label")? },
            "none" => Undo::Never,
            _ => return None,
        };
        Some(Step { line: num("line")? as usize, cmd: get("cmd")?, undo })
    }
}

/// The keys and values of one flat JSON object (strings unescaped; numbers
/// and booleans as written). Enough for the undo log, which only ntfs-ai writes.
/// An object cut off after a comma (the log's first line) is taken as it is.
fn flat(s: &str) -> Option<HashMap<String, String>> {
    fn string(it: &mut std::iter::Peekable<std::str::Chars>) -> Option<String> {
        if it.next()? != '"' {
            return None;
        }
        let mut out = String::new();
        loop {
            match it.next()? {
                '"' => return Some(out),
                '\\' => out.push(match it.next()? {
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'u' => char::from_u32(u32::from_str_radix(&(0..4).map(|_| it.next()).collect::<Option<String>>()?, 16).ok()?)?,
                    c => c,
                }),
                c => out.push(c),
            }
        }
    }
    let mut m = HashMap::new();
    let mut it = s.trim().trim_end_matches(',').chars().peekable();
    if it.next()? != '{' {
        return None;
    }
    loop {
        while it.peek().is_some_and(|c| c.is_whitespace()) {
            it.next();
        }
        if matches!(it.peek(), None | Some('}')) {
            return Some(m);
        }
        let key = string(&mut it)?;
        if it.next()? != ':' {
            return None;
        }
        let value = if it.peek() == Some(&'"') {
            string(&mut it)?
        } else {
            let mut v = String::new();
            while let Some(c) = it.peek().filter(|c| !matches!(c, ',' | '}')) {
                v.push(*c);
                it.next();
            }
            v.trim().to_string()
        };
        m.insert(key, value);
        match it.next() {
            Some(',') => {}
            _ => return Some(m),
        }
    }
}

/// The last batch's undo log for one volume, kept on this computer:
/// `~/Library/Application Support/ntfs-ai/undo/<serial>.json` on macOS,
/// `~/.local/state/ntfs-ai/undo/<serial>.json` elsewhere.
struct UndoLog {
    serial: String,
    volume: String,
    steps: Vec<Step>,
}

fn undo_dir() -> PathBuf {
    let home = crate::user_home();
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/ntfs-ai/undo")
    } else {
        home.join(".local/state/ntfs-ai/undo")
    }
}

impl UndoLog {
    fn new(serial: &str, volume: &str) -> Self {
        UndoLog { serial: serial.to_ascii_uppercase(), volume: volume.to_string(), steps: Vec::new() }
    }

    fn path(serial: &str) -> PathBuf {
        undo_dir().join(format!("{}.json", serial.to_ascii_uppercase()))
    }

    /// Make the folder and prove a file can be written there, before the volume is touched.
    fn check_writable(&self) -> BoxResult<()> {
        let dir = undo_dir();
        let probe = dir.join(format!(".{}.probe", self.serial));
        as_invoker(&dir, || {
            std::fs::create_dir_all(&dir)?;
            std::fs::write(&probe, b"")?;
            let _ = std::fs::remove_file(&probe);
            Ok(())
        })?
        .map_err(|e: std::io::Error| format!("the undo log folder {}: {e}; nothing written", dir.display()).into())
    }

    fn save(&self) -> BoxResult<()> {
        let path = Self::path(&self.serial);
        let steps: Vec<String> = self.steps.iter().map(Step::to_json).collect();
        let text = format!(
            "{{\"ntfs_ai_undo\":1,\"serial\":{},\"volume\":{},\n\"steps\":[\n{}\n]}}\n",
            json_str(&self.serial), json_str(&self.volume), steps.join(",\n")
        );
        let tmp = path.with_extension("json.tmp");
        as_invoker(&path, || std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &path)))??;
        Ok(())
    }

    fn load(serial: &str) -> BoxResult<UndoLog> {
        let path = Self::path(serial);
        let text = match as_invoker(&path, || std::fs::read_to_string(&path))? {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(coded("not_found", format!("no batch to undo on this volume (serial {serial}): there is no undo log at {}", path.display())))
            }
            Err(e) => return Err(format!("{}: {e}", path.display()).into()),
        };
        let bad = || coded("other", format!("{} is not an ntfs-ai undo log", path.display()));
        let mut lines = text.lines();
        let head = flat(lines.next().unwrap_or("")).ok_or_else(bad)?;
        if head.get("ntfs_ai_undo").map(String::as_str) != Some("1") {
            return Err(bad());
        }
        let logged = head.get("serial").cloned().unwrap_or_default();
        if !logged.eq_ignore_ascii_case(serial) {
            return Err(coded("serial_mismatch", format!("{} was saved from volume {logged}, not this one ({serial}); nothing written", path.display())));
        }
        let mut steps = Vec::new();
        for l in lines.filter(|l| l.starts_with('{')) {
            steps.push(Step::from_json(l).ok_or_else(bad)?);
        }
        Ok(UndoLog { serial: logged, volume: head.get("volume").cloned().unwrap_or_default(), steps })
    }
}

/// Whether `u` can be reversed on the volume as `sim` sees it, and what reversing it does.
/// What a dry run would have done to files by now, by record: the changed-times put back, and how
/// many names taken away.
#[derive(Default)]
struct Done {
    times: HashMap<u64, u64>,
    names: HashMap<u64, usize>,
}

impl Done {
    /// The file's size and changed-time, and how many names it has (8.3 aliases not counted).
    fn now(&self, sim: &Sim, dev: &str, path: &str, rec: Rec) -> Result<(Was, usize), String> {
        const DOS: u8 = 2;
        let real = sim.real(path).unwrap_or_else(|| path.to_string());
        let (_, st) = raw_stat(dev, &real).map_err(|e| e.to_string())?;
        let names = write::read_file_names(Path::new(dev), &real).map_err(|e| e.to_string())?;
        let names = names.iter().filter(|n| n.namespace != DOS).count();
        let was = Was { size: st.size, mtime: self.times.get(&rec.no).copied().unwrap_or(st.modified_nt) };
        Ok((was, names - self.names.get(&rec.no).copied().unwrap_or(0).min(names)))
    }
}

fn undo_check(sim: &Sim, dev: &str, done: &Done, u: &Undo) -> Result<String, String> {
    let same = |path: &str, rec: Rec| -> Result<bool, String> {
        match sim.look(path) {
            At::Real(a) if rec.is(&a) => Ok(a.file_type == FileType::Directory),
            At::Gone => Err(format!("{path} is not there any more")),
            _ => Err(format!("{path} is a different file now")),
        }
    };
    match u {
        Undo::Rmdir { path, rec } => {
            if !same(path, *rec)? {
                return Err(format!("{path} is not a directory now"));
            }
            if sim.has_children(path) {
                return Err(format!("{path} is not empty any more"));
            }
            Ok(format!("remove directory {path}"))
        }
        Undo::Unlink { path, rec, was, link } => {
            if same(path, *rec)? {
                return Err(format!("{path} is a directory now"));
            }
            let (now, names) = done.now(sim, dev, path, *rec)?;
            // Taking away one name of several loses nothing.
            if names < 2 {
                if *link {
                    return Err(format!("{path} is the only name its file has left, so it stays"));
                }
                let Some(was) = was else {
                    return Err(format!("{path} was made by an older ntfs-ai, which did not note what was in it; delete it yourself if you don't need it"));
                };
                if now != *was {
                    return Err(format!("{path} was changed since, so it stays"));
                }
            }
            Ok(format!("remove {path}"))
        }
        Undo::Mv { from, to, rec } => {
            same(from, *rec)?;
            if sim.exists(to).is_some() {
                return Err(format!("{to} is taken again"));
            }
            let (parent, _) = split(to).map_err(|e| e.to_string())?;
            if sim.exists(parent) != Some(true) {
                return Err(format!("{parent} is not there any more"));
            }
            Ok(format!("move {from} back to {to}"))
        }
        Undo::Times { path, rec, mtime, set, .. } => {
            same(path, *rec)?;
            // An older date on a file changed since would hide the change.
            if mtime.is_some() && set.is_some_and(|set| done.now(sim, dev, path, *rec).is_ok_and(|(now, _)| now.mtime != set)) {
                return Err(format!("{path} was changed since, so it keeps its date"));
            }
            Ok(format!("restore the times of {path}"))
        }
        Undo::Attrib { path, rec, .. } => same(path, *rec).map(|_| format!("restore the attributes of {path}")),
        Undo::Label { label } => Ok(format!("set the label back to \"{label}\"")),
        Undo::Never => Err("can't be undone".into()),
    }
}

fn undo_apply(fs: &Filesystem, dev: &str, u: &Undo) -> BoxResult<()> {
    let vol = Path::new(dev);
    match u {
        Undo::Rmdir { path, .. } => fs.rmdir(path)?,
        Undo::Unlink { path, .. } => fs.unlink(path)?,
        Undo::Mv { from, to, .. } => {
            // Never a name Windows can't use back, even one the file had before.
            if let Some(msg) = crate::names::refusal(crate::names::last_component(to)) {
                return Err(msg.into());
            }
            rust_engine::exec(fs, "mv", dev, &[from.clone(), to.clone()], false)?
        }
        Undo::Times { path, mtime, created, .. } => {
            write::set_times(vol, path, FileTimes { modification: *mtime, creation: *created, ..Default::default() })?
        }
        Undo::Attrib { path, add, remove, .. } => write::set_file_attributes(vol, path, FileAttributesChange { add: *add, remove: *remove })?,
        Undo::Label { label } => write::set_volume_label(vol, label)?,
        Undo::Never => return Err("can't be undone".into()),
    }
    Ok(())
}

/// `undo <volume>`: reverse the last batch's lines, last first. A line that
/// can't be reversed (rm, stream, or a change made since) is listed and
/// skipped. The log is deleted once everything reversible is reversed;
/// otherwise it keeps what is left, to try again.
pub fn undo(dev: &str, rest: &[String], dry_run: bool, serial: &str) -> BoxResult<()> {
    if !rest.is_empty() {
        return Err(coded("invalid_args", "undo takes nothing after the volume; see --help".into()));
    }
    let log = UndoLog::load(serial)?;
    if dry_run {
        let fs = Filesystem::mount(dev)?;
        let mut sim = Sim::new(&fs);
        let mut did = Done::default();
        let mut blocked = 0;
        for st in log.steps.iter().rev() {
            if let Undo::Never = st.undo {
                out!("line {} can't be undone ({})", st.line, st.cmd);
                entry(st.line, &st.cmd, Some(("can't be undone", "irreversible")));
                continue;
            }
            match undo_check(&sim, dev, &did, &st.undo) {
                Ok(what) => {
                    out!("line {}: would {what}", st.line);
                    entry(st.line, &st.cmd, None);
                    match &st.undo {
                        Undo::Rmdir { path, .. } => sim.gone(path),
                        Undo::Unlink { path, rec, .. } => {
                            sim.gone(path);
                            *did.names.entry(rec.no).or_default() += 1;
                        }
                        Undo::Mv { from, to, .. } => sim.moved(from, to),
                        Undo::Times { rec, mtime: Some(t), .. } => {
                            did.times.insert(rec.no, *t);
                        }
                        _ => {}
                    }
                }
                Err(why) => {
                    blocked += 1;
                    out!("line {}: could not undo ({}): {why}", st.line, st.cmd);
                    entry(st.line, &st.cmd, Some((&why, "undo_blocked")));
                }
            }
        }
        if blocked > 0 {
            return Err(coded("undo_incomplete", format!("{blocked} line(s) could not be undone as things stand; nothing written")));
        }
        out!("nothing written");
        return Ok(());
    }
    let _pin = rust_engine::begin_write_session(dev, Some(serial))?;
    let mut left = Vec::new();
    let result = (|| -> BoxResult<()> {
        let fs = Filesystem::mount_rw(dev)?;
        let sim = Sim::new(&fs);
        for st in log.steps.iter().rev() {
            if let Undo::Never = st.undo {
                out!("line {} can't be undone ({})", st.line, st.cmd);
                entry(st.line, &st.cmd, Some(("can't be undone", "irreversible")));
                continue;
            }
            match undo_check(&sim, dev, &Done::default(), &st.undo).map_err(Into::into).and_then(|what| undo_apply(&fs, dev, &st.undo).map(|()| what)) {
                Ok(what) => {
                    out!("line {}: undone ({what})", st.line);
                    entry(st.line, &st.cmd, None);
                }
                Err(why) => {
                    out!("line {}: could not undo ({}): {why}", st.line, st.cmd);
                    entry(st.line, &st.cmd, Some((&why.to_string(), "undo_blocked")));
                    left.push(st.line);
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = rust_engine::end_write_session(dev, result.is_ok()) {
        if result.is_ok() {
            return Err(e);
        }
        eprintln!("ntfs-ai: {e}");
    }
    result?;
    let path = UndoLog::path(serial);
    if left.is_empty() {
        as_invoker(&path, || std::fs::remove_file(&path))?.map_err(|e| format!("{}: {e}", path.display()))?;
        out!("undo done; the undo log is removed");
        return Ok(());
    }
    let n = left.len();
    let mut rest_log = UndoLog::new(serial, &log.volume);
    rest_log.steps = log.steps.into_iter().filter(|s| left.contains(&s.line)).collect();
    rest_log.save()?;
    Err(coded("undo_incomplete", format!("{n} line(s) could not be undone (listed above); the undo log keeps them, to try again after fixing what is in the way")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A batch and its undo as root for a user: every touch of the undo folder is made as them.
    #[test]
    fn root_keeps_the_undo_log_as_the_user() {
        let _one = rust_engine::ONE_SESSION.lock().unwrap_or_else(|p| p.into_inner());
        let root = crate::invoker::sys::PretendRoot::new("undo");
        let img = root.0.with_extension("img");
        let vol = img.to_str().unwrap();
        std::fs::File::create(&img).unwrap().set_len(16 << 20).unwrap();
        let done = (|| -> BoxResult<()> {
            extras_write::format(vol, &[], false, false, None)?;
            let serial = crate::boot_serial(vol)?;
            let log = UndoLog::path(&serial);
            assert_eq!(ux::error_code(UndoLog::load(&serial).err().unwrap().as_ref()), "not_found");
            // The batch file and a file it copies in are the user's too.
            let (script, data) = (root.0.join("batch.txt"), root.0.join("data"));
            root.open(|| std::fs::write(&data, "x").and_then(|()| std::fs::write(&script, format!("mkdir /A\nput '{}' /A/B\n", data.display()))))?;
            let script = [script.to_string_lossy().into_owned()];
            run(vol, &script, true, &serial)?;
            run(vol, &script, false, &serial)?;
            assert_eq!(root.open(|| std::fs::read_dir(log.parent().unwrap()).unwrap().count()), 1, "the probe or a half-written log is left");
            assert_eq!(UndoLog::load(&serial)?.steps.len(), 2);
            undo(vol, &[], false, &serial)?;
            assert!(!root.open(|| log.exists()), "the log outlived its undo");

            // A folder the user can't write refuses before the volume is touched, root or not.
            let dir = undo_dir();
            let mode = |m| root.open(|| std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap());
            mode(0o500);
            let e = UndoLog::new(&serial, vol).check_writable().unwrap_err().to_string();
            mode(0o700);
            assert!(e.contains("the undo log folder") && e.ends_with("; nothing written"), "{e}");
            Ok(())
        })();
        std::fs::remove_file(&img).unwrap();
        done.unwrap();
    }

    /// A file deleted since the batch, and another that got its name and its record.
    #[test]
    fn an_undo_leaves_the_file_that_took_the_record() {
        let _one = rust_engine::ONE_SESSION.lock().unwrap_or_else(|p| p.into_inner());
        let root = crate::invoker::sys::PretendRoot::new("undo-reuse");
        let img = root.0.with_extension("img");
        let vol = img.to_str().unwrap();
        std::fs::File::create(&img).unwrap().set_len(16 << 20).unwrap();
        let done = (|| -> BoxResult<()> {
            extras_write::format(vol, &[], false, false, None)?;
            let serial = crate::boot_serial(vol)?;
            let log = UndoLog::path(&serial);
            let script = root.0.join("batch.txt");
            let batch = |text: &str| {
                root.open(|| std::fs::write(&script, text))?;
                run(vol, &[script.to_string_lossy().into_owned()], false, &serial)
            };
            let replace = || -> BoxResult<()> {
                let fs = Filesystem::mount_rw(vol)?;
                let was = fs.stat("/A")?.file_record_number;
                fs.remove("/A")?;
                fs.mkdir("/", "A")?;
                assert_eq!(fs.stat("/A")?.file_record_number, was, "the record was not used again, so this shows nothing");
                Ok(())
            };
            batch("mkdir /A\n")?;
            replace()?;
            let e = undo(vol, &[], false, &serial).unwrap_err();
            assert_eq!(ux::error_code(e.as_ref()), "undo_incomplete");
            assert!(Filesystem::mount(vol)?.stat("/A").is_ok());

            // A log of 0.2 and before has no sequence number: it still loads, and goes by the record alone.
            Filesystem::mount_rw(vol)?.remove("/A")?;
            batch("mkdir /A\n")?;
            root.open(|| -> BoxResult<()> {
                let text = std::fs::read_to_string(&log)?;
                let (start, rest) = text.split_once(",\"seq\":").unwrap_or((&text, ""));
                Ok(std::fs::write(&log, format!("{start}{}", rest.trim_start_matches(|c: char| c.is_ascii_digit())))?)
            })?;
            undo(vol, &[], false, &serial)?;
            assert!(Filesystem::mount(vol)?.stat("/A").is_err());
            Ok(())
        })();
        std::fs::remove_file(&img).unwrap();
        done.unwrap();
    }

    #[test]
    fn words_quotes_and_escapes() {
        let w = |s: &str| words(s).unwrap();
        assert_eq!(w(r#"mv "/My Photos/a b.jpg" /x"#), ["mv", "/My Photos/a b.jpg", "/x"]);
        assert_eq!(w(r"mv /My\ Photos/a /b\\c"), ["mv", "/My Photos/a", r"/b\c"]);
        assert_eq!(w(r#"put './it''s' "/q\"uote""#), ["put", "./its", "/q\"uote"]);
        assert_eq!(w("  mkdir\t/a#b  "), ["mkdir", "/a#b"]);
        assert_eq!(w(r#"mkdir """#), ["mkdir", ""]);
        assert!(words(r#"mv "/a /b"#).is_err() && words(r"mv /a\").is_err());
    }

    #[test]
    fn flat_round_trips_a_step() {
        let st = Step { line: 7, cmd: "mv \"/a b\" /c\\d\t".into(), undo: Undo::Times { path: "/Mamá's\n".into(), rec: Rec { no: 42, seq: Some(7) }, mtime: Some(1), created: None, set: Some(2) } };
        let back = Step::from_json(&st.to_json()).unwrap();
        assert_eq!((back.line, back.cmd.as_str()), (7, "mv \"/a b\" /c\\d\t"));
        let Undo::Times { path, rec, mtime, created, set } = back.undo else { panic!() };
        assert_eq!((path.as_str(), rec, mtime, created, set), ("/Mamá's\n", Rec { no: 42, seq: Some(7) }, Some(1), None, Some(2)));
        let st = Step { line: 1, cmd: "ln /a /b".into(), undo: Undo::Unlink { path: "/b".into(), rec: Rec { no: 42, seq: Some(7) }, was: Some(Was { size: 3, mtime: 4 }), link: true } };
        let Undo::Unlink { was, link, .. } = Step::from_json(&st.to_json()).unwrap().undo else { panic!() };
        assert_eq!((was, link), (Some(Was { size: 3, mtime: 4 }), true));
        let head = flat("{\"ntfs_ai_undo\":1,\"serial\":\"AB\",\"volume\":\"/x\",").unwrap();
        assert_eq!(head["serial"], "AB");
        assert_eq!(head["ntfs_ai_undo"], "1");
    }
}
