#!/bin/bash
# Runs the tests of rust-fs-ntfs, the project engine/ comes from, on their code and on ours, and fails
# when one fails only on ours. They include volumes a real Windows left in the middle of a change. Many fail
# on both, for want of samples that only a Windows machine can make. Takes about 10 minutes and 3 GB.
# Run it after a change to engine/. The network is used once, to clone.
set -Eeuo pipefail
trap 'echo "stopped at line $LINENO: $BASH_COMMAND"' ERR
repo=$(cd "$(dirname "$0")/.." && pwd)
rev=$(grep -oE 'rust-fs-ntfs at [0-9a-f]+' "$repo/engine/PATCHES.md" | awk '{print $3}')
work=$(mktemp -d "${TMPDIR:-/tmp}/ntfs-ai-upstream.XXXXXX")
trap 'rm -rf "$work"' EXIT
git clone -q https://github.com/antimatter-studios/rust-fs-ntfs "$work/theirs"
git -C "$work/theirs" checkout -q "$rev"
cp -R "$work/theirs" "$work/ours"
rm -rf "$work/ours/src"
cp -R "$repo/engine/src" "$work/ours/src"
cp "$repo/engine/Cargo.toml" "$work/ours/"

# These differ on purpose: when the MFT grows, its new bits go out in one flushed write and not in one for
# each byte, and it grows in larger steps (patch 22), so there are fewer flushes than the tests count. And a
# test of ours makes its own temporary file.
# The second list expects a new file to have the root's security id, 0x100, and one descriptor in $Secure
# where we put two (patch 27).
expected='large_directory::|a_directory_past_one_index_level_is_emptied|a_split_named_stream_keeps_its_extents|generated_images_use_the_shared_temp_image'
expected+='|fresh_file_has_v3_form_with_default_fields|created_records_reference_the_parent_security_descriptor|secure_record_has_sds_sdh_sii_named_streams|accepted_512_byte_records_format_and_reopen|security_id_must_exist::'

run() {
    cd "$work/$1"
    cargo test --no-run --test main > "$work/$1.build" 2>&1 || { tail -20 "$work/$1.build"; return 1; }
    local main skip=() bad
    main=$(ls target/debug/deps/main-* | grep -v '\.d$' | head -1)
    # A test that cannot find its sample can end the whole run: leave it out and start again.
    for _ in $(seq 1 12); do
        "$main" ${skip[@]+"${skip[@]}"} > "$work/$1.log" 2>&1 || true
        if grep -q '^test result' "$work/$1.log"; then
            grep -E '^test .* FAILED$' "$work/$1.log" | sort -u > "$work/$1.failed" || true
            printf '%s\n' ${skip[@]+"${skip[@]}"} | grep -v -- --skip | sort > "$work/$1.skipped" || true
            echo "$1: $(grep '^test result' "$work/$1.log")"
            return 0
        fi
        bad=$(grep -oE "^thread '[^']+'" "$work/$1.log" | tail -1 | cut -d"'" -f2)
        [ -n "$bad" ] || break
        skip+=(--skip "$bad")
    done
    echo "$1: the tests did not come to an end"
    return 1
}
run theirs & a=$!
run ours & b=$!
ok=0
wait $a || ok=1
wait $b || ok=1
[ $ok = 0 ] || exit 1
cmp "$work/theirs.skipped" "$work/ours.skipped"
(cd "$work/ours" && cargo test --lib 2>&1 | grep -E '^test result|FAILED$')
if comm -13 "$work/theirs.failed" "$work/ours.failed" | grep -vE "$expected"; then
    echo "These fail only with our changes."
    exit 1
fi
echo "Nothing fails only with our changes, apart from what is listed as expected."
