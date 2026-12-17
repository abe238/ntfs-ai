//! `ntfs-ai mcp`: an optional MCP (Model Context Protocol) server on stdin and stdout.
//!
//! Newline-delimited JSON-RPC 2.0, one object per line. Nothing but responses goes to stdout;
//! logs go to stderr. Every tool call runs this same binary as a child process with `--json`,
//! so each existing guard (serial check, protected drives, dirty and hibernation refusals,
//! locks) applies unchanged. This file never calls the engine directly.
//!
//! Write tools run as a dry run unless the caller passes `dry_run: false`.
//!
//! Known ceiling: requests are handled one at a time, so a long copy blocks the next request
//! (including `ping`) until the child ends. A child is killed after 30 minutes.

use crate::invoker::as_invoker;
use serde_json::{json, Map, Value};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

type BoxResult<T> = Result<T, Box<dyn std::error::Error>>;

const PROTOCOL: &str = "2025-06-18";
const CHILD_LIMIT: Duration = Duration::from_secs(30 * 60);

const INSTRUCTIONS: &str = "ntfs-ai reads and writes NTFS volumes (image files, unmounted partitions such as /dev/disk4s1, or an attached drive by its name). \
Rules: (1) Every write tool runs as a dry run unless dry_run is false: show the user the dry run, and run it for real only after they agree. \
(2) Real disks need expect_serial, read with the info tool; disk numbers change on replug, the serial does not. \
(3) A protected error is final: never try to get around it. \
(4) Prefer one find over walking folders with ls, and one batch over a loop of mv or mkdir calls. \
(5) Branch on the code field of a failed result, and tell the user its fix line as it is. \
(6) Never retry a refusal blindly: hibernated, dirty, journal_pending and bitlocker need the user to act in Windows; busy means wait; mounted means diskutil unmount first.";

const WRITE_NOTE: &str = " Runs as a dry run unless dry_run is false. Show the user the dry run first. Real disks need expect_serial from the info tool.";

/// Flags the CLI takes out of the argument list wherever they appear, so a value equal to
/// one of them would be swallowed instead of reaching its command.
const GLOBAL_FLAGS: &[&str] = &["--json", "--dry-run", "--allow-device", "--expect-serial", "--min-free", "--undo", "--write", "-l", "-h", "--help", "-V", "--version"];

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Read,
    /// Reads the volume, but can make a new file on the Mac.
    Local,
    Write { destructive: bool, idempotent: bool },
}

/// name, JSON type ("string", "boolean", "integer" or "string|integer"), description
type Prop = (&'static str, &'static str, &'static str);

struct Tool {
    name: &'static str,
    kind: Kind,
    description: &'static str,
    props: &'static [Prop],
    required: &'static [&'static str],
}

const W: Kind = Kind::Write { destructive: false, idempotent: false };
const VOL: Prop = ("volume", "string", "An NTFS image file, an UNMOUNTED partition such as /dev/disk4s1, or the name of an attached drive such as OLD PC (any case; a name two drives share is refused with ambiguous_name).");

