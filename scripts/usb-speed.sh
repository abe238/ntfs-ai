#!/bin/bash
# Where the time goes on a spare USB stick: ERASES it. Times 256 MB written and
# read three ways, so the stick's own limit, macOS's buffered disk node, and
# ntfs-ai's own work can be told apart:
#   1. dd on the raw node /dev/rdiskN (the stick's ceiling)
#   2. dd on the buffered node /dev/diskN (what ntfs-ai opens today)
#   3. ntfs-ai put (copy + verify) and get on a fresh NTFS volume
#
#   sudo scripts/usb-speed.sh /dev/diskNsM
# Log: ~/ntfsw-trials/speed-<time>.log
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
ntfs_ai="$root/target/release/ntfs-ai"
dev="${1:?usage: sudo usb-speed.sh /dev/diskNsM}"
rdev="${dev/\/dev\/disk//dev/rdisk}"
mb=256

user_home=$(eval echo "~${SUDO_USER:-$USER}")
logdir="$user_home/ntfsw-trials"
mkdir -p "$logdir"
log="$logdir/speed-$(date +%Y%m%d-%H%M%S).log"
work=$(mktemp -d)
cleanup() {
    rm -rf "$work"
    [ -n "${SUDO_UID:-}" ] && chown -R "$SUDO_UID:${SUDO_GID:-0}" "$logdir" 2>/dev/null || true
}
trap 'rc=$?; cleanup; exit $rc' EXIT
exec > >(tee -a "$log") 2>&1
fail() { echo "FAILED: $*"; exit 1; }

[[ "$dev" == /dev/disk* ]] || fail "give the /dev/diskNsM of the stick"
[ "$(id -u)" = 0 ] || fail "needs sudo"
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
[ "${size:-0}" -gt $((2 * mb * 1048576)) ] || fail "$dev is too small"
echo "$info" | grep -E 'Device / Media Name|Disk Size'
diskutil unmount "$dev" >/dev/null 2>&1 || true

head -c $((mb * 1048576)) /dev/urandom > "$work/src.bin"
# seconds with 2 decimals for a command
timed() { local t0 t1; t0=$(perl -MTime::HiRes=time -e 'printf "%.2f", time'); "$@" >/dev/null 2>&1; t1=$(perl -MTime::HiRes=time -e 'printf "%.2f", time'); echo "$t0 $t1" | awk '{printf "%.2f", $2 - $1}'; }
rate() { awk -v s="$1" -v mb="$mb" 'BEGIN { printf "%6.1f MB/s (%.2f s)", mb / s, s }'; }
row() { printf "%-34s %s\n" "$1" "$(rate "$2")"; }

echo; echo "== $mb MB on $dev"
row "raw node write (dd, 8 MB blocks)" "$(timed dd if="$work/src.bin" of="$rdev" bs=8m conv=sync)"
row "raw node read" "$(timed dd if="$rdev" of=/dev/null bs=8m count=$((mb / 8)))"
row "buffered node write (dd, 8 MB)" "$(timed sh -c "dd if='$work/src.bin' of='$dev' bs=8m && sync")"
purge
row "buffered node read" "$(timed dd if="$dev" of=/dev/null bs=8m count=$((mb / 8)))"

"$ntfs_ai" format "$dev" --label NTFSTEST --allow-device --erase "$dev" >/dev/null
serial=$("$ntfs_ai" info "$dev" | awk '/^serial/{print $2}')
flags=(--allow-device --expect-serial "$serial")
row "ntfs-ai put (write + verify)" "$(timed "$ntfs_ai" "${flags[@]}" put "$dev" "$work/src.bin" /big.bin)"
purge
row "ntfs-ai get" "$(timed "$ntfs_ai" get "$dev" /big.bin "$work/back.bin")"
cmp "$work/src.bin" "$work/back.bin" || fail "read-back differs"
"$ntfs_ai" check "$dev" | grep -q 'problems found: 0' || fail "check found problems"
echo; echo "SPEED TEST DONE (volume left formatted NTFS, label NTFSTEST). Log: $log"
