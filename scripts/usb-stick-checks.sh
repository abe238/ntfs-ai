#!/bin/bash
# Repair, undo and a pulled stick, on a real spare USB stick. Erases nothing.
#
#   sudo scripts/usb-stick-checks.sh <stick name> <ntfs-ai>      (real USB stick)
#   scripts/usb-stick-checks.sh <volume name> <ntfs-ai>          (rehearsal on an attached disk image)
#
# Stages: list every file outside /win-cut with its checksum, finish a save Windows was cut
# off in (repair, skipped when there is none), a batch and its undo, then a stick pulled out
# while it is open for changes. Windows keeps an older log (LFS 1.x) on USB sticks, which the
# repair refuses. Whenever the stick needs Windows, and after the pull, the script waits: check
# it there (chkdsk /f), eject it there, and plug it back in.
# A stick that Windows ejected may have to be pulled out and plugged in by hand to show up again.
# Any failed check stops the script. Log: ~/ntfsw-trials/checks-<time>.log
set -euo pipefail

name="${1:?usage: usb-stick-checks.sh <stick name> <ntfs-ai>}"
cli="${2:?the ntfs-ai program to test}"
user_home=$(eval echo "~${SUDO_USER:-$USER}")
logdir="$user_home/ntfsw-trials"
mkdir -p "$logdir"
log="$logdir/checks-$(date +%Y%m%d-%H%M%S).log"
work=$(cd "$(mktemp -d)" && pwd -P)
mnt="$work/mnt"
pid=""
open_in_finder() { mount | grep -F " on $mnt " > /dev/null; }
cleanup() {
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
        diskutil unmount "$mnt" >/dev/null 2>&1 || true
        wait "$pid" 2>/dev/null || true
    fi
    open_in_finder || rm -rf "$work" # never through a mount that is still there
    [ -z "${SUDO_UID:-}" ] || chown -R "$SUDO_UID:${SUDO_GID:-0}" "$logdir"
}
trap 'rc=$?; cleanup; exit $rc' EXIT
exec > >(tee -a "$log") 2>&1
step() { echo; echo "== $(date +%H:%M:%S) $*"; }
fail() { echo "FAILED: $*"; exit 1; }
trap 'echo "FAILED: line $LINENO"' ERR

# The one removable USB partition with that name; never a backup drive. Without sudo, only a disk image.
bus=USB
[ "$(id -u)" = 0 ] || bus="Disk Image"
find_stick() {
    local d info n=0 found=""
    for d in $(diskutil list external | sed -nE 's/.*(disk[0-9]+s[0-9]+)$/\1/p'); do
        info=$(diskutil info "$d") || continue
        if grep -qE "Volume Name: +$name\$" <<< "$info" && grep -qE "Protocol: +$bus" <<< "$info" && grep -qE 'Removable Media: +Removable' <<< "$info"; then
            found="/dev/$d"; n=$((n + 1))
        fi
    done
    if [ "$n" = 1 ]; then echo "$found"; else return 1; fi
}
dev=$(find_stick) || fail "no single removable $bus stick named $name"
"$cli" --version
serial=$("$cli" info "$dev" | awk '/^serial/{print $2}')
[ -n "$serial" ] || fail "no serial"
echo "$name is $dev, serial $serial"
w=(--allow-device --expect-serial "$serial")

open_it() { # [--write]
    mkdir -p "$mnt"
    "$cli" "${w[@]}" mount "$@" "$dev" "$mnt" > "$work/mount.out" 2>&1 &
    pid=$!
    for _ in $(seq 60); do
        if open_in_finder; then return; fi
        kill -0 "$pid" 2>/dev/null || break
        sleep 0.5
    done
    cat "$work/mount.out"; fail "it did not open"
}
close_it() {
    diskutil unmount "$mnt" >/dev/null
    wait "$pid" || { cat "$work/mount.out"; fail "it did not close cleanly"; }
    pid=""
}
sums() { # <out>: every file outside the folder Windows was writing to, and this test's own
    open_it
    (cd "$mnt" && find . \( -path ./win-cut -o -path './System Volume Information' -o -path './$RECYCLE.BIN' -o -path ./checks-pull \) -prune -o -type f -print0 | sort -z | xargs -0 shasum -a 256) > "$1"
    close_it
    # The sample disk image shows no files at all until its save is finished.
    [ -s "$1" ] || [ "$bus $1" = "Disk Image $work/before.txt" ] || fail "no files listed"
    echo "$(wc -l < "$1" | tr -d ' ') files read"
}
same() { diff "$work/before.txt" "$1" || fail "files differ after $2"; echo "same: every file is unchanged after $2"; }
clean() {
    "$cli" check "$dev" > "$work/check.txt" 2>&1 || { cat "$work/check.txt"; fail "check after $1"; }
    grep 'problems found: 0' "$work/check.txt" || { cat "$work/check.txt"; fail "problems after $1"; }
}
tree() { "$cli" find "$dev" / | cut -f1,2 | sort; }
# The code of the refusal, or nothing when the volume may be written to. Writes nothing itself.
refusal() {
    local out
    if out=$("$cli" --json "${w[@]}" --dry-run mkdir "$dev" /checks-probe 2>/dev/null); then return; fi
    sed -nE 's/.*"code":"([a-z_]+)".*/\1/p' <<< "$out" | head -1
}