const TOOLS: &[Tool] = &[
    Tool { name: "drives", kind: Kind::Read, description: "List attached NTFS partitions: device, label, size, how macOS mounted them, protected or not, serial. macOS only; needs root.", props: &[], required: &[] },
    Tool { name: "info", kind: Kind::Read, description: "Volume label, serial, size, free space, and whether it can be written. Read the serial here before any write to a real disk.", props: &[VOL], required: &["volume"] },
    Tool { name: "ls", kind: Kind::Read, description: "List one folder of the volume.", props: &[VOL, ("path", "string", "NTFS folder path, starting with /."), ("long", "boolean", "Long listing with sizes and times.")], required: &["volume", "path"] },
    Tool { name: "find", kind: Kind::Read, description: "List everything under a folder, recursively, with filters. Prefer this to walking folders with ls. Entries are {path, dir, size, mtime}.", props: &[
        VOL,
        ("path", "string", "NTFS folder to search, starting with / (use / for the whole volume)."),
        ("name", "string", "Glob on the file name: * and ?, any case."),
        ("ext", "string", "Comma-separated extensions, for example jpg,heic."),
        ("min_size", "string|integer", "Smallest size: bytes, or 10K 5M 1G (K = 1024)."),
        ("max_size", "string|integer", "Largest size: bytes, or 10K 5M 1G (K = 1024)."),
        ("newer", "string|integer", "Modified on or after: YYYY or YYYY-MM-DD, UTC."),
        ("older", "string|integer", "Modified before: YYYY or YYYY-MM-DD, UTC."),
        ("type", "string", "f for files, d for folders."),
    ], required: &["volume", "path"] },
    Tool { name: "check", kind: Kind::Read, description: "Read-only check of the volume's structures.", props: &[VOL], required: &["volume"] },
    Tool { name: "windows_ready", kind: Kind::Local, description: "Will Windows open this drive cleanly? Checks names, case clashes, long paths, Mac clutter and the dirty flag. Reads the volume only; with plan it writes a NEW local file holding a fix batch (never overwrites).", props: &[VOL, ("plan", "string", "Local file path to write the fix plan to; it must not exist yet. Run its lines with the batch tool.")], required: &["volume"] },
    Tool { name: "get", kind: Kind::Local, description: "Copy a file off the volume to the Mac. Reads the volume only, but it writes a NEW local file: it never overwrites local_path.", props: &[VOL, ("path", "string", "NTFS file path, starting with /."), ("local_path", "string", "Local destination file; it must not exist yet.")], required: &["volume", "path", "local_path"] },
    Tool { name: "help", kind: Kind::Read, description: "Every ntfs-ai command as data: arguments, flags, and whether it writes.", props: &[], required: &[] },
    Tool { name: "put", kind: W, description: "Copy a local file onto the volume, then verify it. Never overwrites.", props: &[VOL, ("local_path", "string", "Local file to copy in."), ("path", "string", "NTFS destination path, starting with /.")], required: &["volume", "local_path", "path"] },
    Tool { name: "mkdir", kind: W, description: "Make one folder.", props: &[VOL, ("path", "string", "NTFS folder path to create, starting with /.")], required: &["volume", "path"] },
    Tool { name: "mv", kind: W, description: "Rename or move a file or folder. Never overwrites.", props: &[VOL, ("from", "string", "Existing NTFS path."), ("to", "string", "New NTFS path.")], required: &["volume", "from", "to"] },
    Tool { name: "rm", kind: Kind::Write { destructive: true, idempotent: false }, description: "Remove a file or an EMPTY folder. Permanent: it cannot be undone.", props: &[VOL, ("path", "string", "NTFS path to remove.")], required: &["volume", "path"] },
    Tool { name: "touch", kind: Kind::Write { destructive: false, idempotent: true }, description: "Set a file's modification time.", props: &[VOL, ("path", "string", "NTFS path."), ("mtime", "integer", "New modification time in Unix seconds.")], required: &["volume", "path", "mtime"] },
    Tool { name: "attrib", kind: Kind::Write { destructive: false, idempotent: true }, description: "Set or clear hidden, read-only and system on a path.", props: &[VOL, ("path", "string", "NTFS path."), ("flags", "string", "Space-separated flags from +h -h +r -r +s -s, for example \"+h -r\".")], required: &["volume", "path", "flags"] },
    Tool { name: "label", kind: Kind::Write { destructive: false, idempotent: true }, description: "Set the volume label.", props: &[VOL, ("label", "string", "The new label.")], required: &["volume", "label"] },
    Tool { name: "batch", kind: Kind::Write { destructive: true, idempotent: false }, description: "Run many write commands in one go: one line each, as on the command line minus ntfs-ai and the volume (mkdir /A, mv /a /A/a, put ./x /x, rm, touch, attrib, label, ln). Quote names with spaces. Every line is checked first and one bad line refuses the whole batch. rm lines cannot be undone.", props: &[VOL, ("lines", "string", "The batch file contents, one command per line; a line starting with # is a comment.")], required: &["volume", "lines"] },
    Tool { name: "undo", kind: W, description: "Reverse the last batch on this volume, where it can be reversed (rm and stream lines cannot).", props: &[VOL], required: &["volume"] },
];

