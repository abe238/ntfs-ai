//! Pure helpers for `drives`, `open` and `autostart`: parsing of `diskutil -plist` and
//! `lsblk -J` output, and builders for the shell, AppleScript and LaunchAgent text.
//!
//! Nothing here touches the system or the rest of the crate, so tests/drives.rs includes this
//! file directly and runs it on any OS against captured sample output.
#![allow(dead_code)]

// ---------------------------------------------------------------------------------------------
// A small XML property-list reader (what `diskutil ... -plist` prints).

#[derive(Debug, Clone, PartialEq)]
pub enum Pv {
    Dict(Vec<(String, Pv)>),
    Array(Vec<Pv>),
    Str(String),
    Int(i64),
    Real(f64),
    Bool(bool),
    Other,
}

impl Pv {
    pub fn get(&self, key: &str) -> Option<&Pv> {
        match self {
            Pv::Dict(d) => d.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn str(&self, key: &str) -> Option<String> {
        match self.get(key) {
            Some(Pv::Str(s)) => Some(s.clone()),
            _ => None,
        }
    }
    pub fn int(&self, key: &str) -> Option<u64> {
        match self.get(key) {
            Some(Pv::Int(i)) if *i >= 0 => Some(*i as u64),
            _ => None,
        }
    }
    pub fn bool(&self, key: &str) -> Option<bool> {
        match self.get(key) {
            Some(Pv::Bool(b)) => Some(*b),
            _ => None,
        }
    }
    pub fn array(&self, key: &str) -> &[Pv] {
        match self.get(key) {
            Some(Pv::Array(a)) => a,
            _ => &[],
        }
    }
}

enum Tag {
    Open(String),
    Close(String),
    SelfClose(String),
}

struct Reader<'a> {
    s: &'a str,
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Next element tag, skipping text, `<?...?>`, `<!DOCTYPE ...>` and comments.
    fn next_tag(&mut self) -> Result<Option<Tag>, String> {
        loop {
            let Some(i) = self.s[self.pos..].find('<') else { return Ok(None) };
            self.pos += i;
            let rest = &self.s[self.pos..];
            if rest.starts_with("<?") {
                self.skip_past("?>")?;
            } else if rest.starts_with("<!--") {
                self.skip_past("-->")?;
            } else if rest.starts_with("<!") {
                self.skip_past(">")?;
            } else {
                break;
            }
        }
        let end = self.s[self.pos..].find('>').ok_or("plist: unterminated tag")? + self.pos;
        let inner = &self.s[self.pos + 1..end];
        self.pos = end + 1;
        if let Some(name) = inner.strip_prefix('/') {
            return Ok(Some(Tag::Close(name.trim().to_string())));
        }
        let (body, selfclose) = match inner.strip_suffix('/') {
            Some(b) => (b, true),
            None => (inner, false),
        };
        let name = body.split_whitespace().next().unwrap_or("").to_string();
        Ok(Some(if selfclose { Tag::SelfClose(name) } else { Tag::Open(name) }))
    }

    fn skip_past(&mut self, pat: &str) -> Result<(), String> {
        let i = self.s[self.pos..].find(pat).ok_or("plist: unterminated markup")?;
        self.pos += i + pat.len();
        Ok(())
    }

    /// Text up to the next `<`, entities decoded.
    fn text(&mut self) -> String {
        let end = self.s[self.pos..].find('<').map_or(self.s.len(), |i| i + self.pos);
        let t = &self.s[self.pos..end];
        self.pos = end;
        xml_unescape(t)
    }

    fn expect_close(&mut self, name: &str) -> Result<(), String> {
        match self.next_tag()? {
            Some(Tag::Close(n)) if n == name => Ok(()),
            _ => Err(format!("plist: expected </{name}>")),
        }
    }

    fn value(&mut self, tag: Tag) -> Result<Pv, String> {
        match tag {
            Tag::SelfClose(n) => Ok(match n.as_str() {
                "true" => Pv::Bool(true),
                "false" => Pv::Bool(false),
                "string" => Pv::Str(String::new()),
                "dict" => Pv::Dict(vec![]),
                "array" => Pv::Array(vec![]),
                _ => Pv::Other,
            }),
            Tag::Close(n) => Err(format!("plist: unexpected </{n}>")),
            Tag::Open(n) => match n.as_str() {
                "plist" => {
                    let t = self.next_tag()?.ok_or("plist: empty")?;
                    let v = self.value(t)?;
                    Ok(v)
                }
                "dict" => {
                    let mut items = Vec::new();
                    loop {
                        match self.next_tag()?.ok_or("plist: unterminated dict")? {
                            Tag::Close(c) if c == "dict" => return Ok(Pv::Dict(items)),
                            Tag::Open(k) if k == "key" => {
                                let key = self.text();
                                self.expect_close("key")?;
                                let t = self.next_tag()?.ok_or("plist: key without value")?;
                                items.push((key, self.value(t)?));
                            }
                            _ => return Err("plist: bad dict content".into()),
                        }
                    }
                }
                "array" => {
                    let mut items = Vec::new();
                    loop {
                        match self.next_tag()?.ok_or("plist: unterminated array")? {
                            Tag::Close(c) if c == "array" => return Ok(Pv::Array(items)),
                            t => items.push(self.value(t)?),
                        }
                    }
                }
                other => {
                    let text = self.text();
                    self.expect_close(other)?;
                    Ok(match other {
                        "string" | "key" => Pv::Str(text),
                        "integer" => text.trim().parse().map(Pv::Int).unwrap_or(Pv::Other),
                        "real" => text.trim().parse().map(Pv::Real).unwrap_or(Pv::Other),
                        _ => Pv::Other,
                    })
                }
            },
        }
    }
}

pub fn parse_plist(xml: &str) -> Result<Pv, String> {
    let mut r = Reader { s: xml, pos: 0 };
    let tag = r.next_tag()?.ok_or("plist: no content")?;
    r.value(tag)
}

fn xml_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let Some(semi) = rest.find(';') else { break };
        let ent = &rest[1..semi];
        let ch = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            e if e.starts_with("#x") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

// ---------------------------------------------------------------------------------------------
// macOS: `diskutil list -plist` and `diskutil info -plist <id>`

/// A partition that might be NTFS, from `diskutil list -plist`.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedPart {
    pub device: String, // /dev/disk4s1
    pub content: String,
    pub label: Option<String>,
    pub mount_point: Option<String>,
    pub size: u64,
}

