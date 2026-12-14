#!/bin/bash
# First write to a real NTFS volume, done as safely as we know how.
#
#   diskutil unmount /dev/diskNsM
#   sudo target/release/ntfs-ai info /dev/diskNsM          (shows the label and NTFS serial)
#   sudo scripts/real-drive-trial.sh /dev/diskNsM <serial>
#   scripts/real-drive-trial.sh some.img                  (rehearsal on an image, no sudo)
#
# 1. Checks the volume read-only: refuses a mounted volume, a serial that does
#    not match the one given (disk numbers change when drives are replugged), a
#    volume on ~/.config/ntfs-ai/protected-volumes, and a volume Windows left
#    hibernated, dirty or with an unclean journal. Any problem stops the script
#    here with nothing written; the serial you gave is the go-ahead.
# 2. Saves the volume's metadata (MFT, directories, bitmaps) with ntfsclone.
#    This only READS the drive. It is the source for the rehearsal and a record
#    for diagnosis. It is NOT a rollback: ntfsclone leaves out small files'
#    contents and timestamps, so restoring it would damage those.
# 3. Rehearses on a copy: restores that metadata into a sparse image file, which
#    has the real volume's exact structures, and runs mkdir, put, mv and rm on
#    it, including renaming and deleting an existing file in the volume's
#    largest folder. Checks: ntfsfix -n, ntfsresize --info (cluster
#    allocation), and an independent NTFS parser. If anything fails, it stops:
#    the drive has not been written.
# 4. Only then writes to the drive: makes a folder, copies in one 1 MB test file
#    (read back and compared), renames it, deletes it and the folder. Existing
#    files on the drive are not touched.
# 5. Checks the drive again the same way, and that the file counts match.
# 6. Speed: copies in one 128 MB test file, timed (write plus read-back check),
#    deletes it, and checks the drive again. A refusal here is reported, not
#    fatal: nothing is written when a copy is refused.
#
# Everything is logged to ~/ntfs-ai-trials/trial-<time>.log.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
tools="$root/target/ntfsprogs"
ntfs-ai="$root/target/release/ntfs-ai"
walk="$root/target/release/examples/walk"
prep_clone="$root/target/release/examples/prep_clone"
target="${1:?usage: real-drive-trial.sh /dev/diskNsM <serial> | image}"
serial="${2:-}"

for b in "$tools/ntfsclone" "$tools/ntfsfix" "$tools/ntfsresize" "$ntfs-ai" "$walk" "$prep_clone"; do
    [ -x "$b" ] || { echo "missing $b: run scripts/build-ntfsprogs.sh and cargo build --release --bins --examples"; exit 1; }
done

home_dir=$(eval echo "~${SUDO_USER:-$USER}")
out_dir="${NTFSW_TRIALS_DIR:-$home_dir/ntfs-ai-trials}"
stamp=$(date +%Y%m%d-%H%M%S)
mkdir -p "$out_dir"
# under sudo, hand the logs and backups back to the user however the script ends
[ -n "${SUDO_USER:-}" ] && trap 'chown -R "$SUDO_USER" "$out_dir"' EXIT
log="$out_dir/trial-$stamp.log"
exec > >(tee -a "$log") 2>&1
echo "== ntfs-ai real-drive trial $stamp"
echo "target: $target"

step() { echo; echo "== $*"; }
. "$(dirname "$0")/disk-room.sh"
fsck() {
    local out
    out=$("$tools/ntfsfix" -n "$1" 2>&1) || { echo "$out"; echo "ntfsfix -n FAILED on $1"; exit 1; }
    echo "$out" | grep -q "processed successfully" || { echo "$out"; echo "ntfsfix -n FAILED on $1"; exit 1; }
    out=$("$tools/ntfsresize" --info --no-progress-bar "$1" 2>&1) || { echo "$out"; echo "cluster allocation check FAILED on $1"; exit 1; }
    if echo "$out" | grep -q "accounting failed"; then echo "$out"; echo "cluster allocation check FAILED on $1"; exit 1; fi
    echo "ntfsfix -n: clean; cluster allocation: consistent"
}
counts() { "$walk" --no-data "$1" | head -1; }