const DRY_RUN_PROP: Prop = ("dry_run", "boolean", "Default true. Pass false to really write.");
const SERIAL_PROP: Prop = ("expect_serial", "string", "The NTFS serial from the info tool. Required to write to a real disk (/dev/...).");

fn tool_json(t: &Tool) -> Value {
    let write = matches!(t.kind, Kind::Write { .. });
    let mut props = Map::new();
    let extra: &[Prop] = if write { &[DRY_RUN_PROP, SERIAL_PROP] } else { &[] };
    for (name, ty, desc) in t.props.iter().chain(extra) {
        let ty = if *ty == "string|integer" { json!(["string", "integer"]) } else { json!(ty) };
        props.insert(name.to_string(), json!({"type": ty, "description": desc}));
    }
    let mut description = t.description.to_string();
    if write {
        description.push_str(WRITE_NOTE);
    }
    let annotations = match t.kind {
        Kind::Read => json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false}),
        Kind::Local => json!({"readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false}),
        Kind::Write { destructive, idempotent } => json!({"readOnlyHint": false, "destructiveHint": destructive, "idempotentHint": idempotent, "openWorldHint": false}),
    };
    json!({
        "name": t.name,
        "description": description,
        "inputSchema": {"type": "object", "properties": props, "required": t.required, "additionalProperties": false},
        "annotations": annotations,
    })
}

fn type_ok(ty: &str, v: &Value) -> bool {
    match ty {
        "string" => v.is_string(),
        "boolean" => v.is_boolean(),
        "integer" => v.is_i64() || v.is_u64(),
        _ => v.is_string() || v.is_i64() || v.is_u64(), // "string|integer"
    }
}

/// A removed-on-drop temp file holding a batch.
struct TempBatch(PathBuf);

impl Drop for TempBatch {
    fn drop(&mut self) {
        let _ = as_invoker(&self.0, || std::fs::remove_file(&self.0));
    }
}

fn temp_batch(dir: &Path, lines: &str) -> Result<TempBatch, String> {
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let path = dir.join(format!("ntfs-ai-mcp-batch-{}-{}-{}.txt", std::process::id(), nanos, N.fetch_add(1, Ordering::Relaxed)));
    let mut f = as_invoker(&path, || std::fs::OpenOptions::new().write(true).create_new(true).open(&path))
        .and_then(|f| Ok(f?))
        .map_err(|e| format!("could not write the batch file: {e}"))?;
    let guard = TempBatch(path);
    f.write_all(lines.as_bytes()).map_err(|e| format!("could not write the batch file: {e}"))?;
    Ok(guard)
}

