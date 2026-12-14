#!/bin/bash
# Finish a Windows journal ($LogFile) left unfinished on a real NTFS volume,
# then run the write trial on it.
#
#   diskutil unmount /dev/diskNsM
#   sudo target/release/ntfs-ai info /dev/diskNsM          (shows the label and NTFS serial)
#   sudo scripts/replay-log-trial.sh /dev/diskNsM <serial>
#   scripts/replay-log-trial.sh some.img                  (rehearsal on an image, no sudo)
#
# Windows leaves work in the journal when it is cut off or a drive is pulled
# without ejecting. It replays the journal the next time it mounts the volume;
# `ntfs-ai replay-log` does the same replay. Use this only on a volume whose
# Windows shut down fully: if a Windows PC is asleep or hibernated with this
# volume attached, it would not expect the change.
#
# 1. Read-only: the identity and safety checks, `ntfs-ai check`, and a dry run
#    of the replay that lists how much it would write. Any problem stops the
#    script here with nothing written; the serial you gave is the go-ahead.
# 2. Extra backup, reading only: a volume with under 4 GB in use gets a full
#    ntfsclone image when ntfsclone can read it mid-journal (a rehearsal on an
#    image file copies the file).
# 3. Replays the journal. replay-log first saves every byte it will overwrite
#    to an undo file (`ntfs-ai undo-replay` puts the volume back exactly), and
#    afterwards verifies the volume holds what it planned. Then checks the
#    volume: `ntfs-ai check`, ntfsfix -n, ntfsresize --info, and the file counts.
# 4. Runs scripts/real-drive-trial.sh on the volume (it asks nothing more).
#
# Logged to ~/ntfs-ai-trials/replay-<time>.log.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
tools="$root/target/ntfsprogs"
ntfs-ai="$root/target/release/ntfs-ai"
walk="$root/target/release/examples/walk"
target="${1:?usage: replay-log-trial.sh /dev/diskNsM <serial> | image}"
serial="${2:-}"

for b in "$tools/ntfsclone" "$tools/ntfsfix" "$tools/ntfsresize" "$ntfs-ai" "$walk"; do
    [ -x "$b" ] || { echo "missing $b: run scripts/build-ntfsprogs.sh and cargo build --release --bins --examples"; exit 1; }
done

home_dir=$(eval echo "~${SUDO_USER:-$USER}")
out_dir="${NTFSW_TRIALS_DIR:-$home_dir/ntfs-ai-trials}"
stamp=$(date +%Y%m%d-%H%M%S)
mkdir -p "$out_dir"
# under sudo, hand the logs and backups back to the user however the script ends
[ -n "${SUDO_USER:-}" ] && trap 'chown -R "$SUDO_USER" "$out_dir"' EXIT
log="$out_dir/replay-$stamp.log"
exec > >(tee -a "$log") 2>&1
echo "== ntfs-ai journal replay $stamp"
echo "target: $target"
step() { echo; echo "== $*"; }
. "$(dirname "$0")/disk-room.sh"

