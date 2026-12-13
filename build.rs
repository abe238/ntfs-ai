// Compiles libntfs-3g (vendored as a git submodule) and the small C shim into
// one static library. config.h was produced by ntfs-3g's own configure on
// macOS (arm64) with --disable-ntfs-3g --enable-ntfsprogs --disable-crypto.

const LIB_SOURCES: &[&str] = &[
    "acls.c", "attrib.c", "attrlist.c", "bitmap.c", "bootsect.c", "cache.c", "collate.c",
    "compat.c", "compress.c", "debug.c", "device.c", "dir.c", "ea.c", "efs.c", "index.c",
    "inode.c", "ioctl.c", "lcnalloc.c", "logfile.c", "logging.c", "mft.c", "misc.c", "mst.c",
    "object_id.c", "realpath.c", "reparse.c", "runlist.c", "security.c", "unistr.c",
    "volume.c", "xattrs.c", "unix_io.c",
];

fn main() {
    let lib_dir = std::path::Path::new("vendor/ntfs-3g/libntfs-3g");
    if !lib_dir.join("volume.c").exists() {
        panic!("vendor/ntfs-3g is missing: run `git submodule update --init`");
    }
    let mut b = cc::Build::new();
    b.define("HAVE_CONFIG_H", None)
        .include("csrc")
        .include("vendor/ntfs-3g/include/ntfs-3g")
        .warnings(false)
        .opt_level(2);
    for s in LIB_SOURCES {
        b.file(lib_dir.join(s));
    }
    b.file("csrc/shim.c");
    b.compile("ntfs3g_shim");
    println!("cargo:rustc-link-lib=framework=CoreFoundation");
    println!("cargo:rerun-if-changed=csrc");
    println!("cargo:rerun-if-changed=build.rs");
}
