//! `ntfs-ai demo [path]`: make a small sample NTFS image to try the commands on.

use crate::invoker::as_invoker;
use crate::BoxResult;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const SIZE: u64 = 64 << 20;

/// Folders, in the order they are made.
const DIRS: &[&str] = &["/Photos", "/Photos/2009", "/Photos/2024", "/Documents", "/Mamá's recipes"];

/// (path on the volume, text).
const FILES: &[(&str, &str)] = &[
    ("/Photos/2009/README.txt", "Summer 2009. The old camera's photos go here.\n"),
    ("/Photos/2024/README.txt", "Photos from this year.\n"),
    ("/Documents/notes.txt", "Hello from ntfs-ai. This file lives on an NTFS volume.\n"),
    ("/Mamá's recipes/flan.txt", "Flan: 5 eggs, 1 can of milk, sugar. Bake in a water bath.\n"),
];

/// `p` as one shell word.
fn shell_word(p: &str) -> String {
    if !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || "_./-".contains(c)) {
        p.to_string()
    } else {
        format!("'{}'", p.replace('\'', "'\\''"))
    }
}

/// Run this same binary on the image, so every file goes in through the normal write path.
fn ntfs_ai(args: &[&str]) -> BoxResult<()> {
    let out = Command::new(std::env::current_exe()?).args(args).stdin(Stdio::null()).output()?;
    if !out.status.success() {
        return Err(format!("ntfs-ai {}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim()).into());
    }
    Ok(())
}

fn fill(img: &str) -> BoxResult<()> {
    for d in DIRS {
        ntfs_ai(&["mkdir", img, d])?;
    }
    let src = std::env::temp_dir().join(format!("ntfs-ai-demo-{}.txt", std::process::id()));
    FILES.iter().try_for_each(|(path, text)| {
        // A new file each time: under sudo, a link planted at this name must not be followed.
        as_invoker(&src, || std::fs::File::create_new(&src))??.write_all(text.as_bytes())?;
        let put = ntfs_ai(&["put", img, &src.to_string_lossy(), path]);
        let _ = as_invoker(&src, || std::fs::remove_file(&src));
        put
    })
}

pub fn run(args: &[String], dry_run: bool) -> BoxResult<()> {
    if let Some(o) = args.iter().find(|a| a.starts_with('-')) {
        return Err(format!("unknown option {o}; see --help").into());
    }
    let path = match args {
        [] => "./ntfs-ai-demo.img",
        [p] => p.as_str(),
        _ => return Err("usage: ntfs-ai demo [path]; see --help".into()),
    };
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(format!("{path} already exists; pick another path or delete it first").into());
    }
    if dry_run {
        out!("would create {path}: a {} MB NTFS image labeled DEMO with a few folders and text files", SIZE >> 20);
        return Ok(());
    }
    let img = Path::new(path);
    as_invoker(img, || std::fs::OpenOptions::new().write(true).create_new(true).open(img))??.set_len(SIZE)?;
    let built = crate::extras_write::format(path, &["--label".into(), "DEMO".into()], false, false, None).and_then(|_| fill(path));
    if let Err(e) = built {
        let _ = as_invoker(img, || std::fs::remove_file(img)); // no half-built demo left behind
        return Err(format!("could not build the demo: {e}").into());
    }
    let full = Path::new(path).canonicalize()?.to_string_lossy().into_owned();
    let img = shell_word(&full);
    out!("created {full}: {} MB (sparse), label DEMO, with Photos, Documents and Mamá's recipes", SIZE >> 20);
    out!("Try these:");
    out!("  ntfs-ai info {img}");
    out!("  ntfs-ai ls {img} / -l");
    out!("  ntfs-ai get {img} /Documents/notes.txt ./notes.txt");
    out!("  ntfs-ai put {img} ./some-file.txt /Documents/some-file.txt");
    out!("  ntfs-ai mount --write {img}");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn root_makes_and_removes_the_image_as_the_user() {
        let root = crate::invoker::sys::PretendRoot::new("demo");
        let img = root.0.join("demo.img").to_string_lossy().into_owned();
        // The image is made, then cannot be opened in the closed home folder: a build that fails.
        let e = super::run(&[img.clone()], false).unwrap_err().to_string();
        assert!(e.starts_with("could not build the demo: "), "{e}");
        assert!(!root.open(|| std::path::Path::new(&img).exists()), "the half-built image is left");
    }
}
