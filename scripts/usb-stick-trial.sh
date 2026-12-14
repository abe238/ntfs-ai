#!/bin/bash
# End-to-end trial on a spare USB stick: ERASES it, formats it NTFS with ntfs-ai,
# then exercises every write path on the real hardware and checks the volume
# after each stage.
#
#   sudo scripts/usb-stick-trial.sh /dev/diskNsM     (real stick: erased!)
#   scripts/usb-stick-trial.sh some.img              (rehearsal on an image, no sudo)
#
# Stages: format, copy a 256 MB file in and back (compared), many small files,
# find, a batch of moves, undo, label/touch/attrib, Windows-name refusal, then a
# Finder mount with --write (copy in, read back, eject) and a final check.
# Any failed check stops the script. Log: ~/ntfsw-trials/usb-<time>.log
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
ntfs_ai="$root/target/release/ntfs-ai"
ntfsfix="$root/target/ntfsprogs/ntfsfix"
dev="${1:?usage: usb-stick-trial.sh /dev/diskNsM | image}"

user_home=$(eval echo "~${SUDO_USER:-$USER}")
logdir="$user_home/ntfsw-trials"
mkdir -p "$logdir"
log="$logdir/usb-$(date +%Y%m%d-%H%M%S).log"
work=$(mktemp -d)
mnt=""
mount_pid=""
cleanup() {
    if [ -n "$mount_pid" ] && kill -0 "$mount_pid" 2>/dev/null; then
        [ -n "$mnt" ] && diskutil unmount force "$mnt" >/dev/null 2>&1 || true
        wait "$mount_pid" 2>/dev/null || true
    fi
    rm -rf "$work"
    [ -n "${SUDO_UID:-}" ] && chown -R "$SUDO_UID:${SUDO_GID:-0}" "$logdir" 2>/dev/null || true
}
trap 'rc=$?; cleanup; exit $rc' EXIT
exec > >(tee -a "$log") 2>&1

step() { echo; echo "== $(date +%H:%M:%S) $*"; }
fail() { echo "FAILED: $*"; exit 1; }
check_clean() {
    "$ntfs_ai" check "$dev" > "$work/check.txt" 2>&1 || { cat "$work/check.txt"; fail "ntfs-ai check ($1)"; }
    grep -q 'problems found: 0' "$work/check.txt" || { cat "$work/check.txt"; fail "ntfs-ai check found problems ($1)"; }
    "$ntfsfix" -n "$dev" > "$work/fix.txt" 2>&1 || { cat "$work/fix.txt"; fail "ntfsfix -n ($1)"; }
    echo "clean: ntfs-ai check and ntfsfix -n ($1)"
}