# Wait until the stick has been away and is back.
replugged() {
    local t0; t0=$(date +%s)
    while [ -e "${dev%s*}" ]; do [ $(($(date +%s) - t0)) -lt 1200 ] || fail "the stick was not taken to Windows"; sleep 0.2; done
    until dev=$(find_stick); do [ $(($(date +%s) - t0)) -lt 1800 ] || fail "the stick did not come back"; sleep 2; done
    sleep 5
    [ "$("$cli" info "$dev" | awk '/^serial/{print $2}')" = "$serial" ] || fail "another stick"
}
visits=0
windows_first() {
    local r
    while r=$(refusal); [ -n "$r" ]; do
        visits=$((visits + 1)); [ "$visits" -le 6 ] || fail "Windows does not get it clean: $r"
        echo "NEEDS WINDOWS ($visits): $r. Check it there (chkdsk /f), eject it, plug it back in (20 minutes)"
        replugged
        echo "back as $dev"
    done
}

step "every file before the tests"
sums "$work/before.txt"
cp "$work/before.txt" "$log.sums"

step "repair: finish the save Windows was cut off in"
r=$(refusal); echo "before the repair, writing is refused: ${r:-no}"
if [ -z "$r" ]; then
    echo "skipped: no unfinished save"
elif [ "$r" = journal_pending ] && "$cli" "${w[@]}" replay-log "$dev" --undo "$logdir/replay-$serial-$(date +%s).undo"; then
    r=$(refusal); [ -z "$r" ] || fail "writing is still refused after the repair: $r"
else
    echo "refused: this one is for Windows"
    windows_first
fi
clean "the repair"
sums "$work/repaired.txt"
[ -s "$work/before.txt" ] || cp "$work/repaired.txt" "$work/before.txt"
same "$work/repaired.txt" "the repair"

step "undo: a batch of 62 changes, taken back"
tree > "$work/tree0.txt"
{
    echo "mkdir /checks-undo"; echo "mkdir /checks-undo/moved"
    for i in $(seq 30); do echo "file $i" > "$work/u$i.txt"; echo "put \"$work/u$i.txt\" /checks-undo/u$i.txt"; done
    for i in $(seq 30); do echo "mv /checks-undo/u$i.txt /checks-undo/moved/n$i.txt"; done
} > "$work/batch.txt"
"$cli" "${w[@]}" batch "$dev" "$work/batch.txt" > "$work/batch.out" || { tail "$work/batch.out"; fail "batch"; }
n=$(tree | grep -c '^/checks-undo/moved/n' || true)
[ "$n" = 30 ] || fail "the batch made $n files, not 30"
"$cli" "${w[@]}" undo "$dev" > "$work/undo.out" || { tail "$work/undo.out"; fail "undo"; }
tree | diff "$work/tree0.txt" - || fail "undo did not bring the folders back"
clean "undo"
sums "$work/undone.txt"; same "$work/undone.txt" "undo"

step "pulled out while open for changes"
open_it --write
mkdir -p "$mnt/checks-pull"
head -c 20971520 /dev/urandom > "$work/saved.bin"
cp "$work/saved.bin" "$mnt/checks-pull/saved.bin"
sync; sleep 5
echo "PULL THE STICK OUT NOW (waiting 3 minutes)"
t0=$(date +%s)
while [ -e "${dev%s*}" ]; do [ $(($(date +%s) - t0)) -lt 180 ] || fail "the stick was not pulled out"; sleep 0.1; done
t0=$(date +%s)
while open_in_finder; do [ $(($(date +%s) - t0)) -lt 60 ] || fail "still in Finder a minute after the pull"; sleep 0.2; done
for _ in $(seq 100); do kill -0 "$pid" 2>/dev/null || break; sleep 0.2; done
if kill -0 "$pid" 2>/dev/null; then fail "ntfs-ai still runs after the pull"; fi
if wait "$pid"; then fail "a pulled stick counted as closed cleanly"; fi
pid=""
echo "let go $(($(date +%s) - t0)) s after the pull; it said:"
cat "$work/mount.out"
if grep -q "safe to unplug" "$work/mount.out"; then fail "it called a pulled stick safe"; fi

step "back from the pull"
t0=$(date +%s)
until dev=$(find_stick); do [ $(($(date +%s) - t0)) -lt 1200 ] || fail "the stick did not come back"; sleep 2; done
sleep 5
windows_first
clean "the pull"
sums "$work/after.txt"; same "$work/after.txt" "the pull"
"$cli" get "$dev" /checks-pull/saved.bin "$work/back.bin" > /dev/null
cmp "$work/saved.bin" "$work/back.bin" || fail "the file saved before the pull is damaged"
echo "same: the file saved 5 seconds before the pull is whole"

step "ALL STAGES PASSED"
echo "log: $log"
