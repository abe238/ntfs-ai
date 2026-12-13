/*
 * shim.c - a small, flat API over libntfs-3g for the Rust front end.
 *
 * Each function takes UTF-8 paths that start with '/', relative to the
 * volume root, and returns 0 (or a count) on success and -errno on failure.
 * The operations mirror what the ntfs-3g FUSE driver does for the same
 * system calls (src/ntfs-3g.c), minus the permission mapping, which this
 * tool does not use.
 *
 * Copyright (c) 2026 MacOS-NTFS-Writer contributors
 * Licensed under the GNU General Public License, version 2 or later.
 */

#include "config.h"

#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/stat.h>

#include "types.h"
#include "layout.h"
#include "volume.h"
#include "inode.h"
#include "dir.h"
#include "attrib.h"
#include "unistr.h"
#include "logging.h"
#include "misc.h"
#include "logfile.h"

#define NW_BUF (1 << 20)

/* nw_open returns -(NW_REFUSED_BASE + preflight flags) when it refuses to write. */
#define NW_REFUSED_BASE 1000

int nw_rm(ntfs_volume *vol, const char *path);

typedef struct {
	int is_dir;
	u64 size;
	u64 mft_no;
	s64 mtime;   /* NTFS time: 100 ns units since 1601 */
} nw_stat_t;

typedef int (*nw_entry_cb)(void *ctx, const char *name, int is_dir, u64 mft_no);

static int neg_errno(void)
{
	return errno ? -errno : -EIO;
}

void nw_init(int verbose)
{
	ntfs_set_char_encoding("utf8");
	ntfs_log_set_handler(ntfs_log_handler_stderr);
	if (verbose)
		ntfs_log_set_levels(NTFS_LOG_LEVEL_VERBOSE | NTFS_LOG_LEVEL_INFO);
}

/* Flags reported by nw_preflight(). Any of them blocks writing. */
#define NW_DIRTY        1   /* VOLUME_IS_DIRTY: Windows wants chkdsk */
#define NW_HIBERNATED   2   /* hiberfil.sys says Windows is hibernated */
#define NW_JOURNAL      4   /* $LogFile not clean */
#define NW_WIN_CACHE    8   /* $LogFile 2.0 restart page: Fast Startup or unplugged */

/* Same test as libntfs-3g's static ntfs_volume_check_logfile(). */
static int journal_state(ntfs_volume *vol)
{
	ntfs_inode *ni;
	ntfs_attr *na;
	RESTART_PAGE_HEADER *rp = NULL;
	int state = 0;

	ni = ntfs_inode_open(vol, FILE_LogFile);
	if (!ni)
		return NW_JOURNAL;
	na = ntfs_attr_open(ni, AT_DATA, AT_UNNAMED, 0);
	if (!na) {
		ntfs_inode_close(ni);
		return NW_JOURNAL;
	}
	if (!ntfs_check_logfile(na, &rp) || !ntfs_is_logfile_clean(na, rp))
		state |= NW_JOURNAL;
	if (rp && rp->major_ver == const_cpu_to_le16(2)
	    && rp->minor_ver == const_cpu_to_le16(0))
		state |= NW_WIN_CACHE;
	free(rp);
	ntfs_attr_close(na);
	ntfs_inode_close(ni);
	return state;
}

/*
 * Mount read-only and report what would block a write. Returns the flags
 * (0 = writable) or -errno if the volume cannot be read at all.
 */
int nw_preflight(const char *device)
{
	ntfs_volume *vol;
	int state = 0;

	errno = 0;
	vol = ntfs_mount(device, NTFS_MNT_RDONLY);
	if (!vol)
		return neg_errno();
	if (vol->flags & VOLUME_IS_DIRTY)
		state |= NW_DIRTY;
	errno = 0;
	if (ntfs_volume_check_hiberfile(vol, 0) < 0 && errno == EPERM)
		state |= NW_HIBERNATED;
	state |= journal_state(vol);
	ntfs_umount(vol, FALSE);
	return state;
}

/*
 * Open a volume. A read-write open first runs nw_preflight() on a read-only
 * mount, so a volume that must not be written is refused before libntfs-3g
 * opens it for writing. libntfs-3g's own read-write checks (unclean journal:
 * EOPNOTSUPP, hibernated: EPERM) stay in place behind it.
 */
