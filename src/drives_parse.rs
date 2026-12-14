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

/// The shell command the password dialog runs: ntfs-ai's own hidden root-side step.
pub fn helper_command(a: &HelperArgs) -> Result<String, String> {
    if !valid_partition(a.dev) {
        return Err(format!("{} is not a /dev/diskNsM partition", a.dev));
    }
    if !valid_user(a.user) {
        return Err(format!("user name {:?} is not usable", a.user));
    }
    let mut c = format!(
        "{} open --root-helper {} --user {} --uid {} --gid {} --home {}",
        sh_quote(a.exe),
        sh_quote(a.dev),
        sh_quote(a.user),
        a.uid,
        a.gid,
        sh_quote(a.home)
    );
    if a.write {
        c.push_str(" --write");
    }
    Ok(c)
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
    let l: String = label.chars().filter(|c| !matches!(c, '/' | '\0')).collect();
    if l.trim().is_empty() { "NTFS".to_string() } else { l }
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
