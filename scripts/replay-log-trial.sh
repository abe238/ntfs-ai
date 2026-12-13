#!/bin/bash
# Finish a Windows journal ($LogFile) left unfinished on a real NTFS volume,
# then run the write trial on it.
#
#   diskutil unmount /dev/diskNsM
#   sudo target/release/ntfsw info /dev/diskNsM          (shows the label and NTFS serial)
#   sudo scripts/replay-log-trial.sh /dev/diskNsM <serial>
#   scripts/replay-log-trial.sh some.img                  (rehearsal on an image, no sudo)
#
# Windows leaves work in the journal when it is cut off or a drive is pulled
# without ejecting. It replays the journal the next time it mounts the volume;
# `ntfsw replay-log` does the same replay. Use this only on a volume whose
# Windows shut down fully: if a Windows PC is asleep or hibernated with this
# volume attached, it would not expect the change.
#
# 1. Read-only: the identity and safety checks, `ntfsw check`, and a dry run
#    of the replay that lists how much it would write. Then asks you to type YES.
# 2. Backup (reads the volume only). A volume with under 4 GB in use gets a
#    full ntfsclone image of every used cluster, which can restore it exactly.
#    A fuller volume gets a metadata-only record, which is not a rollback.
#    If ntfsclone cannot read the volume, the script stops before writing.
#    (A rehearsal on an image file copies the file.)
# 3. Replays the journal, then checks the volume: `ntfsw check`, ntfsfix -n,
#    ntfsresize --info, and the file counts.
# 4. Runs scripts/real-drive-trial.sh on the volume (it asks nothing more).
#
# Logged to ~/ntfsw-trials/replay-<time>.log.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
tools="$root/target/ntfsprogs"
ntfsw="$root/target/release/ntfsw"
walk="$root/target/release/examples/walk"
target="${1:?usage: replay-log-trial.sh /dev/diskNsM <serial> | image}"
serial="${2:-}"

for b in "$tools/ntfsclone" "$tools/ntfsfix" "$tools/ntfsresize" "$ntfsw" "$walk"; do
    [ -x "$b" ] || { echo "missing $b: run scripts/build-ntfsprogs.sh and cargo build --release --bins --examples"; exit 1; }
done

home_dir=$(eval echo "~${SUDO_USER:-$USER}")
out_dir="${NTFSW_TRIALS_DIR:-$home_dir/ntfsw-trials}"
stamp=$(date +%Y%m%d-%H%M%S)
mkdir -p "$out_dir"
# under sudo, hand the logs and backups back to the user however the script ends
[ -n "${SUDO_USER:-}" ] && trap 'chown -R "$SUDO_USER" "$out_dir"' EXIT
log="$out_dir/replay-$stamp.log"
exec > >(tee -a "$log") 2>&1
echo "== ntfsw journal replay $stamp"
echo "target: $target"
step() { echo; echo "== $*"; }

dev="$target"
dev_flags=()
is_device=0
if [[ "$target" == /dev/* ]]; then
    is_device=1
    dev="${target/\/dev\/rdisk//dev/disk}"
    [ -n "$serial" ] || { echo "give the NTFS serial from 'ntfsw info $dev' as the second argument"; exit 1; }
    dev_flags=(--allow-device --expect-serial "$serial")
fi

step "1. read-only checks"
"$ntfsw" info "$dev"
# the dry run applies the device guards (mount, protected list, serial) and
# plans the replay without writing
"$ntfsw" --dry-run replay-log "$dev"
if [ "$is_device" = 1 ]; then
    got=$("$ntfsw" info "$dev" | awk '/^serial/{print $2}')
    if [ "$(echo "$got" | tr a-z A-Z)" != "$(echo "$serial" | tr a-z A-Z)" ]; then
        echo "serial is $got, not $serial. Stopping, nothing written."
        exit 1
    fi
fi
"$ntfsw" check "$dev" || { echo "the read-only check found problems; stopping, nothing written"; exit 1; }
before=$("$walk" --no-data "$dev" | head -1)
echo "$before"
if [ "$is_device" = 1 ]; then
    printf "Type YES to back up, replay the journal on %s, and then run the write trial: " "$dev"
    read -r answer
    [ "$answer" = "YES" ] || { echo "stopped, nothing written"; exit 1; }
fi

step "2. backup (reads the volume only)"
size=$("$ntfsw" info "$dev" | awk '/^size/{print $2}')
free=$("$ntfsw" info "$dev" | awk '/^free/{print $2}')
used=$(( size - free ))
if [ "$is_device" = 0 ]; then
    backup="$out_dir/image-$stamp.img"
    cp "$dev" "$backup"
elif [ "$used" -lt $(( 4 * 1024 * 1024 * 1024 )) ]; then
    backup="$out_dir/full-$stamp.ntfsclone"
    echo "$(( used / 1048576 )) MB in use: saving a full image of every used cluster"
    "$tools/ntfsclone" --force --save-image --output "$backup" "$dev"
    echo "restore with: sudo $tools/ntfsclone --restore-image --overwrite $dev $backup"
else
    backup="$out_dir/metadata-$stamp.ntfsclone"
    echo "$(( used / 1073741824 )) GB in use: saving a metadata record (not a rollback)"
    "$tools/ntfsclone" --force --metadata --save-image --output "$backup" "$dev"
fi
ls -l "$backup"

step "3. replay the journal"
"$ntfsw" ${dev_flags[@]+"${dev_flags[@]}"} replay-log "$dev"
"$ntfsw" check "$dev" || { echo "CHECK FAILED AFTER THE REPLAY. Backup: $backup"; exit 1; }
out=$("$tools/ntfsfix" -n "$dev" 2>&1) && echo "$out" | grep -q "processed successfully" \
    || { echo "$out"; echo "ntfsfix -n FAILED AFTER THE REPLAY. Backup: $backup"; exit 1; }
out=$("$tools/ntfsresize" --info --no-progress-bar "$dev" 2>&1) && ! echo "$out" | grep -q "accounting failed" \
    || { echo "$out"; echo "cluster allocation check FAILED AFTER THE REPLAY. Backup: $backup"; exit 1; }
after=$("$walk" --no-data "$dev" | head -1)
echo "$after"
echo "ntfsfix -n: clean; cluster allocation: consistent"
"$ntfsw" info "$dev" | grep '^writable'

step "4. write trial"
if [ "$is_device" = 1 ]; then
    echo YES | "$root/scripts/real-drive-trial.sh" "$dev" "$serial"
else
    "$root/scripts/real-drive-trial.sh" "$dev"
fi
echo
echo "== replay and trial passed. log: $log  backup: $backup"