ntfs_volume *nw_open(const char *device, int readonly, int *err)
{
	ntfs_volume *vol;
	unsigned long flags = NTFS_MNT_EXCLUSIVE;

	if (readonly) {
		flags |= NTFS_MNT_RDONLY;
	} else {
		int state = nw_preflight(device);
		if (state) {
			*err = state < 0 ? state : -(NW_REFUSED_BASE + state);
			return NULL;
		}
	}
	errno = 0;
	vol = ntfs_mount(device, flags);
	if (!vol) {
		*err = neg_errno();
		return NULL;
	}
	*err = 0;
	return vol;
}

/* The volume label (UTF-8), or "" if it has none. */
const char *nw_label(ntfs_volume *vol)
{
	return vol->vol_name ? vol->vol_name : "";
}

int nw_close(ntfs_volume *vol)
{
	errno = 0;
	if (ntfs_umount(vol, FALSE))
		return neg_errno();
	return 0;
}

static ntfs_inode *open_path(ntfs_volume *vol, const char *path)
{
	errno = 0;
	return ntfs_pathname_to_inode(vol, NULL, path);
}

int nw_stat(ntfs_volume *vol, const char *path, nw_stat_t *st)
{
	ntfs_inode *ni = open_path(vol, path);

	if (!ni)
		return neg_errno();
	st->is_dir = (ni->mrec->flags & MFT_RECORD_IS_DIRECTORY) != 0;
	st->size = st->is_dir ? 0 : (u64)ni->data_size;
	st->mft_no = ni->mft_no;
	st->mtime = sle64_to_cpu(ni->last_data_change_time);
	if (ntfs_inode_close(ni))
		return neg_errno();
	return 0;
}

struct list_ctx {
	nw_entry_cb cb;
	void *ctx;
	int stop;
};

static int list_filldir(void *dirent, const ntfschar *name, const int name_len,
		const int name_type, const s64 pos, const MFT_REF mref,
		const unsigned dt_type)
{
	struct list_ctx *lc = dirent;
	char *mb = NULL;
	int r;

	(void)pos;
	if (name_type == FILE_NAME_DOS)        /* 8.3 alias of a long name */
		return 0;
	if (MREF(mref) < FILE_first_user && MREF(mref) != FILE_root)
		return 0;                       /* NTFS metadata files */
	if (ntfs_ucstombs(name, name_len, &mb, 0) < 0)
		return -1;
	if (!strcmp(mb, ".") || !strcmp(mb, "..")) {
		free(mb);
		return 0;
	}
	r = lc->cb(lc->ctx, mb, dt_type == NTFS_DT_DIR, MREF(mref));
	free(mb);
	if (r) {
		lc->stop = 1;
		return -1;
	}
	return 0;
}

int nw_list(ntfs_volume *vol, const char *path, nw_entry_cb cb, void *ctx)
{
	ntfs_inode *ni = open_path(vol, path);
	struct list_ctx lc = { cb, ctx, 0 };
	s64 pos = 0;
	int res = 0;

	if (!ni)
		return neg_errno();
	if (!(ni->mrec->flags & MFT_RECORD_IS_DIRECTORY)) {
		ntfs_inode_close(ni);
		return -ENOTDIR;
	}
	errno = 0;
	if (ntfs_readdir(ni, &pos, &lc, list_filldir) && !lc.stop)
		res = neg_errno();
	if (ntfs_inode_close(ni) && !res)
		res = neg_errno();
	return res;
}

/* Copy a file's unnamed $DATA stream to an open file descriptor. */
int nw_get(ntfs_volume *vol, const char *path, int out_fd)
{
	ntfs_inode *ni = open_path(vol, path);
	ntfs_attr *na;
	char *buf;
	s64 off = 0;
	int res = 0;

	if (!ni)
		return neg_errno();
	if (ni->mrec->flags & MFT_RECORD_IS_DIRECTORY) {
		ntfs_inode_close(ni);
		return -EISDIR;
	}
	na = ntfs_attr_open(ni, AT_DATA, AT_UNNAMED, 0);
	if (!na) {
		res = neg_errno();
		ntfs_inode_close(ni);
		return res;
	}
	buf = malloc(NW_BUF);
	if (!buf) {
		res = -ENOMEM;
		goto out;
	}
	while (off < na->data_size) {
		s64 want = na->data_size - off;
		s64 br;
		char *p;

		if (want > NW_BUF)
			want = NW_BUF;
		errno = 0;
		br = ntfs_attr_pread(na, off, want, buf);
		if (br <= 0) {
			res = br < 0 ? neg_errno() : -EIO;
			break;
		}
		for (p = buf; p < buf + br; ) {
			ssize_t w = write(out_fd, p, buf + br - p);
			if (w < 0) {
				if (errno == EINTR)
					continue;
				res = neg_errno();
				goto out;
			}
			p += w;
		}
		off += br;
	}
out:
	free(buf);
	ntfs_attr_close(na);
	if (ntfs_inode_close(ni) && !res)
		res = neg_errno();
	return res;
}