/// Check the arguments against the tool's schema and build the child's command line.
fn build(t: &Tool, args: &Map<String, Value>) -> Result<(Vec<String>, Option<TempBatch>), String> {
    let write = matches!(t.kind, Kind::Write { .. });
    let extra: &[Prop] = if write { &[DRY_RUN_PROP, SERIAL_PROP] } else { &[] };
    let props: Vec<&Prop> = t.props.iter().chain(extra).collect();
    for k in args.keys() {
        if !props.iter().any(|p| p.0 == k) {
            return Err(format!("{}: unknown argument \"{k}\"; it takes: {}", t.name, props.iter().map(|p| p.0).collect::<Vec<_>>().join(", ")));
        }
    }
    for r in t.required {
        if !args.contains_key(*r) {
            return Err(format!("{}: missing required argument \"{r}\"", t.name));
        }
    }
    for (name, ty, _) in &props {
        if let Some(v) = args.get(*name) {
            if !type_ok(ty, v) {
                return Err(format!("{}: argument \"{name}\" must be of type {}", t.name, ty.replace('|', " or ")));
            }
        }
    }
    // Text for a string or integer argument; None when absent.
    let get = |k: &str| -> Option<String> {
        args.get(k).map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
    };
    let req = |k: &str| get(k).unwrap_or_default();
    // Values that become command-line words must not be mistaken for a flag by the CLI.
    for (name, ty, _) in &props {
        if *ty == "boolean" || matches!(*name, "lines" | "flags") {
            continue;
        }
        if let Some(s) = get(name) {
            if GLOBAL_FLAGS.contains(&s.as_str()) {
                return Err(format!("{}: \"{name}\" cannot be {s}; the command line would take it for a flag", t.name));
            }
            if matches!(*name, "volume" | "local_path" | "plan" | "path" | "from" | "to") && s.starts_with('-') {
                return Err(format!("{}: \"{name}\" cannot start with -; use an absolute path", t.name));
            }
        }
    }
    let mut argv: Vec<String> = vec!["--json".into()];
    if write {
        let dry = match args.get("dry_run") {
            Some(v) => v.as_bool().unwrap_or(true),
            None => true,
        };
        if dry {
            argv.push("--dry-run".into());
        }
        if let Some(s) = get("expect_serial") {
            argv.extend(["--allow-device".into(), "--expect-serial".into(), s]);
        }
    }
    let mut temp = None;
    let cmd = if t.name == "windows_ready" { "windows-ready" } else { t.name };
    argv.push(cmd.into());
    match t.name {
        "drives" | "help" => {}
        "info" | "check" | "undo" => argv.push(req("volume")),
        "ls" => {
            argv.extend([req("volume"), req("path")]);
            if args.get("long").and_then(Value::as_bool) == Some(true) {
                argv.push("-l".into());
            }
        }
        "find" => {
            argv.extend([req("volume"), req("path")]);
            for (key, flag) in [("name", "--name"), ("ext", "--ext"), ("min_size", "--min-size"), ("max_size", "--max-size"), ("newer", "--newer"), ("older", "--older"), ("type", "--type")] {
                if let Some(v) = get(key) {
                    argv.extend([flag.into(), v]);
                }
            }
        }
        "windows_ready" => {
            argv.push(req("volume"));
            if let Some(p) = get("plan") {
                argv.extend(["--plan".into(), p]);
            }
        }
        "get" => argv.extend([req("volume"), req("path"), req("local_path")]),
        "put" => argv.extend([req("volume"), req("local_path"), req("path")]),
        "mkdir" | "rm" => argv.extend([req("volume"), req("path")]),
        "mv" => argv.extend([req("volume"), req("from"), req("to")]),
        "touch" => argv.extend([req("volume"), req("path"), "--mtime".into(), req("mtime")]),
        "attrib" => {
            let flags: Vec<String> = req("flags").split_whitespace().map(String::from).collect();
            if flags.is_empty() {
                return Err("attrib: flags must hold at least one of +h -h +r -r +s -s".into());
            }
            // Any other word could be one of the CLI's own options, such as --allow-device.
            if let Some(f) = flags.iter().find(|f| !matches!(f.as_str(), "+h" | "-h" | "+r" | "-r" | "+s" | "-s")) {
                return Err(format!("attrib: {f} is not one of +h -h +r -r +s -s"));
            }
            argv.extend([req("volume"), req("path")]);
            argv.extend(flags);
        }
        "label" => argv.extend([req("volume"), req("label")]),
        "batch" => {
            let file = temp_batch(&std::env::temp_dir(), &req("lines"))?;
            argv.extend([req("volume"), file.0.to_string_lossy().into_owned()]);
            temp = Some(file);
        }
        other => return Err(format!("{other}: not mapped")),
    }
    Ok((argv, temp))
}

struct Outcome {
    stdout: String,
    stderr: String,
    success: bool,
    timed_out: bool,
}

/// Run `cmd` with no stdin, capture stdout and stderr, and kill it after `limit`.
fn run_child(cmd: &mut Command, limit: Duration) -> std::io::Result<Outcome> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    fn drain(mut r: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    }
    let out = drain(child.stdout.take().expect("piped"));
    let err = drain(child.stderr.take().expect("piped"));
    let start = Instant::now();
    let (success, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status.success(), false);
        }
        if start.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            break (false, true);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Ok(Outcome { stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default(), success, timed_out })
}