fn ntfs_content(c: &str) -> bool {
    matches!(c, "Windows_NTFS" | "Microsoft Basic Data" | "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7")
}

pub fn parse_disk_list(root: &Pv) -> Vec<ListedPart> {
    let mut found = Vec::new();
    for disk in root.array("AllDisksAndPartitions") {
        let parts = disk.array("Partitions");
        let mut add = |p: &Pv| {
            let (Some(id), Some(content)) = (p.str("DeviceIdentifier"), p.str("Content")) else { return };
            if ntfs_content(&content) {
                found.push(ListedPart {
                    device: format!("/dev/{id}"),
                    content,
                    label: p.str("VolumeName").filter(|l| !l.is_empty()),
                    mount_point: p.str("MountPoint"),
                    size: p.int("Size").unwrap_or(0),
                });
            }
        };
        if parts.is_empty() {
            add(disk); // a volume with no partition map
        }
        for p in parts {
            add(p);
        }
    }
    found
}

/// What `diskutil info -plist <id>` says about one partition.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DiskInfo {
    pub device_node: Option<String>,
    pub fs_type: Option<String>,
    pub volume_name: Option<String>,
    pub mount_point: Option<String>,
    pub writable: Option<bool>,
    pub uuid: Option<String>,
    pub size: Option<u64>,
}