/* Split "/a/b/name" into a writable parent path and a leaf name. */
static int split_path(const char *path, char **parent, char **leaf)
{
	char *dup, *slash;

	if (!path || path[0] != '/' || !path[1])
		return -EINVAL;
	dup = strdup(path);
	if (!dup)
		return -ENOMEM;
	slash = strrchr(dup, '/');
	if (!slash[1]) {                         /* trailing slash */
		free(dup);
		return -EINVAL;
	}
	*leaf = strdup(slash + 1);
	if (!*leaf) {
		free(dup);
		return -ENOMEM;
	}
	if (slash == dup)
		slash[1] = 0;                    /* parent is the root */
	else
		*slash = 0;
	*parent = dup;
	return 0;
}

static int exists(ntfs_volume *vol, const char *path)
{
	ntfs_inode *ni = open_path(vol, path);

	if (ni) {
		ntfs_inode_close(ni);
		return 1;
	}
	return 0;
}

/* Create a file or directory. Fails with EEXIST if the name exists. */
static int create_node(ntfs_volume *vol, const char *path, mode_t type,
		ntfs_inode **out, ntfs_inode **out_dir)
{
	char *parent = NULL, *leaf = NULL;
	ntfschar *uname = NULL;
	int ulen, res;
	ntfs_inode *dir_ni, *ni;

	res = split_path(path, &parent, &leaf);
	if (res)
		return res;
	if (exists(vol, path)) {
		res = -EEXIST;
		goto out;
	}
	ulen = ntfs_mbstoucs(leaf, &uname);
	if (ulen < 0) {
		res = neg_errno();
		goto out;
	}
	if (ntfs_forbidden_names(vol, uname, ulen, TRUE)) {
		res = -EINVAL;
		goto out;
	}
	dir_ni = open_path(vol, parent);
	if (!dir_ni) {
		res = neg_errno();
		goto out;
	}
	if (!(dir_ni->mrec->flags & MFT_RECORD_IS_DIRECTORY)) {
		ntfs_inode_close(dir_ni);
		res = -ENOTDIR;
		goto out;
	}
	if (dir_ni->mft_no == FILE_Extend
	    || (dir_ni->flags & FILE_ATTR_REPARSE_POINT)) {
		ntfs_inode_close(dir_ni);
		res = -EPERM;
		goto out;
	}
	errno = 0;
	ni = ntfs_create(dir_ni, const_cpu_to_le32(0), uname, ulen, type);
	if (!ni) {
		res = neg_errno();
		ntfs_inode_close(dir_ni);
		goto out;
	}
	ni->flags |= FILE_ATTR_ARCHIVE;
	NInoSetDirty(ni);
	*out = ni;
	*out_dir = dir_ni;
out:
	free(uname);
	free(parent);
	free(leaf);
	return res;
}

static int finish_create(ntfs_inode *ni, ntfs_inode *dir_ni)
{
	int res = 0;

	errno = 0;
	if (ntfs_inode_close_in_dir(ni, dir_ni))
		res = neg_errno();
	ntfs_inode_update_times(dir_ni, NTFS_UPDATE_MCTIME);
	if (ntfs_inode_close(dir_ni) && !res)
		res = neg_errno();
	return res;
}

int nw_mkdir(ntfs_volume *vol, const char *path)
{
	ntfs_inode *ni, *dir_ni;
	int res = create_node(vol, path, S_IFDIR, &ni, &dir_ni);

	if (res)
		return res;
	return finish_create(ni, dir_ni);
}

/*
 * Create a new file at path with the bytes read from in_fd (size bytes).
 * mtime, when nonzero, is a Unix time in seconds applied to the new file.
 * On a write failure the partial file is removed.
 */
