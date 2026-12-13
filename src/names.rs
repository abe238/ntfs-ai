//! Names Windows cannot use. A name made here that Windows can't open, rename
//! or delete is worse than a refusal, so every command and the Finder mount
//! that creates or renames something checks the new name with [`refusal`].
//!
//! Kept free of crate dependencies so tests/ux.rs can include it directly.

const RESERVED: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];

/// Why Windows can't use `name`, or `None` if it can.
pub fn problem(name: &str) -> Option<String> {
    if let Some(c) = name.chars().find(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')) {
        return Some(format!("it contains {c}"));
    }
    if name.chars().any(|c| (c as u32) < 32) {
        return Some("it contains a control character".into());
    }
    if name.ends_with('.') {
        return Some("it ends with a dot".into());
    }
    if name.ends_with(' ') {
        return Some("it ends with a space".into());
    }
    // Windows reserves the part before the first dot, in any case: "con.txt" is CON.
    let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
    let numbered = |p: &str| stem.strip_prefix(p).is_some_and(|n| n.len() == 1 && matches!(n.as_bytes()[0], b'1'..=b'9'));
    if RESERVED.contains(&stem.as_str()) || numbered("COM") || numbered("LPT") {
        return Some(format!("{stem} is a reserved name"));
    }
    None
}

/// The full refusal text for a new `name`, or `None` if it is fine.
pub fn refusal(name: &str) -> Option<String> {
    problem(name).map(|why| format!("\"{name}\" can't be used on Windows ({why}); pick another name"))
}

/// The last part of an NTFS path: the name a command creates.
pub fn last_component(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The argument of `cmd` (after the volume) that names something new, if the
/// argument count is right. Wrong counts are left for the command's own usage error.
pub fn new_name_arg<'a>(cmd: &str, rest: &'a [String]) -> Option<&'a str> {
    let arg = match (cmd, rest.len()) {
        ("put", 2) | ("mv", 2) | ("ln", 2) => &rest[1],
        ("mkdir", 1) => &rest[0],
        ("ln", 3) if rest[0] == "-s" => &rest[2],
        _ => return None,
    };
    Some(arg.as_str())
}

/// Refusal text for the new name `cmd` would create, if Windows can't use it.
pub fn check_command(cmd: &str, rest: &[String]) -> Option<String> {
    let name = last_component(new_name_arg(cmd, rest)?);
    if name.is_empty() { None } else { refusal(name) }
}
