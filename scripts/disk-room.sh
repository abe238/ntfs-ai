# Free-space guard for the trial scripts. Source it; it defines two functions.
#
# The scripts write backups and restored copies next to each other in the
# trials folder. A disk that fills up can stall the whole computer, so they
# keep a share of that disk free: 5% by default, or NTFSW_FREE_PCT percent
# (a whole number; 0 turns the guard off). Below it you are asked first, and
# it is your choice.

ntfs-ai_free_pct="${NTFSW_FREE_PCT:-5}"
case "$ntfs-ai_free_pct" in
    '' | *[!0-9]*) echo "NTFSW_FREE_PCT must be a whole number from 0 to 100, not '$ntfs-ai_free_pct'"; exit 2 ;;
esac
[ "$ntfs-ai_free_pct" -le 100 ] || { echo "NTFSW_FREE_PCT must be 100 or less"; exit 2; }
ntfs-ai_floor_waived=0

# disk_bytes <dir>: prints "<free bytes> <total bytes>" for the disk holding
# <dir>, or fails if df cannot tell.
disk_bytes() {
    local out
    out=$(df -Pk "$1" 2>/dev/null | awk 'NR==2 && $2 ~ /^[0-9]+$/ && $4 ~ /^[0-9]+$/ {printf "%.0f %.0f\n", $4 * 1024, $2 * 1024}')
    [ -n "$out" ] || return 1
    echo "$out"
}

# disk_floor <total bytes>: the bytes to keep free on a disk that size
disk_floor() {
    if [ "$ntfs-ai_floor_waived" = 1 ]; then echo 0; else echo $(( $1 / 100 * ntfs-ai_free_pct )); fi
}

# disk_room <dir> <bytes> <what>: returns 0 if <what> (about <bytes>) still
# leaves the floor free under <dir>, or if you say to go on anyway (then the
# floor is waived for the rest of the run). Returns 1 if declined.
disk_room() {
    local dir="$1" need="$2" what="$3" sizes free total floor
    [ "$ntfs-ai_free_pct" = 0 ] && return 0
    if ! sizes=$(disk_bytes "$dir"); then
        echo "cannot read the free space under $dir; not $what"
        return 1
    fi
    read -r free total <<< "$sizes"
    floor=$(disk_floor "$total")
    if [ $(( free - need )) -ge "$floor" ]; then
        return 0
    fi
    echo "low disk space: $what needs about $(( need >> 20 )) MB, $(( free >> 30 )) GB is free under $dir,"
    echo "and this script keeps ${ntfs-ai_free_pct}% ($(( floor >> 30 )) GB) free. Set NTFSW_FREE_PCT to change that."
    if [ -t 0 ]; then
        local answer
        read -r -p "go on anyway? [y/N] " answer
        if [ "$answer" = y ] || [ "$answer" = Y ]; then
            ntfs-ai_floor_waived=1
            return 0
        fi
    else
        echo "not asked (no terminal)"
    fi
    return 1
}

# guarded_restore <clone> <ntfsclone image>: restore the image to a sparse
# file. A restore normally takes about twice the image's size on disk, but
# macOS can fill its holes with real blocks while other programs write to the
# same disk. It is stopped, and the clone deleted, if it takes more than 16
# times the image (plus 2 GB) or free space reaches the floor.
guarded_restore() {
    local clone="$1" image="$2" dir size cap pid used sizes free total floor
    dir=$(dirname "$clone")
    size=$(wc -c < "$image" | tr -d ' ')
    cap=$(( size * 16 + (2 << 30) ))
    disk_room "$dir" $(( size * 2 )) "restoring $(basename "$image")" || return 1
    "$tools/ntfsclone" --restore-image --overwrite "$clone" "$image" >/dev/null &
    pid=$!
    while kill -0 "$pid" 2>/dev/null; do
        used=$(du -sk "$clone" 2>/dev/null | awk '{printf "%.0f", $1 * 1024}')
        used=${used:-0}
        if sizes=$(disk_bytes "$dir"); then
            read -r free total <<< "$sizes"
            floor=$(disk_floor "$total")
        else
            free=0 floor=1 # cannot tell: stop, as if full
        fi
        if [ "$used" -gt "$cap" ] || [ "$free" -lt "$floor" ]; then
            kill "$pid" 2>/dev/null
            wait "$pid" 2>/dev/null || true
            rm -f "$clone"
            echo "stopped the restore: it took $(( used >> 20 )) MB (limit $(( cap >> 20 )) MB) with $(( free >> 30 )) GB free"
            return 1
        fi
        sleep 0.5
    done
    wait "$pid"
}
