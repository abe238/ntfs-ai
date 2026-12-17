//! Tests for `ntfs-ai mcp`: the MCP server speaks newline-delimited JSON-RPC on stdio and runs
//! each tool as a child `ntfs-ai --json` call.
//!
//! Every image and fake home lives in a fresh temp folder that is deleted afterwards (the server
//! is also given that folder as TMPDIR, so its batch temp files can be checked). Needs the
//! reference tools (scripts/build-ntfsprogs.sh).

use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

fn tools() -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/ntfsprogs");
    assert!(p.join("mkntfs").exists(), "reference tools missing: run scripts/build-ntfsprogs.sh");
    p
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let p = std::env::temp_dir().join(format!("ntfs-ai-mcp-test-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(p.join("home")).unwrap();
        fs::create_dir_all(p.join("tmp")).unwrap();
        Scratch(p)
    }
    fn path(&self, n: &str) -> PathBuf {
        self.0.join(n)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A 64 MB sparse image formatted by mkntfs, label TESTVOL.
fn make_image(s: &Scratch, name: &str) -> String {
    let img = s.path(name);
    File::create(&img).unwrap().set_len(64 << 20).unwrap();
    let out = Command::new(tools().join("mkntfs")).args(["-F", "-Q", "-c", "4096", "-L", "TESTVOL"]).arg(&img).output().unwrap();
    assert!(out.status.success(), "mkntfs failed: {}", String::from_utf8_lossy(&out.stderr));
    img.to_str().unwrap().to_string()
}

/// A running `ntfs-ai mcp`.
struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    next_id: u64,
}

impl Server {
    fn start(s: &Scratch) -> Server {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ntfs-ai"))
            .arg("mcp")
            .env("HOME", s.path("home"))
            .env("TMPDIR", s.path("tmp"))
            .env_remove("SUDO_USER")
            .env_remove("SUDO_UID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let out = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Server { child, stdin, lines: rx, next_id: 1 }
    }

    fn send_raw(&mut self, line: &str) {
        let w = self.stdin.as_mut().unwrap();
        writeln!(w, "{line}").unwrap();
        w.flush().unwrap();
    }

    /// The next line the server printed, parsed. Panics after 60 s of silence.
    fn recv(&mut self) -> Value {
        let line = self.lines.recv_timeout(Duration::from_secs(60)).expect("the server printed nothing");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send_raw(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string());
        let r = self.recv();
        assert_eq!(r["id"], json!(id), "reply for another request: {r}");
        r
    }

    /// Call a tool; returns (isError, text).
    fn tool(&mut self, name: &str, args: Value) -> (bool, String) {
        let r = self.request("tools/call", json!({"name": name, "arguments": args}));
        assert!(r.get("error").is_none(), "{name}: JSON-RPC error {r}");
        let res = &r["result"];
        (res["isError"].as_bool().unwrap(), res["content"][0]["text"].as_str().unwrap().to_string())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn doc(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("tool text is not JSON ({e}): {text}"))
}

fn names_in_ls(text: &str) -> String {
    doc(text)["entries"].to_string()
}

#[test]
fn initialize_and_tools_list() {
    let s = Scratch::new("init");
    let mut srv = Server::start(&s);
    let r = srv.request("initialize", json!({"protocolVersion": "2099-01-01", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}));
    assert_eq!(r["jsonrpc"], "2.0");
    assert_eq!(r["result"]["protocolVersion"], "2099-01-01", "the client's version is echoed");
    assert_eq!(r["result"]["serverInfo"]["name"], "ntfs-ai");
    assert_eq!(r["result"]["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(r["result"]["capabilities"]["tools"].is_object());
    assert!(r["result"]["instructions"].as_str().unwrap().contains("dry run"));
    // Without a requested version the server names its own.
    let r = srv.request("initialize", json!({}));
    assert_eq!(r["result"]["protocolVersion"], "2025-06-18");

    let r = srv.request("tools/list", json!({}));
    let list = r["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = list.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort();
    let mut want = vec!["attrib", "batch", "check", "drives", "find", "get", "help", "info", "label", "ls", "mkdir", "mv", "put", "rm", "touch", "undo", "windows_ready"];
    want.sort();
    assert_eq!(names, want);
    for t in list {
        let n = t["name"].as_str().unwrap();
        assert_eq!(t["inputSchema"]["type"], "object", "{n}");
        assert!(t["inputSchema"]["properties"].is_object() && t["inputSchema"]["required"].is_array(), "{n}");
        assert!(t["annotations"]["readOnlyHint"].is_boolean(), "{n}");
        // get and windows_ready can make a local file, but change nothing on the volume.
        let local = matches!(n, "get" | "windows_ready");
        let writes = t["annotations"]["readOnlyHint"] == json!(false) && !local;
        let props = &t["inputSchema"]["properties"];
        assert_eq!(props.get("dry_run").is_some() && props.get("expect_serial").is_some(), writes, "{n}: write tools take dry_run and expect_serial, read tools do not");
        if writes {
            assert!(t["description"].as_str().unwrap().contains("Runs as a dry run unless dry_run is false"), "{n}");
        }
    }
    let by = |n: &str| list.iter().find(|t| t["name"] == n).unwrap();
    assert_eq!(by("rm")["annotations"]["destructiveHint"], true);
    assert_eq!(by("batch")["annotations"]["destructiveHint"], true);
    assert_eq!(by("get")["annotations"]["readOnlyHint"], false);
    assert_eq!(by("ls")["annotations"]["readOnlyHint"], true);
    assert_eq!(by("touch")["inputSchema"]["properties"]["mtime"]["type"], "integer");
}

#[test]
fn ping_unknown_method_malformed_line_and_notifications() {
    let s = Scratch::new("proto");
    let mut srv = Server::start(&s);
    assert_eq!(srv.request("ping", json!({}))["result"], json!({}));

    let r = srv.request("no/such", json!({}));
    assert_eq!(r["error"]["code"], -32601);

    srv.send_raw("{this is not json");
    let r = srv.recv();
    assert_eq!(r["error"]["code"], -32700);
    assert!(r["id"].is_null());

    // Notifications get no reply: the next line out belongs to the next request.
    srv.send_raw(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string());
    srv.send_raw(&json!({"jsonrpc": "2.0", "method": "no/such/notification"}).to_string());
    let r = srv.request("ping", json!({}));
    assert_eq!(r["result"], json!({}));

    // An unknown tool is a protocol error; bad arguments are a tool result.
    let r = srv.request("tools/call", json!({"name": "nope", "arguments": {}}));
    assert_eq!(r["error"]["code"], -32602);
    let (err, text) = srv.tool("mkdir", json!({"volume": "/tmp/x.img"}));
    assert!(err && text.contains("path"), "{text}");
    let (err, text) = srv.tool("touch", json!({"volume": "/tmp/x.img", "path": "/a", "mtime": "soon"}));
    assert!(err && text.contains("mtime"), "{text}");
    let (err, text) = srv.tool("ls", json!({"volume": "/tmp/x.img", "path": "--json"}));
    assert!(err && text.contains("flag"), "{text}");
}

#[test]
fn ls_on_a_fresh_image_and_writes_default_to_a_dry_run() {
    let s = Scratch::new("writes");
    let img = make_image(&s, "vol.img");
    let mut srv = Server::start(&s);

    let (err, text) = srv.tool("ls", json!({"volume": img, "path": "/"}));
    assert!(!err, "{text}");
    let d = doc(&text);
    assert_eq!(d["ok"], true);
    assert_eq!(d["command"], "ls");

    let (err, text) = srv.tool("info", json!({"volume": img}));
    assert!(!err && doc(&text)["ok"] == true, "{text}");

    // No dry_run given: a dry run, so nothing is created.
    let (err, text) = srv.tool("mkdir", json!({"volume": img, "path": "/Photos"}));
    assert!(!err, "{text}");
    assert!(!names_in_ls(&srv.tool("ls", json!({"volume": img, "path": "/"})).1).contains("Photos"));
    let (_, text) = srv.tool("mkdir", json!({"volume": img, "path": "/Photos", "dry_run": true}));
    assert_eq!(doc(&text)["ok"], true);
    assert!(!names_in_ls(&srv.tool("ls", json!({"volume": img, "path": "/"})).1).contains("Photos"));

    // dry_run false really writes.
    let (err, text) = srv.tool("mkdir", json!({"volume": img, "path": "/Photos", "dry_run": false}));
    assert!(!err, "{text}");
    assert!(names_in_ls(&srv.tool("ls", json!({"volume": img, "path": "/"})).1).contains("Photos"));

    // A refusal: the folder exists. isError, and the text is the CLI's JSON with a code.
    let (err, text) = srv.tool("mkdir", json!({"volume": img, "path": "/Photos", "dry_run": false}));
    assert!(err, "{text}");
    assert!(text.contains("\"code\""), "{text}");
    assert_eq!(doc(&text)["ok"], false);

    // put, mv, touch, attrib, label, find, get, rm, each with a real run.
    let local = s.path("a.txt");
    fs::write(&local, b"hello").unwrap();
    let local = local.to_str().unwrap();
    let t = |srv: &mut Server, name: &str, args: Value| {
        let (err, text) = srv.tool(name, args);
        assert!(!err, "{name}: {text}");
        text
    };
    t(&mut srv, "put", json!({"volume": img, "local_path": local, "path": "/Photos/a.txt", "dry_run": false}));
    t(&mut srv, "mv", json!({"volume": img, "from": "/Photos/a.txt", "to": "/Photos/b.txt", "dry_run": false}));
    t(&mut srv, "touch", json!({"volume": img, "path": "/Photos/b.txt", "mtime": 1240000000, "dry_run": false}));
    t(&mut srv, "attrib", json!({"volume": img, "path": "/Photos/b.txt", "flags": "+h +r", "dry_run": false}));
    t(&mut srv, "label", json!({"volume": img, "label": "NEWLABEL", "dry_run": false}));
    let found = t(&mut srv, "find", json!({"volume": img, "path": "/", "name": "*.TXT", "type": "f", "max_size": "1K", "older": 2010}));
    assert!(doc(&found)["entries"].to_string().contains("/Photos/b.txt"), "{found}");
    let out = s.path("out.txt");
    t(&mut srv, "get", json!({"volume": img, "path": "/Photos/b.txt", "local_path": out.to_str().unwrap()}));
    assert_eq!(fs::read(&out).unwrap(), b"hello");
    let (err, _) = srv.tool("get", json!({"volume": img, "path": "/Photos/b.txt", "local_path": out.to_str().unwrap()}));
    assert!(err, "get must not overwrite");
    t(&mut srv, "check", json!({"volume": img}));
    t(&mut srv, "windows_ready", json!({"volume": img}));
    t(&mut srv, "help", json!({}));
    let (err, _) = srv.tool("rm", json!({"volume": img, "path": "/Photos/b.txt"}));
    assert!(!err);
    assert!(names_in_ls(&srv.tool("ls", json!({"volume": img, "path": "/Photos"})).1).contains("b.txt"), "rm without dry_run false must not remove");
    t(&mut srv, "rm", json!({"volume": img, "path": "/Photos/b.txt", "dry_run": false}));
    assert!(!names_in_ls(&srv.tool("ls", json!({"volume": img, "path": "/Photos"})).1).contains("b.txt"));
}

#[test]
fn batch_runs_from_a_temp_file_that_is_removed_and_undo_reverses_it() {
    let s = Scratch::new("batch");
    let img = make_image(&s, "vol.img");
    let mut srv = Server::start(&s);
    let lines = "# a comment\nmkdir /A\nmkdir \"/A/B C\"\n";

    let (err, text) = srv.tool("batch", json!({"volume": img, "lines": lines}));
    assert!(!err, "{text}");
    assert!(!names_in_ls(&srv.tool("ls", json!({"volume": img, "path": "/"})).1).contains("\"A\""), "a batch defaults to a dry run");

    let (err, text) = srv.tool("batch", json!({"volume": img, "lines": lines, "dry_run": false}));
    assert!(!err, "{text}");
    assert!(names_in_ls(&srv.tool("ls", json!({"volume": img, "path": "/A"})).1).contains("B C"));
    assert!(names_in_ls(&srv.tool("ls", json!({"volume": img, "path": "/"})).1).contains("\"A\""));

    // A bad line refuses the whole batch: isError with the line number.
    let (err, text) = srv.tool("batch", json!({"volume": img, "lines": "mkdir /Z\nfrobnicate /x\n", "dry_run": false}));
    assert!(err, "{text}");
    assert!(!names_in_ls(&srv.tool("ls", json!({"volume": img, "path": "/"})).1).contains("\"Z\""));

    let left: Vec<_> = fs::read_dir(s.path("tmp")).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(left.is_empty(), "batch temp files were left behind: {left:?}");

    let (err, text) = srv.tool("undo", json!({"volume": img, "dry_run": false}));
    assert!(!err, "{text}");
    assert!(!names_in_ls(&srv.tool("ls", json!({"volume": img, "path": "/"})).1).contains("\"A\""));
}