pub fn parse_disk_info(root: &Pv) -> DiskInfo {
    DiskInfo {
        device_node: root.str("DeviceNode"),
        fs_type: root.str("FilesystemType").filter(|s| !s.is_empty()),
        volume_name: root.str("VolumeName").filter(|s| !s.is_empty()),
        mount_point: root.str("MountPoint").filter(|s| !s.is_empty()),
        writable: root.bool("WritableVolume").or_else(|| root.bool("Writable")),
        uuid: root.str("VolumeUUID").filter(|s| !s.is_empty()),
        size: root.int("Size").or_else(|| root.int("TotalSize")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FsVerdict {
    /// macOS reports an NTFS filesystem.
    Ntfs,
    /// Not mounted, so the filesystem type is unknown; the partition type says NTFS or exFAT.
    Unverified,
}

/// Is this partition NTFS? exFAT shares the "Windows_NTFS" partition type, so the type
/// alone is not proof: macOS's own filesystem type is, when it has mounted the volume.
pub fn classify(part: &ListedPart, info: &DiskInfo) -> Option<FsVerdict> {
    match info.fs_type.as_deref() {
        Some("ntfs") => Some(FsVerdict::Ntfs),
        Some(_) => None,
        None if part.mount_point.is_none() && info.mount_point.is_none() && part.content == "Windows_NTFS" => {
            Some(FsVerdict::Unverified)
        }
        None => None,
    }
}

/// A valid block-device name for a partition: /dev/disk<N>s<M>, nothing else.
pub fn valid_partition(dev: &str) -> bool {
    let Some(rest) = dev.strip_prefix("/dev/disk") else { return false };
    let Some((n, m)) = rest.split_once('s') else { return false };
    let digits = |s: &str| !s.is_empty() && s.len() <= 6 && s.bytes().all(|b| b.is_ascii_digit());
    digits(n) && digits(m)
}

/// `disk4s1`, `/dev/disk4s1` or `/dev/rdisk4s1` to `/dev/disk4s1`.
pub fn normalize_partition(arg: &str) -> String {
    let a = arg.strip_prefix("/dev/").unwrap_or(arg);
    let a = a.strip_prefix('r').filter(|r| r.starts_with("disk")).unwrap_or(a);
    format!("/dev/{a}")
}

// ---------------------------------------------------------------------------------------------
// Linux: `lsblk -J -o NAME,FSTYPE,LABEL,SIZE,MOUNTPOINT`

#[derive(Debug, Clone, PartialEq)]
pub enum Jv {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Jv>),
    Obj(Vec<(String, Jv)>),
}

impl Jv {
    fn get(&self, k: &str) -> Option<&Jv> {
        match self {
            Jv::Obj(o) => o.iter().find(|(n, _)| n == k).map(|(_, v)| v),
            _ => None,
        }
    }
    fn text(&self, k: &str) -> Option<String> {
        match self.get(k) {
            Some(Jv::Str(s)) => Some(s.clone()),
            Some(Jv::Num(n)) => Some(n.to_string()),
            _ => None,
        }
    }
}

struct JReader<'a> {
    b: &'a [u8],
    s: &'a str,
    i: usize,
}

impl<'a> JReader<'a> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn eat(&mut self, c: u8) -> Result<(), String> {
        self.ws();
        if self.b.get(self.i) == Some(&c) {
            self.i += 1;
            Ok(())
        } else {
            Err(format!("json: expected '{}' at {}", c as char, self.i))
        }
    }
    fn lit(&mut self, word: &str, v: Jv) -> Result<Jv, String> {
        if self.s[self.i..].starts_with(word) {
            self.i += word.len();
            Ok(v)
        } else {
            Err(format!("json: bad literal at {}", self.i))
        }
    }
    fn string(&mut self) -> Result<String, String> {
        self.eat(b'"')?;
        let mut out = String::new();
        loop {
            let c = self.s[self.i..].chars().next().ok_or("json: unterminated string")?;
            self.i += c.len_utf8();
            match c {
                '"' => return Ok(out),
                '\\' => {
                    let e = self.s[self.i..].chars().next().ok_or("json: bad escape")?;
                    self.i += e.len_utf8();
                    match e {
                        'n' => out.push('\n'),
                        't' => out.push('\t'),
                        'r' => out.push('\r'),
                        'b' => out.push('\u{8}'),
                        'f' => out.push('\u{c}'),
                        'u' => {
                            let hex = self.s.get(self.i..self.i + 4).ok_or("json: bad \\u escape")?;
                            let code = u32::from_str_radix(hex, 16).map_err(|_| "json: bad \\u escape")?;
                            self.i += 4;
                            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        }
                        other => out.push(other), // \" \\ \/
                    }
                }
                c => out.push(c),
            }
        }
    }
    fn value(&mut self) -> Result<Jv, String> {
        self.ws();
        match self.b.get(self.i).copied() {
            Some(b'{') => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b'}') {
                    self.i += 1;
                    return Ok(Jv::Obj(items));
                }
                loop {
                    let k = self.string()?;
                    self.eat(b':')?;
                    items.push((k, self.value()?));
                    self.ws();
                    match self.b.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(Jv::Obj(items));
                        }
                        _ => return Err("json: bad object".into()),
                    }
                }
            }
            Some(b'[') => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.b.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Ok(Jv::Arr(items));
                }
                loop {
                    items.push(self.value()?);
                    self.ws();
                    match self.b.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(Jv::Arr(items));
                        }
                        _ => return Err("json: bad array".into()),
                    }
                }
            }
            Some(b'"') => Ok(Jv::Str(self.string()?)),
            Some(b't') => self.lit("true", Jv::Bool(true)),
            Some(b'f') => self.lit("false", Jv::Bool(false)),
            Some(b'n') => self.lit("null", Jv::Null),
            Some(_) => {
                let start = self.i;
                while self.i < self.b.len() && matches!(self.b[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                    self.i += 1;
                }
                self.s[start..self.i].parse().map(Jv::Num).map_err(|_| format!("json: bad number at {start}"))
            }
            None => Err("json: unexpected end".into()),
        }
    }
}