dev="$target"
dev_flags=()
is_device=0
if [[ "$target" == /dev/* ]]; then
    is_device=1
    dev="${target/\/dev\/rdisk//dev/disk}"
    [ -n "$serial" ] || { echo "give the NTFS serial from 'ntfs-ai info $dev' as the second argument"; exit 1; }
    dev_flags=(--allow-device --expect-serial "$serial")
fi

step "1. read-only checks"
"$ntfs-ai" info "$dev"
# the dry run applies the device guards (mount, protected list, serial) and
# plans the replay without writing
"$ntfs-ai" --dry-run replay-log "$dev"
if [ "$is_device" = 1 ]; then
    got=$("$ntfs-ai" info "$dev" | awk '/^serial/{print $2}')
    if [ "$(echo "$got" | tr a-z A-Z)" != "$(echo "$serial" | tr a-z A-Z)" ]; then
        echo "serial is $got, not $serial. Stopping, nothing written."
        exit 1
    fi
fi
if ! "$ntfs-ai" check "$dev"; then
    echo "the read-only check found problems; stopping, nothing written"
    # Keep the volume's metadata (read only) so the case can be tested. If
    # Windows chkdsk passes this volume, the check is wrong: move the file
    # into $out_dir/corpus and the test chkdsk_passed_corpus_checks_clean
    # holds the check to chkdsk's verdict from then on.
    mkdir -p "$out_dir/corpus-candidates"
    cand="$out_dir/corpus-candidates/${serial:-image}-$stamp.ntfsclone"
    if "$tools/ntfsclone" --metadata --save-image --output "$cand" "$dev" >/dev/null 2>&1; then
        echo "saved for the test corpus: $cand"
    else
        rm -f "$cand"
    fi
    exit 1
fi
before=$("$walk" --no-data "$dev" | head -1)
echo "$before"
[ "$is_device" = 1 ] && echo "all read-only checks passed on serial $serial; going ahead"

step "2. extra backup (reads the volume only; the replay saves its own undo file)"
size=$("$ntfs-ai" info "$dev" | awk '/^size/{print $2}')
free=$("$ntfs-ai" info "$dev" | awk '/^free/{print $2}')
used=$(( size - free ))
backup="none"
if [ "$is_device" = 0 ]; then
    backup="$out_dir/image-$stamp.img"
    # a copy can fill the image's holes, so count its full length
    disk_room "$out_dir" "$(wc -c < "$dev" | tr -d ' ')" "copying the image" || { echo "stopping; nothing written"; exit 1; }
    cp "$dev" "$backup"
elif [ "$used" -lt $(( 4 * 1024 * 1024 * 1024 )) ]; then
    if disk_room "$out_dir" "$used" "a full backup image"; then
        echo "$(( used / 1048576 )) MB in use: trying a full ntfsclone image of every used cluster"
        if "$tools/ntfsclone" --force --save-image --output "$out_dir/full-$stamp.ntfsclone" "$dev"; then
            backup="$out_dir/full-$stamp.ntfsclone"
        else
            rm -f "$out_dir/full-$stamp.ntfsclone"
            echo "ntfsclone could not read the volume mid-journal; going on with the undo file alone"
        fi
    else
        echo "skipping the full backup; going on with the undo file alone"
    fi
fi
echo "extra backup: $backup"

step "3. replay the journal"
undo="$out_dir/replay-$stamp.undo"
"$ntfs-ai" ${dev_flags[@]+"${dev_flags[@]}"} replay-log "$dev" --undo "$undo"
if [ -e "$undo" ]; then
    echo "to put the volume back as it was: sudo $ntfs-ai ${dev_flags[*]:-} undo-replay $dev $undo"
else
    undo="(none: the journal was already clean)"
fi
"$ntfs-ai" check "$dev" || { echo "CHECK FAILED AFTER THE REPLAY. Undo file: $undo"; exit 1; }
out=$("$tools/ntfsfix" -n "$dev" 2>&1) && echo "$out" | grep -q "processed successfully" \
    || { echo "$out"; echo "ntfsfix -n FAILED AFTER THE REPLAY. Undo file: $undo"; exit 1; }
out=$("$tools/ntfsresize" --info --no-progress-bar "$dev" 2>&1) && ! echo "$out" | grep -q "accounting failed" \
    || { echo "$out"; echo "cluster allocation check FAILED AFTER THE REPLAY. Undo file: $undo"; exit 1; }
after=$("$walk" --no-data "$dev" | head -1)
echo "$after"
echo "ntfsfix -n: clean; cluster allocation: consistent"
"$ntfs-ai" info "$dev" | grep '^writable'

step "4. write trial"
if [ "$is_device" = 1 ]; then
    "$root/scripts/real-drive-trial.sh" "$dev" "$serial"
else
    "$root/scripts/real-drive-trial.sh" "$dev"
fi
echo
echo "== replay and trial passed. log: $log  undo file: $undo  extra backup: $backup"