fn tool_result(text: String, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

/// Ok: a tool result (errors in the tool's own work are results with isError). Err: a JSON-RPC error.
fn call_tool(exe: &Path, params: Option<&Value>) -> Result<Value, Value> {
    let bad = |m: &str| Err(json!({"code": -32602, "message": m}));
    let Some(params) = params.and_then(Value::as_object) else { return bad("tools/call needs params with a tool name") };
    let Some(name) = params.get("name").and_then(Value::as_str) else { return bad("tools/call needs params.name") };
    let Some(tool) = TOOLS.iter().find(|t| t.name == name) else { return bad(&format!("unknown tool {name}")) };
    let empty = Map::new();
    let args = match params.get("arguments") {
        None | Some(Value::Null) => &empty,
        Some(Value::Object(m)) => m,
        Some(_) => return Ok(tool_result(format!("{name}: arguments must be an object"), true)),
    };
    let (argv, _temp) = match build(tool, args) {
        Ok(x) => x,
        Err(msg) => return Ok(tool_result(msg, true)),
    };
    let outcome = match run_child(Command::new(exe).args(&argv), CHILD_LIMIT) {
        Ok(o) => o,
        Err(e) => return Ok(tool_result(format!("{name}: could not run ntfs-ai: {e}"), true)),
    };
    if outcome.timed_out {
        return Ok(tool_result(format!("{name}: stopped after {} minutes; the command was killed. Check the volume with the check tool.", CHILD_LIMIT.as_secs() / 60), true));
    }
    let stdout = outcome.stdout.trim();
    if stdout.is_empty() {
        let text = outcome.stderr.trim().to_string();
        return Ok(tool_result(text, !outcome.success));
    }
    let doc_failed = serde_json::from_str::<Value>(stdout).ok().and_then(|d| d.get("ok").and_then(Value::as_bool)) == Some(false);
    Ok(tool_result(stdout.to_string(), doc_failed || !outcome.success))
}

fn response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// One incoming message: the reply to send, or None for notifications and replies.
fn handle(msg: &Value, exe: &Path) -> Option<Value> {
    let Some(obj) = msg.as_object() else { return Some(error(&Value::Null, -32600, "a request is a JSON object")) };
    let id = obj.get("id");
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        // A response from the client (it has no method) is ignored; anything else is malformed.
        if id.is_some() && (obj.contains_key("result") || obj.contains_key("error")) {
            return None;
        }
        return Some(error(id.unwrap_or(&Value::Null), -32600, "missing method"));
    };
    let id = id?; // no id: a notification, which never gets a reply
    let params = obj.get("params");
    Some(match method {
        "initialize" => {
            let version = params.and_then(|p| p.get("protocolVersion")).and_then(Value::as_str).unwrap_or(PROTOCOL);
            response(id, json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "ntfs-ai", "version": env!("CARGO_PKG_VERSION")},
                "instructions": INSTRUCTIONS,
            }))
        }
        "ping" => response(id, json!({})),
        "tools/list" => response(id, json!({"tools": TOOLS.iter().map(tool_json).collect::<Vec<_>>()})),
        "tools/call" => match call_tool(exe, params) {
            Ok(r) => response(id, r),
            Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": e}),
        },
        other => error(id, -32601, &format!("method not found: {other}")),
    })
}