is_device=0
dev="$target"
dev_flags=()
if [[ "$target" == /dev/* ]]; then
    is_device=1
    dev="${target/\/dev\/rdisk//dev/disk}"   # ntfs-ai uses the buffered block node
    [ -n "$serial" ] || { echo "give the NTFS serial from 'ntfs-ai info $dev' as the second argument"; exit 1; }
    dev_flags=(--allow-device --expect-serial "$serial")
fi

step "1. read-only checks"
echo "engine: rust-fs-ntfs (pure Rust)"
"$ntfs-ai" info "$dev"
# a dry run applies every refusal a real write would: mount, protected list,
# Windows hibernation, dirty flag, journal
"$ntfs-ai" --dry-run mkdir "$dev" "/ntfs-ai-trial-$stamp"
if [ "$is_device" = 1 ]; then
    got=$("$ntfs-ai" info "$dev" | awk '/^serial/{print $2}')
    if [ "$(echo "$got" | tr a-z A-Z)" != "$(echo "$serial" | tr a-z A-Z)" ]; then
        echo "serial is $got, not $serial. Stopping, nothing written."
        exit 1
    fi
fi
fsck "$dev"
before=$(counts "$dev")
echo "$before"
[ "$is_device" = 1 ] && echo "all read-only checks passed on serial $serial; going ahead"

work="$out_dir/work-$stamp"
mkdir -p "$work"
backup="$out_dir/metadata-$stamp.ntfsclone"

step "2. metadata backup (reads the volume only)"
"$tools/ntfsclone" --metadata --save-image --output "$backup" "$dev"
ls -l "$backup"

new_files() {
    local vol="$1" dir="/ntfs-ai-trial-$stamp"
    shift
    head -c 1048576 /dev/urandom > "$work/test.bin"
    "$ntfs-ai" "$@" mkdir "$vol" "$dir"
    "$ntfs-ai" "$@" put "$vol" "$work/test.bin" "$dir/test.bin"
    "$ntfs-ai" "$@" mv "$vol" "$dir/test.bin" "$dir/test-renamed.bin"
    "$ntfs-ai" ls "$vol" "$dir" -l
    "$ntfs-ai" "$@" rm "$vol" "$dir/test-renamed.bin"
    "$ntfs-ai" "$@" rm "$vol" "$dir"
}

step "3. rehearsal on a copy of the real metadata"
clone="$work/clone.img"
guarded_restore "$clone" "$backup" || { echo "nothing written to the drive"; exit 1; }
# the metadata backup does not keep $LogFile's contents: empty it on the copy
"$prep_clone" "$clone"
fsck "$clone"
new_files "$clone"
fsck "$clone"
[ "$(counts "$clone")" = "$before" ] || { echo "REHEARSAL CHANGED THE FILE COUNTS; stopping before the real write"; exit 1; }
# existing structures: rename, rename back, and delete a file in the largest folder
info=$("$walk" --no-data --largest "$clone")
big_dir=$(echo "$info" | sed -n 's/^largest-dir: //p')
first=$(echo "$info" | sed -n 's/^largest-first-file: //p')
nfiles=$(echo "$info" | sed -n 's/^largest-count: //p')
echo "largest folder has $nfiles files"
if [ -n "$first" ]; then
    src="${big_dir%/}/$first"
    "$ntfs-ai" mv "$clone" "$src" "${big_dir%/}/ntfs-ai-renamed-$stamp"
    "$ntfs-ai" mv "$clone" "${big_dir%/}/ntfs-ai-renamed-$stamp" "$src"
    "$ntfs-ai" rm "$clone" "$src"
    fsck "$clone"
    want_files=$(( $(echo "$before" | awk '{print $5}') - 1 ))
    got_files=$(counts "$clone" | awk '{print $5}')
    [ "$got_files" = "$want_files" ] || { echo "REHEARSAL: expected $want_files files, found $got_files; stopping"; exit 1; }
fi
rm -f "$clone"
echo "rehearsal passed"

if [ "$is_device" = 1 ]; then
    step "4. the real write (one test file, created and deleted)"
    new_files "$dev" "${dev_flags[@]}"
fi

step "5. checks after the write"
fsck "$dev"
after=$(counts "$dev")
echo "$after"
[ "$after" = "$before" ] || { echo "FILE COUNTS DIFFER FROM BEFORE"; exit 1; }

if [ "$is_device" = 1 ]; then
    step "6. speed (one 128 MB test file, created and deleted)"
    head -c 134217728 /dev/urandom > "$work/speed.bin"
    t0=$(perl -MTime::HiRes=time -e 'printf "%.3f", time')
    if "$ntfs-ai" "${dev_flags[@]}" put "$dev" "$work/speed.bin" "/ntfs-ai-speed-$stamp.bin"; then
        t1=$(perl -MTime::HiRes=time -e 'printf "%.3f", time')
        "$ntfs-ai" "${dev_flags[@]}" rm "$dev" "/ntfs-ai-speed-$stamp.bin"
        echo "speed: 128 MB written and read back in $(echo "$t1 - $t0" | bc) s, $(echo "scale=1; 128 / ($t1 - $t0)" | bc) MB/s (write plus verify)"
        fsck "$dev"
        [ "$(counts "$dev")" = "$before" ] || { echo "FILE COUNTS DIFFER AFTER THE SPEED TEST"; exit 1; }
    else
        echo "speed test refused (nothing written); see the message above"
    fi
    rm -f "$work/speed.bin"
fi

rmdir "$work" 2>/dev/null || true
echo
echo "== trial passed. log: $log  metadata record: $backup"