int nw_put(ntfs_volume *vol, int in_fd, s64 size, s64 mtime, const char *path)
{
	ntfs_inode *ni, *dir_ni;
	ntfs_attr *na;
	char *buf = NULL;
	s64 off = 0;
	int res = create_node(vol, path, S_IFREG, &ni, &dir_ni);

	if (res)
		return res;
	na = ntfs_attr_open(ni, AT_DATA, AT_UNNAMED, 0);
	if (!na) {
		res = neg_errno();
		goto close;
	}
	errno = 0;
	if (size && ntfs_attr_truncate_solid(na, size)) {
		res = neg_errno();      /* usually ENOSPC */
		goto close_attr;
	}
	buf = malloc(NW_BUF);
	if (!buf) {
		res = -ENOMEM;
		goto close_attr;
	}
	while (off < size) {
		ssize_t br = read(in_fd, buf, NW_BUF);
		s64 bw;

		if (br < 0) {
			if (errno == EINTR)
				continue;
			res = neg_errno();
			break;
		}
		if (br == 0) {                  /* source shrank under us */
			res = -EIO;
			break;
		}
		if (off + br > size) {          /* source grew under us */
			res = -EIO;
			break;
		}
		errno = 0;
		bw = ntfs_attr_pwrite(na, off, br, buf);
		if (bw != br) {
			res = bw < 0 ? neg_errno() : -EIO;
			break;
		}
		off += bw;
	}
	free(buf);
close_attr:
	ntfs_attr_close(na);
close:
	if (!res && mtime) {
		ni->last_data_change_time = timespec2ntfs((struct timespec){ mtime, 0 });
		ni->last_mft_change_time = ni->last_data_change_time;
		NInoSetDirty(ni);
	}
	{
		int r = finish_create(ni, dir_ni);
		if (!res)
			res = r;
	}
	if (res)
		(void)nw_rm(vol, path);         /* do not leave a partial file */
	return res;
}

/* Remove a file, or an empty directory. */
int nw_rm(ntfs_volume *vol, const char *path)
{
	char *parent = NULL, *leaf = NULL;
	ntfschar *uname = NULL;
	ntfs_inode *ni = NULL, *dir_ni = NULL;
	int ulen, res;

	res = split_path(path, &parent, &leaf);
	if (res)
		return res;
	ni = open_path(vol, path);
	if (!ni) {
		res = neg_errno();
		goto out;
	}
	if (ni->mft_no < FILE_first_user) {
		res = -EPERM;                    /* never touch metadata files */
		goto out;
	}
	if (ni->mrec->flags & MFT_RECORD_IS_DIRECTORY) {
		errno = 0;
		if (ntfs_check_empty_dir(ni)) {
			res = neg_errno();       /* ENOTEMPTY */
			goto out;
		}
	}
	ulen = ntfs_mbstoucs(leaf, &uname);
	if (ulen < 0) {
		res = neg_errno();
		goto out;
	}
	dir_ni = open_path(vol, parent);
	if (!dir_ni) {
		res = neg_errno();
		goto out;
	}
	if (dir_ni->mft_no == FILE_Extend
	    || (dir_ni->flags & FILE_ATTR_REPARSE_POINT)) {
		res = -EPERM;
		goto out;
	}
	errno = 0;
	if (ntfs_delete(vol, path, ni, dir_ni, uname, ulen))
		res = neg_errno();
	ni = dir_ni = NULL;                      /* ntfs_delete closes both */
out:
	if (dir_ni && ntfs_inode_close(dir_ni) && !res)
		res = neg_errno();
	if (ni && ntfs_inode_close(ni) && !res)
		res = neg_errno();
	free(uname);
	free(parent);
	free(leaf);
	return res;
}