pub fn run(rest: &[String]) -> BoxResult<()> {
    if !rest.is_empty() {
        return Err("mcp takes no arguments; see --help".into());
    }
    let exe = std::env::current_exe()?;
    eprintln!("ntfs-ai mcp {}: reading JSON-RPC lines on stdin", env!("CARGO_PKG_VERSION"));
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            return Ok(()); // the client closed stdin
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let reply = match serde_json::from_slice::<Value>(&line) {
            Ok(msg) => handle(&msg, &exe),
            Err(e) => Some(error(&Value::Null, -32700, &format!("parse error: {e}"))),
        };
        if let Some(reply) = reply {
            let mut out = std::io::stdout().lock();
            // A closed stdout means the client is gone: stop.
            if writeln!(out, "{reply}").and_then(|_| out.flush()).is_err() {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_over_the_limit_is_killed() {
        let started = Instant::now();
        let o = run_child(Command::new("sleep").arg("30"), Duration::from_millis(200)).unwrap();
        assert!(o.timed_out && !o.success);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn write_tools_default_to_a_dry_run_and_serial_adds_device_flags() {
        let mkdir = TOOLS.iter().find(|t| t.name == "mkdir").unwrap();
        let a = |v: Value| v.as_object().unwrap().clone();
        let (argv, _) = build(mkdir, &a(json!({"volume": "/x.img", "path": "/A"}))).unwrap();
        assert_eq!(argv, ["--json", "--dry-run", "mkdir", "/x.img", "/A"]);
        let (argv, _) = build(mkdir, &a(json!({"volume": "/dev/disk4s1", "path": "/A", "dry_run": false, "expect_serial": "ABC"}))).unwrap();
        assert_eq!(argv, ["--json", "--allow-device", "--expect-serial", "ABC", "mkdir", "/dev/disk4s1", "/A"]);
        assert!(build(mkdir, &a(json!({"volume": "/x.img"}))).is_err());
        assert!(build(mkdir, &a(json!({"volume": "/x.img", "path": "--dry-run"}))).is_err());
        assert!(build(mkdir, &a(json!({"volume": "/x.img", "path": "/A", "dryrun": false}))).is_err());
    }

    #[test]
    fn a_tool_that_writes_a_local_file_does_not_claim_to_be_read_only() {
        for t in TOOLS {
            let j = tool_json(t);
            let read_only = !matches!(t.kind, Kind::Write { .. }) && !matches!(t.name, "get" | "windows_ready");
            assert_eq!(j["annotations"]["readOnlyHint"], json!(read_only), "{}", t.name);
            // These two change nothing on the volume, so there is nothing to run dry.
            if matches!(t.name, "get" | "windows_ready") {
                assert!(j["inputSchema"]["properties"].get("dry_run").is_none() && j["annotations"]["destructiveHint"] == json!(false), "{}", t.name);
            }
        }
        let get = TOOLS.iter().find(|t| t.name == "get").unwrap();
        let args = json!({"volume": "/x.img", "path": "/A", "local_path": "/tmp/a"});
        assert_eq!(build(get, args.as_object().unwrap()).unwrap().0, ["--json", "get", "/x.img", "/A", "/tmp/a"]);
    }

    #[test]
    fn root_keeps_a_batch_as_the_user() {
        let root = crate::invoker::sys::PretendRoot::new("mcp");
        let batch = temp_batch(&root.0, "mkdir /A\n").unwrap();
        let path = batch.0.clone();
        assert_eq!(root.open(|| std::fs::read_to_string(&path)).unwrap(), "mkdir /A\n");
        drop(batch);
        assert!(!root.open(|| path.exists()), "the batch file is left behind");
    }

    #[test]
    fn only_the_six_attribute_flags_reach_the_command_line() {
        let attrib = TOOLS.iter().find(|t| t.name == "attrib").unwrap();
        let argv = |flags: &str| build(attrib, json!({"volume": "/dev/disk4s1", "path": "/A", "flags": flags}).as_object().unwrap()).map(|b| b.0);
        assert_eq!(argv("+h  -r\t+s").unwrap(), ["--json", "--dry-run", "attrib", "/dev/disk4s1", "/A", "+h", "-r", "+s"]);
        assert_eq!(argv("-h +r -s").unwrap()[5..], ["-h", "+r", "-s"]);
        for bad in ["+h --allow-device", "--expect-serial 1A2B3C4D5E6F7081 +h", "--json", "-l", "+x", "h", "/etc", "+hr", "", " "] {
            assert!(argv(bad).is_err(), "{bad:?} reached the command line");
        }
    }

    #[test]
    fn a_path_on_the_volume_cannot_be_an_option() {
        let build = |name: &str, v: Value| build(TOOLS.iter().find(|t| t.name == name).unwrap(), v.as_object().unwrap());
        assert!(build("find", json!({"volume": "/x.img", "path": "--type"})).is_err());
        assert!(build("touch", json!({"volume": "/x.img", "path": "--created", "mtime": 1})).is_err());
        assert!(build("mv", json!({"volume": "/x.img", "from": "-a", "to": "/b"})).is_err());
        assert!(build("mv", json!({"volume": "/x.img", "from": "/a", "to": "-b"})).is_err());
        assert!(build("label", json!({"volume": "/x.img", "label": "-OLD-"})).is_ok(), "a label may start with a dash");
    }
}
