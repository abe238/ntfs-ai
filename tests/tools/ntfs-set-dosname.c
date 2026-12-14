/* SPDX-License-Identifier: GPL-2.0-or-later (links libntfs-3g; see COPYING in this folder)
 * Test helper: give a file or folder on an NTFS image a DOS 8.3 short name,
 * as Windows does for long names when 8.3 names are on. mkntfs and ntfs-ai
 * never make them, and the tests need volumes that look Windows-made.
 * Built against libntfs-3g by scripts/build-ntfsprogs.sh; not part of ntfs-ai.
 *
 * usage: ntfs-set-dosname <image> </path/to/item> <SHORTNAME>
 */
#include "config.h"
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "volume.h"
#include "inode.h"
#include "dir.h"

int main(int argc, char **argv)
{
	ntfs_volume *vol;
	ntfs_inode *ni, *dir_ni;
	char *parent, *slash;
	int res;

	if (argc != 4 || argv[2][0] != '/') {
		fprintf(stderr, "usage: %s <image> </path> <SHORTNAME>\n", argv[0]);
		return 2;
	}
	ntfs_set_char_encoding("utf8");
	vol = ntfs_mount(argv[1], NTFS_MNT_EXCLUSIVE);
	if (!vol) {
		perror("mount");
		return 1;
	}
	parent = strdup(argv[2]);
	slash = strrchr(parent, '/');
	if (slash == parent)
		parent[1] = 0;
	else
		*slash = 0;
	ni = ntfs_pathname_to_inode(vol, NULL, argv[2]);
	dir_ni = ni ? ntfs_pathname_to_inode(vol, NULL, parent) : NULL;
	if (!ni || !dir_ni) {
		perror(argv[2]);
		if (ni)
			ntfs_inode_close(ni);
		ntfs_umount(vol, FALSE);
		return 1;
	}
	/* closes both inodes */
	res = ntfs_set_ntfs_dos_name(ni, dir_ni, argv[3], strlen(argv[3]), 0);
	if (res)
		perror("set dos name");
	if (ntfs_umount(vol, FALSE)) {
		perror("umount");
		return 1;
	}
	free(parent);
	return res ? 1 : 0;
}