/* Add the name new_path for the object at old_path. */
static int link_path(ntfs_volume *vol, const char *old_path, const char *new_path)
{
	char *parent = NULL, *leaf = NULL;
	ntfschar *uname = NULL;
	ntfs_inode *ni = NULL, *dir_ni = NULL;
	int ulen, res;

	res = split_path(new_path, &parent, &leaf);
	if (res)
		return res;
	ni = open_path(vol, old_path);
	if (!ni) {
		res = neg_errno();
		goto out;
	}
	ulen = ntfs_mbstoucs(leaf, &uname);
	if (ulen < 0) {
		res = neg_errno();
		goto out;
	}
	if (ntfs_forbidden_names(vol, uname, ulen, TRUE)) {
		res = -EINVAL;
		goto out;
	}
	dir_ni = open_path(vol, parent);
	if (!dir_ni) {
		res = neg_errno();
		goto out;
	}
	if (!(dir_ni->mrec->flags & MFT_RECORD_IS_DIRECTORY)) {
		res = -ENOTDIR;
		goto out;
	}
	if (dir_ni->mft_no == FILE_Extend
	    || (dir_ni->flags & FILE_ATTR_REPARSE_POINT)) {
		res = -EPERM;
		goto out;
	}
	errno = 0;
	if (ntfs_link(ni, dir_ni, uname, ulen)) {
		res = neg_errno();
		goto out;
	}
	ntfs_inode_update_times(dir_ni, NTFS_UPDATE_MCTIME);
out:
	/* close dir_ni first so the new name is in its index (see ntfs-3g.c) */
	if (dir_ni && ntfs_inode_close(dir_ni) && !res)
		res = neg_errno();
	if (ni && ntfs_inode_close(ni) && !res)
		res = neg_errno();
	free(uname);
	free(parent);
	free(leaf);
	return res;
}

/* Unlink one name of an object, even a non-empty directory (rename only). */
static int unlink_name(ntfs_volume *vol, const char *path)
{
	char *parent = NULL, *leaf = NULL;
	ntfschar *uname = NULL;
	ntfs_inode *ni = NULL, *dir_ni = NULL;
	int ulen, res;

	res = split_path(path, &parent, &leaf);
	if (res)
		return res;
	ni = open_path(vol, path);
	dir_ni = ni ? open_path(vol, parent) : NULL;
	ulen = ntfs_mbstoucs(leaf, &uname);
	if (!ni || !dir_ni || ulen < 0) {
		res = neg_errno();
		goto out;
	}
	errno = 0;
	if (ntfs_delete(vol, path, ni, dir_ni, uname, ulen))
		res = neg_errno();
	ni = dir_ni = NULL;
out:
	if (dir_ni)
		ntfs_inode_close(dir_ni);
	if (ni)
		ntfs_inode_close(ni);
	free(uname);
	free(parent);
	free(leaf);
	return res;
}

/*
 * Rename or move. Refuses an existing destination, a metadata file, and a
 * directory moved into itself. Implemented as link + unlink, as ntfs-3g does;
 * if the unlink fails the new name is removed again.
 */
int nw_rename(ntfs_volume *vol, const char *old_path, const char *new_path)
{
	ntfs_inode *ni;
	size_t ol = strlen(old_path);
	int res;

	if (exists(vol, new_path))
		return -EEXIST;
	if (!strncmp(new_path, old_path, ol) && new_path[ol] == '/')
		return -EINVAL;
	ni = open_path(vol, old_path);
	if (!ni)
		return neg_errno();
	if (ni->mft_no < FILE_first_user) {
		ntfs_inode_close(ni);
		return -EPERM;
	}
	ntfs_inode_close(ni);
	res = link_path(vol, old_path, new_path);
	if (res)
		return res;
	res = unlink_name(vol, old_path);
	if (res)
		(void)unlink_name(vol, new_path);
	return res;
}

int nw_free_clusters(ntfs_volume *vol, s64 *free_bytes, s64 *total_bytes)
{
	errno = 0;
	if (ntfs_volume_get_free_space(vol))
		return neg_errno();
	*free_bytes = vol->free_clusters * (s64)vol->cluster_size;
	*total_bytes = vol->nr_clusters * (s64)vol->cluster_size;
	return 0;
}

/*
 * Give the object at path a DOS 8.3 short name, as Windows does for long
 * names when 8.3 names are on (common on older volumes). Used to build test
 * images that look like Windows-made ones.
 */
int nw_set_dos_name(ntfs_volume *vol, const char *path, const char *dos_name)
{
	char *parent = NULL, *leaf = NULL;
	ntfs_inode *ni, *dir_ni;
	int res = split_path(path, &parent, &leaf);

	if (res)
		return res;
	ni = open_path(vol, path);
	dir_ni = ni ? open_path(vol, parent) : NULL;
	if (!ni || !dir_ni) {
		res = neg_errno();
		if (ni)
			ntfs_inode_close(ni);
		goto out;
	}
	errno = 0;
	/* closes both inodes */
	if (ntfs_set_ntfs_dos_name(ni, dir_ni, dos_name, strlen(dos_name), 0))
		res = neg_errno();
out:
	free(parent);
	free(leaf);
	return res;
}
