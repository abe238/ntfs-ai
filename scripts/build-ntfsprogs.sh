#!/bin/sh
# Build the ntfsprogs reference tools (mkntfs, ntfsfix, ntfsls, ntfscat, ...)
# and the ntfs-set-dosname test helper
# from the vendored ntfs-3g sources into target/ntfsprogs. The tests use them
# to create NTFS images and to check images after writes.
# Needs: autoconf automake libtool pkg-config (brew install autoconf automake libtool pkg-config;
# on Debian or Ubuntu also libgcrypt20-dev, whose autoconf macro configure.ac names)
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
src="$root/target/ntfsprogs-src"
out="$root/target/ntfsprogs"
if [ -x "$out/mkntfs" ] && [ -x "$out/ntfsfix" ] && [ -x "$out/ntfsresize" ] && [ -x "$out/ntfs-set-dosname" ]; then
    echo "ntfsprogs already built in $out"
    exit 0
fi
rm -rf "$src"
mkdir -p "$src" "$out"
# build from a copy so the submodule stays clean
(cd "$root/vendor/ntfs-3g" && git archive HEAD) | tar -x -C "$src"
cd "$src"
trap 'st=$?; [ "$st" = 0 ] || { echo "build failed; the end of $src/build.log:"; tail -40 build.log 2>/dev/null; }' EXIT
./autogen.sh >build.log 2>&1
./configure --disable-ntfs-3g --enable-ntfsprogs --disable-crypto --disable-shared >>build.log 2>&1
make -j"$(getconf _NPROCESSORS_ONLN)" >>build.log 2>&1
for t in mkntfs ntfsfix ntfsls ntfscat ntfsinfo ntfscp ntfsclone ntfscmp ntfsresize; do
    cp "ntfsprogs/$t" "$out/$t"
done
# test helper for DOS 8.3 names (tests/tools), linked with the same libntfs-3g
cc -O2 -DHAVE_CONFIG_H -I. -Iinclude/ntfs-3g -o "$out/ntfs-set-dosname" \
    "$root/tests/tools/ntfs-set-dosname.c" libntfs-3g/.libs/libntfs-3g.a \
    $( [ "$(uname)" = Darwin ] && echo "-framework CoreFoundation" )
echo "built ntfsprogs into $out"
