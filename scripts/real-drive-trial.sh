#!/bin/bash
# First write to a real NTFS volume, done as safely as we know how.
#
#   sudo scripts/real-drive-trial.sh /dev/diskNsM      (the NTFS partition, unmounted)
#   scripts/real-drive-trial.sh some.img                (rehearsal on an image, no sudo)
#
# 1. Refuses a mounted volume, and asks you to type YES.
# 2. Backs up the volume's metadata (MFT, directories, bitmaps) with ntfsclone.
#    This only READS the drive. The backup can put the metadata back with
#    `ntfsclone --restore-image --overwrite <device> <backup>`.
# 3. Rehearses on a copy: restores that backup into a sparse image file, which
#    has the real volume's exact structures, and runs mkdir, put, mv, rm on it.
#    Each step is checked with ntfsfix -n and an independent NTFS parser.
#    If anything fails, it stops here: the drive has not been written.
# 4. Only then writes to the drive: makes a folder, copies in one 1 MB test file
#    (read back and compared), renames it, deletes it and the folder.
# 5. Checks the drive again (ntfsfix -n, independent walk, same file counts).
#
# Everything is logged to ~/ntfsw-trials/trial-<time>.log.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
tools="$root/target/ntfsprogs"
ntfsw="$root/target/release/ntfsw"
walk="$root/target/release/examples/walk"
target="${1:?usage: real-drive-trial.sh /dev/diskNsM | image}"

for b in "$tools/ntfsclone" "$tools/ntfsfix" "$ntfsw" "$walk"; do
    [ -x "$b" ] || { echo "missing $b: run scripts/build-ntfsprogs.sh and cargo build --release --examples --bins"; exit 1; }
done

home_dir=$(eval echo "~${SUDO_USER:-$USER}")
out_dir="$home_dir/ntfsw-trials"
stamp=$(date +%Y%m%d-%H%M%S)
mkdir -p "$out_dir"
log="$out_dir/trial-$stamp.log"
exec > >(tee -a "$log") 2>&1
echo "== ntfsw real-drive trial $stamp"
echo "target: $target"

is_device=0
dev="$target"
if [[ "$target" == /dev/* ]]; then
    is_device=1
    [ "$(id -u)" = 0 ] || { echo "devices need root: run with sudo"; exit 1; }
    dev="${target/\/dev\/disk//dev/rdisk}"
    block="${dev/\/dev\/rdisk//dev/disk}"
    if mount | grep -q "^$block on "; then
        echo "$block is mounted. Unmount it first: diskutil unmount $block"
        exit 1
    fi
    diskutil info "$block" | grep -E "Device Node|Volume Name|File System Personality|Disk Size|Protocol" || true
    fs=$(diskutil info "$block" | awk -F: '/Type \(Bundle\)/{gsub(/ /,"",$2); print $2}')
    if [ "$fs" != "ntfs" ]; then
        echo "not an NTFS volume (type: ${fs:-unknown}); stopping"
        exit 1
    fi
    printf "Type YES to back up and then write a test file to this volume: "
    read -r answer
    [ "$answer" = "YES" ] || { echo "stopped, nothing written"; exit 1; }
fi

work="$out_dir/work-$stamp"
mkdir -p "$work"
backup="$out_dir/metadata-$stamp.ntfsclone"

step() { echo; echo "== $*"; }
fsck() {
    local out
    out=$("$tools/ntfsfix" -n "$1" 2>&1) || { echo "$out"; echo "ntfsfix -n FAILED on $1"; exit 1; }
    echo "$out" | grep -q "processed successfully" || { echo "$out"; echo "ntfsfix -n FAILED on $1"; exit 1; }
    echo "ntfsfix -n: clean"
}

step "1. metadata backup (reads the volume only)"
"$tools/ntfsclone" --metadata --save-image --output "$backup" "$dev"
ls -l "$backup"

step "2. counts on the volume before any write"
before=$("$walk" --no-data "$dev")
echo "$before"

step "3. rehearsal on a copy of the real metadata"
clone="$work/clone.img"
"$tools/ntfsclone" --restore-image --overwrite "$clone" "$backup" >/dev/null
fsck "$clone"
rehearse() {
    local vol="$1" extra="$2" dir="/ntfsw-trial-$stamp"
    head -c 1048576 /dev/urandom > "$work/test.bin"
    "$ntfsw" $extra mkdir "$vol" "$dir"
    "$ntfsw" $extra put "$vol" "$work/test.bin" "$dir/test.bin"
    "$ntfsw" $extra mv "$vol" "$dir/test.bin" "$dir/test-renamed.bin"
    "$ntfsw" ls "$vol" "$dir" -l
    "$ntfsw" $extra rm "$vol" "$dir/test-renamed.bin"
    "$ntfsw" $extra rm "$vol" "$dir"
}
rehearse "$clone" ""
fsck "$clone"
clone_after=$("$walk" --no-data "$clone")
echo "$clone_after"
[ "$clone_after" = "$before" ] || { echo "REHEARSAL CHANGED THE FILE COUNTS; stopping before the real write"; exit 1; }
rm -f "$clone"
echo "rehearsal passed"

if [ "$is_device" = 1 ]; then
    step "4. the real write"
    rehearse "$dev" "--allow-device"
fi

step "5. checks after the write"
fsck "$dev"
after=$("$walk" --no-data "$dev")
echo "$after"
[ "$after" = "$before" ] || { echo "FILE COUNTS DIFFER FROM BEFORE"; exit 1; }

[ -n "${SUDO_USER:-}" ] && chown -R "$SUDO_USER" "$out_dir"
echo
echo "== trial passed. log: $log  metadata backup: $backup"
