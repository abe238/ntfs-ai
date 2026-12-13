//! Bindings to csrc/shim.c. Every function returns 0 (or a count) on success
//! and a negative errno on failure.

use std::ffi::{c_char, c_int, c_void};

#[repr(C)]
pub struct Volume {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Default, Debug, Clone, Copy)]
pub struct Stat {
    pub is_dir: c_int,
    pub size: u64,
    pub mft_no: u64,
    pub mtime: i64,
}

pub type EntryCb =
    extern "C" fn(ctx: *mut c_void, name: *const c_char, is_dir: c_int, mft_no: u64) -> c_int;

/// nw_open returns -(NW_REFUSED_BASE + flags) when nw_preflight blocks a write.
pub const NW_REFUSED_BASE: c_int = 1000;
pub const NW_DIRTY: c_int = 1;
pub const NW_HIBERNATED: c_int = 2;
pub const NW_JOURNAL: c_int = 4;
pub const NW_WIN_CACHE: c_int = 8;

extern "C" {
    pub fn nw_init(verbose: c_int);
    pub fn nw_preflight(device: *const c_char) -> c_int;
    pub fn nw_open(device: *const c_char, readonly: c_int, err: *mut c_int) -> *mut Volume;
    pub fn nw_label(vol: *mut Volume) -> *const c_char;
    pub fn nw_close(vol: *mut Volume) -> c_int;
    pub fn nw_stat(vol: *mut Volume, path: *const c_char, st: *mut Stat) -> c_int;
    pub fn nw_list(vol: *mut Volume, path: *const c_char, cb: EntryCb, ctx: *mut c_void) -> c_int;
    pub fn nw_get(vol: *mut Volume, path: *const c_char, out_fd: c_int) -> c_int;
    pub fn nw_put(vol: *mut Volume, in_fd: c_int, size: i64, mtime: i64, path: *const c_char) -> c_int;
    pub fn nw_mkdir(vol: *mut Volume, path: *const c_char) -> c_int;
    pub fn nw_rm(vol: *mut Volume, path: *const c_char) -> c_int;
    pub fn nw_set_dos_name(vol: *mut Volume, path: *const c_char, dos: *const c_char) -> c_int;
    pub fn nw_rename(vol: *mut Volume, old: *const c_char, new: *const c_char) -> c_int;
    pub fn nw_free_clusters(vol: *mut Volume, free: *mut i64, total: *mut i64) -> c_int;
}