pub fn parse_json(s: &str) -> Result<Jv, String> {
    let mut r = JReader { b: s.as_bytes(), s, i: 0 };
    r.value()
}

#[derive(Debug, Clone, PartialEq)]
pub struct LsblkPart {
    pub device: String,
    pub label: Option<String>,
    pub size: String,
    pub mount_point: Option<String>,
}

/// The NTFS partitions in `lsblk -J` output, however deeply nested under their disks.
pub fn parse_lsblk(json: &str) -> Result<Vec<LsblkPart>, String> {
    fn walk(nodes: &[Jv], out: &mut Vec<LsblkPart>) {
        for n in nodes {
            let fs = n.text("fstype").unwrap_or_default();
            if fs.eq_ignore_ascii_case("ntfs") || fs.eq_ignore_ascii_case("ntfs3") {
                if let Some(name) = n.text("name") {
                    let device = if name.starts_with('/') { name } else { format!("/dev/{name}") };
                    out.push(LsblkPart {
                        device,
                        label: n.text("label").filter(|l| !l.is_empty()),
                        size: n.text("size").unwrap_or_default(),
                        mount_point: n.text("mountpoint").filter(|m| !m.is_empty()),
                    });
                }
            }
            if let Some(Jv::Arr(kids)) = n.get("children") {
                walk(kids, out);
            }
        }
    }
    let root = parse_json(json)?;
    let mut out = Vec::new();
    match root.get("blockdevices") {
        Some(Jv::Arr(nodes)) => walk(nodes, &mut out),
        _ => return Err("lsblk output has no blockdevices list".into()),
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Shell and AppleScript text. The osascript string runs as root, so every piece of it is
// either a validated device name, a number, or passed through `sh_quote`.

/// `s` as one POSIX shell word.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// `s` as an AppleScript string literal (newlines flattened: they cannot appear in one).
pub fn applescript_str(s: &str) -> String {
    let flat: String = s.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
    format!("\"{}\"", flat.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A user name safe to pass on a command line and in the environment.
pub fn valid_user(u: &str) -> bool {
    !u.is_empty() && u.len() <= 64 && u.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub struct HelperArgs<'a> {
    pub exe: &'a str,
    pub dev: &'a str,
    pub user: &'a str,
    pub uid: u32,
    pub gid: u32,
    pub home: &'a str,
    pub write: bool,
}

/// The shell command the password dialog runs: ntfs-ai's own hidden root-side step, with the
/// serial number of the drive the person was shown, when it is known.
pub fn helper_command(a: &HelperArgs, serial: Option<&str>) -> Result<String, String> {
    let mut c = helper_words(a, "open --root-helper")?;
    if a.write {
        c.push_str(" --write");
    }
    add_serial(&mut c, serial)?;
    Ok(c)
}

fn add_serial(c: &mut String, serial: Option<&str>) -> Result<(), String> {
    if let Some(s) = serial {
        if !valid_serial(s) {
            return Err(format!("{s:?} is not an NTFS serial number (16 hex digits)"));
        }
        c.push_str(&format!(" --serial {s}"));
    }
    Ok(())
}

/// The root-side step of `ntfs-ai admin <action>`, with the serial the user side was given.
pub fn admin_helper_command(a: &HelperArgs, action: &str, serial: Option<&str>) -> Result<String, String> {
    if !ADMIN_ACTIONS.contains(&action) {
        return Err(format!("unknown admin step {action:?}"));
    }
    let mut c = helper_words(a, &format!("admin --root-helper {action}"))?;
    add_serial(&mut c, serial)?;
    Ok(c)
}

/// The same root-side steps as words, for the root server: it starts them without a shell.
/// `action` is one of [`ADMIN_ACTIONS`] or "open".
pub fn helper_argv(a: &HelperArgs, action: &str, serial: Option<&str>) -> Result<Vec<String>, String> {
    // The same checks, and the same refusals.
    if action == "open" { helper_command(a, serial)? } else { admin_helper_command(a, action, serial)? };
    let mut w: Vec<String> = if action == "open" { vec!["open".into(), "--root-helper".into()] } else { vec!["admin".into(), "--root-helper".into(), action.into()] };
    w.push(a.dev.into());
    for (flag, value) in [("--user", a.user.to_string()), ("--uid", a.uid.to_string()), ("--gid", a.gid.to_string()), ("--home", a.home.to_string())] {
        w.extend([flag.to_string(), value]);
    }
    if action == "open" && a.write {
        w.push("--write".into());
    }
    if let Some(s) = serial {
        w.extend(["--serial".to_string(), s.to_string()]);
    }
    Ok(w)
}

/// `identity` only reads which drive it is: the app needs the serial number before it may change files.
pub const ADMIN_ACTIONS: &[&str] = &["health", "repair", "undo", "eject", "identity"];

/// An NTFS volume serial number as `ntfs-ai info` prints it.
pub fn valid_serial(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn helper_words(a: &HelperArgs, mode: &str) -> Result<String, String> {
    if !valid_partition(a.dev) {
        return Err(format!("{} is not a /dev/diskNsM partition", a.dev));
    }
    if !valid_user(a.user) {
        return Err(format!("user name {:?} is not usable", a.user));
    }
    Ok(format!(
        "{} {mode} {} --user {} --uid {} --gid {} --home {}",
        sh_quote(a.exe),
        sh_quote(a.dev),
        sh_quote(a.user),
        a.uid,
        a.gid,
        sh_quote(a.home)
    ))
}

// The root side's answer travels through `do shell script`, which turns line feeds into
// carriage returns and drops the last one, and through osascript's own printing. So it is one
// line of plain ASCII: a marker and the answer in hex. Only a FIRST line counts, so nothing a
// drive's label or a file name puts in later output can pass for an answer.
const ANSWER: &str = "NTFS-AI-ANSWER ";

pub fn encode_answer(json: &str) -> String {
    let hex: String = json.bytes().map(|b| format!("{b:02x}")).collect();
    format!("{ANSWER}{hex}")
}

pub fn decode_answer(out: &str) -> Option<String> {
    let hex = out.split(['\r', '\n']).next()?.strip_prefix(ANSWER)?.trim_end().as_bytes();
    if hex.is_empty() || hex.len() % 2 != 0 {
        return None;
    }
    let bytes: Option<Vec<u8>> = hex.chunks(2).map(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok()).collect();
    String::from_utf8(bytes?).ok()
}

// ---------------------------------------------------------------------------------------------
// Which volumes ntfs-ai itself has open: its live processes, from `ps -o pid=,uid=,command=`.

/// A running ntfs-ai that names a partition on its command line.
#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: i32,
    pub uid: u32,
    pub dev: String,
    /// `Some` for `mount`: the mount point as typed, "" when it was left out.
    pub mount: Option<String>,
    pub serial: Option<String>,
}

/// File names the ntfs-ai binary goes by (the app carries it as ntfs-ai-cli).
pub fn is_our_exe(path: &str) -> bool {
    matches!(path.rsplit('/').next(), Some("ntfs-ai" | "ntfs-ai-cli"))
}

/// Parse one `ps` line. `ps` joins the arguments with spaces, so the mount point is whatever
/// follows the device; the caller accepts it only if the mount table has that very path. The
/// caller also confirms the process's executable: a shell whose script mentions ntfs-ai can
/// get through here.
pub fn parse_ps_line(line: &str) -> Option<Proc> {
    let (pid, rest) = line.trim_start().split_once(' ')?;
    let (uid, cmd) = rest.trim_start().split_once(' ')?;
    let (pid, uid) = (pid.parse().ok()?, uid.parse().ok()?);
    let cmd = cmd.trim_start();
    // The end of argv[0], which may hold spaces itself.
    let end = cmd.match_indices("ntfs-ai").find_map(|(i, m)| {
        let after = &cmd[i + m.len()..];
        let len = if after.starts_with("-cli ") { m.len() + 4 } else { m.len() };
        let starts = i == 0 || cmd.as_bytes()[i - 1] == b'/';
        (starts && cmd[i + len..].starts_with(' ')).then_some(i + len)
    })?;
    let mut rest = cmd[end..].trim_start();
    let mut serial = None;
    loop {
        let (word, tail) = rest.split_once(' ').unwrap_or((rest, ""));
        match word {
            "--json" | "--write" | "--dry-run" | "--allow-device" | "-l" => rest = tail,
            "--expect-serial" | "--min-free" => {
                let (v, t) = tail.split_once(' ').unwrap_or((tail, ""));
                if word == "--expect-serial" {
                    serial = Some(v.to_string());
                }
                rest = t;
            }
            _ => break,
        }
    }
    // The first partition named; later words may be file names that merely look like one.
    let at = rest.find("/dev/disk").or_else(|| rest.find("/dev/rdisk"))?;
    let word = rest[at..].split(' ').next()?;
    let dev = normalize_partition(word);
    if !valid_partition(&dev) {
        return None;
    }
    let mount = (rest[..at].trim_end() == "mount").then(|| {
        let mut t = rest[at + word.len()..].trim_start_matches(' ');
        // Flags may also come last.
        while let Some(s) = ["--write", "--json", "--allow-device"].iter().find_map(|f| t.strip_suffix(f)) {
            t = s.trim_end_matches(' ');
        }
        t.to_string()
    });
    if rest.starts_with("admin eject ") || rest.starts_with("admin --root-helper eject ") {
        return None; // an eject waits for the others; it never holds the drive
    }
    Some(Proc { pid, uid, dev, mount, serial })
}

/// `/dev/disk4s1` to `/dev/disk4`.
pub fn whole_disk(dev: &str) -> Option<String> {
    let rest = dev.strip_prefix("/dev/disk").filter(|_| valid_partition(dev))?;
    Some(format!("/dev/disk{}", rest.split_once('s')?.0))
}

/// Did the mount process say, when it closed, that the volume checked clean? `log` is what it
/// wrote after the eject was asked for. The drive's label is in the line, so both ends count.
pub fn closed_clean(log: &str) -> bool {
    log.lines().any(|l| l.starts_with("unmounted ") && l.ends_with("; the drive checks clean and is safe to unplug"))
}

/// The `osascript -e` program that shows the standard macOS password dialog and runs `shell`.
pub fn admin_osascript(shell: &str, prompt: &str) -> String {
    format!(
        "do shell script {} with prompt {} with administrator privileges",
        applescript_str(shell),
        applescript_str(prompt)
    )
}

pub fn notification_script(title: &str, message: &str) -> String {
    format!("display notification {} with title {}", applescript_str(message), applescript_str(title))
}

/// The directory name under /Volumes that `ntfs-ai mount` picks for a volume label.
pub fn volume_dir_name(label: &str) -> String {
    let l: String = label.chars().filter(|c| *c != '/' && !c.is_control()).collect();
    // "." and ".." would mount over the folder itself or its parent.
    if matches!(l.trim(), "" | "." | "..") { "NTFS".to_string() } else { l }
}

/// How the name of the folder starts that the socket behind a mount is in. 16 random hex digits follow.
pub const DOOR: &str = "ntfs-ai-mount.";

/// Is this a mount source of ntfs-ai's own: `<`, the socket, and `>:/`? Anyone's NFS mount may
/// look much like it, so the whole path has to be one `mount` makes. Versions before the socket
/// left `localhost:/`, and such a mount can still be open after an update.
pub fn is_our_mount(from: &str) -> bool {
    let Some((base, name)) = from.strip_prefix('<').and_then(|f| f.strip_suffix("/nfs>:/")).and_then(|f| f.rsplit_once('/')) else {
        return from == "localhost:/";
    };
    let hex = |h: &str| h.len() == 16 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    // A user's own cache folder, as macOS names it: two names below /var/folders, then C.
    let user = |b: &str| matches!(b.strip_prefix("/private/var/folders/").map(|b| b.split('/').collect::<Vec<_>>()).as_deref(), Some([a, b, "C"]) if a.chars().count() == 2 && b.chars().count() > 2);
    name.strip_prefix(DOOR).is_some_and(hex) && (base == "/private/var/run" || user(base))
}

/// Is `mountpoint` an entry in `mount` output?
pub fn mount_table_has(table: &str, mountpoint: &str) -> bool {
    let needle = format!(" on {mountpoint} (");
    table.lines().any(|l| l.contains(&needle))
}

/// The mount point the helper printed, from its `MOUNTED <path>` line.
pub fn parse_helper_output(out: &str) -> Option<String> {
    out.lines().rev().find_map(|l| l.strip_prefix("MOUNTED ").map(|p| p.trim().to_string())).filter(|p| !p.is_empty())
}

// ---------------------------------------------------------------------------------------------
// autostart

pub const AUTOSTART_LABEL: &str = "com.ntfs-ai.autostart";

/// A per-user LaunchAgent that starts `ntfs-ai autostart run` whenever a filesystem mounts.
pub fn launch_agent_plist(exe: &str, log: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
\t<key>Label</key>\n\t<string>{AUTOSTART_LABEL}</string>\n\
\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{}</string>\n\t\t<string>autostart</string>\n\t\t<string>run</string>\n\t</array>\n\
\t<key>StartOnMount</key>\n\t<true/>\n\
\t<key>RunAtLoad</key>\n\t<false/>\n\
\t<key>ProcessType</key>\n\t<string>Background</string>\n\
\t<key>StandardOutPath</key>\n\t<string>{}</string>\n\
\t<key>StandardErrorPath</key>\n\t<string>{}</string>\n\
</dict>\n\
</plist>\n",
        xml_escape(exe),
        xml_escape(log),
        xml_escape(log)
    )
}

/// Seconds since the epoch at boot, from `sysctl -n kern.boottime` (`{ sec = 1765000000, usec = 1 } ...`).
pub fn parse_boottime(s: &str) -> Option<u64> {
    let rest = s.split("sec =").nth(1)?;
    rest.trim_start().split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// The remembered-notifications file: first line `boot <sec>`, then one key per line.
/// Returns the keys only if it was written during this boot.
pub fn parse_notified(text: &str, boot: u64) -> Vec<String> {
    let mut lines = text.lines();
    match lines.next().and_then(|l| l.strip_prefix("boot ")).and_then(|b| b.trim().parse::<u64>().ok()) {
        Some(b) if b == boot => lines.map(str::to_string).filter(|l| !l.is_empty()).collect(),
        _ => Vec::new(),
    }
}

pub fn format_notified(boot: u64, keys: &[String]) -> String {
    let mut s = format!("boot {boot}\n");
    for k in keys {
        s.push_str(k);
        s.push('\n');
    }
    s
}