flags=()
if [[ "$dev" == /dev/* ]]; then
    [ "$(id -u)" = 0 ] || fail "a real device needs sudo"
    info=$(diskutil info "$dev")
    echo "$info" | grep -qE 'Protocol: +USB' || fail "$dev is not a USB device"
    echo "$info" | grep -qE 'Removable Media: +Removable' || fail "$dev is not removable media"
    # Never a backup drive: Seagate drives, or anything holding a volume on the protected list.
    whole=$(echo "$info" | sed -nE 's/.*Part of Whole: +(disk[0-9]+).*/\1/p')
    diskutil info "/dev/${whole:-none}" | grep -qiE 'Media Name:.*(FreeAgent|Seagate|Backup|Ultra Slim)' && fail "$dev looks like a backup drive; refusing"
    owner_home=$(eval echo "~${SUDO_USER:-$USER}")
    while IFS= read -r line; do
        case "$line" in label:?*) name=$(printf '%s' "${line#label:}" | sed 's/#.*//; s/[[:space:]]*$//'); [ -n "$name" ] && diskutil list "$dev" | grep -qiF -- "$name" && fail "$dev holds the protected volume \"$name\"; refusing" ;; esac
    done < <(cat "$owner_home/.config/ntfs-ai/protected-volumes" "$owner_home/.config/ntfsw/protected-volumes" 2>/dev/null)
    size=$(echo "$info" | sed -nE 's/.*Disk Size:.*\(([0-9]+) Bytes\).*/\1/p')
    [ "${size:-0}" -lt 600000000000 ] || fail "$dev is larger than 600 GB; this script is for a spare stick"
    step "unmount $dev"
    diskutil unmount "$dev" || true
    step "format $dev (erases it)"
    "$ntfs_ai" format "$dev" --label NTFSTEST --allow-device --erase "$dev"
else
    [ -e "$dev" ] || { truncate -s 2G "$dev"; }
    step "format $dev (image)"
    "$ntfs_ai" format "$dev" --label NTFSTEST --force
fi

serial=$("$ntfs_ai" info "$dev" | awk '/^serial/{print $2}')
[ -n "$serial" ] || fail "no serial after format"
[[ "$dev" == /dev/* ]] && flags=(--allow-device --expect-serial "$serial")
echo "serial $serial"
check_clean "after format"

step "256 MB file: copy in (verified), read back, compare"
head -c 268435456 /dev/urandom > "$work/big.bin"
t0=$(date +%s)
"$ntfs_ai" ${flags[@]+"${flags[@]}"} mkdir "$dev" /Test
"$ntfs_ai" ${flags[@]+"${flags[@]}"} put "$dev" "$work/big.bin" /Test/big.bin
t1=$(date +%s)
"$ntfs_ai" get "$dev" /Test/big.bin "$work/back.bin"
t2=$(date +%s)
cmp "$work/big.bin" "$work/back.bin" || fail "read-back differs"
echo "write+verify $((t1 - t0)) s, read $((t2 - t1)) s for 256 MB"
check_clean "after big file"

step "200 small files in 10 folders by batch"
mkdir -p "$work/small"
batch="$work/b1.txt"
for y in $(seq 2015 2024); do echo "mkdir /Photos/$y"; done > "$work/b0.txt"
echo "mkdir /Photos" | cat - "$work/b0.txt" > "$batch"
for i in $(seq 1 200); do
    printf 'photo %d\n' "$i" > "$work/small/IMG_$i.JPG"
    echo "put \"$work/small/IMG_$i.JPG\" /IMG_$i.JPG" >> "$batch"
done
"$ntfs_ai" ${flags[@]+"${flags[@]}"} batch "$dev" "$batch" > "$work/b1.out" || { tail "$work/b1.out"; fail "batch of puts"; }
n=$("$ntfs_ai" find "$dev" / --ext jpg --type f | wc -l | tr -d ' ')
[ "$n" = 200 ] || fail "find saw $n JPGs, expected 200"
echo "find: 200 JPGs"
check_clean "after small files"

step "batch of 200 moves into year folders, then undo"
"$ntfs_ai" find "$dev" / --type f > "$work/before.txt"
: > "$work/b2.txt"
for i in $(seq 1 200); do echo "mv /IMG_$i.JPG /Photos/$((2015 + i % 10))/IMG_$i.JPG" >> "$work/b2.txt"; done
"$ntfs_ai" ${flags[@]+"${flags[@]}"} --dry-run batch "$dev" "$work/b2.txt" > /dev/null
t0=$(date +%s)
"$ntfs_ai" ${flags[@]+"${flags[@]}"} batch "$dev" "$work/b2.txt" > "$work/b2.out" || { tail "$work/b2.out"; fail "batch of moves"; }
echo "200 moves in $(( $(date +%s) - t0 )) s"
[ "$("$ntfs_ai" find "$dev" /Photos/2020 --type f | wc -l | tr -d ' ')" = 20 ] || fail "2020 folder should hold 20"
check_clean "after moves"
"$ntfs_ai" ${flags[@]+"${flags[@]}"} undo "$dev" > "$work/undo.out" || { tail "$work/undo.out"; fail "undo"; }
"$ntfs_ai" find "$dev" / --type f > "$work/after.txt"
diff <(cut -f1,2 "$work/before.txt") <(cut -f1,2 "$work/after.txt") || fail "undo did not restore the tree"
echo "undo restored all 200 files"
check_clean "after undo"

step "label, touch, attrib, and a refused Windows name"
"$ntfs_ai" ${flags[@]+"${flags[@]}"} label "$dev" "NTFS TEST"
"$ntfs_ai" ${flags[@]+"${flags[@]}"} touch "$dev" /IMG_1.JPG --mtime 1239544980
"$ntfs_ai" ls "$dev" / -l | grep -q "2009-04-12 14:03 IMG_1.JPG" || fail "touch date not shown by ls -l"
"$ntfs_ai" ${flags[@]+"${flags[@]}"} attrib "$dev" /IMG_2.JPG +h
if "$ntfs_ai" ${flags[@]+"${flags[@]}"} mkdir "$dev" "/bad:name" 2>/dev/null; then fail "a Windows-unsafe name was accepted"; fi
echo "label, touch, attrib ok; bad name refused"
check_clean "after metadata"

step "Finder mount with --write: copy in, read back, eject"
if [[ "$dev" == /dev/* ]]; then mnt="/Volumes/NTFSTEST-trial"; else mnt="$work/mnt"; fi
mkdir -p "$mnt"
"$ntfs_ai" ${flags[@]+"${flags[@]}"} mount --write "$dev" "$mnt" > "$work/mount.out" 2>&1 &
mount_pid=$!
for _ in $(seq 1 60); do mount | grep -q " on $(cd "$mnt" && pwd -P) " && break; sleep 0.5; done
mount | grep -q " on $(cd "$mnt" && pwd -P) " || { cat "$work/mount.out"; fail "mount did not appear"; }
head -c 52428800 /dev/urandom > "$work/m.bin"
cp "$work/m.bin" "$mnt/Test/from-finder.bin"
mkdir "$mnt/Folder from Finder"
echo hi > "$mnt/Folder from Finder/note.txt"
cmp "$work/m.bin" "$mnt/Test/from-finder.bin" || fail "read back through the mount differs"
diskutil unmount "$mnt" || umount "$mnt"
wait "$mount_pid" || { cat "$work/mount.out"; fail "mount exited with an error"; }
mount_pid=""
cat "$work/mount.out"
"$ntfs_ai" get "$dev" /Test/from-finder.bin "$work/m2.bin"
cmp "$work/m.bin" "$work/m2.bin" || fail "file copied through Finder differs on the drive"
if "$ntfs_ai" find "$dev" / --name '._*' | grep -q .; then fail "Mac ._ files reached the drive"; fi
echo "mount: 50 MB copy and folder ok, no ._ files on the drive"
check_clean "after Finder mount"

step "ALL STAGES PASSED"
echo "The stick is left formatted NTFS (label \"NTFS TEST\") with the test files on it."
echo "log: $log"
