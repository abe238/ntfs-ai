#!/bin/bash
# Builds every release download on the maintainer's Mac, and publishes them when asked.
#   scripts/release.sh             build and check into target/dist
#   scripts/release.sh --publish   also tag v<version from Cargo.toml> and create the GitHub release
# The full test suite must have passed on this commit first; this script does not run it.
set -euo pipefail
cd "$(dirname "$0")/.."
PUBLISH=0
case "${1:-}" in
  "") ;;
  --publish) PUBLISH=1 ;;
  *) echo "unknown option: $1" >&2; exit 2 ;;
esac
VERSION=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)
TAG="v$VERSION"
OUT="$PWD/target/dist"
die() { echo "release: $*" >&2; exit 1; }

NOTES=$(awk -v v="$VERSION" '/^## /{p=($2==v); next} p' CHANGELOG.md)
[ -n "${NOTES//[[:space:]]/}" ] || die "CHANGELOG.md has no section for $VERSION"
if [ "$PUBLISH" = 1 ]; then
  [ -z "$(git status --porcelain)" ] || die "the working tree has changes"
  git fetch -q origin main
  [ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || die "HEAD is not origin/main"
  ! git ls-remote --exit-code --tags origin "refs/tags/$TAG" >/dev/null || die "$TAG is already released"
fi

. scripts/sign.sh
[ "$SIGN" != "-" ] || die "the \"$SIGN_NAME\" key is not in the keychain: every user would have to allow the app again"
rm -rf "$OUT"
mkdir -p "$OUT/app"
# Panic messages hold source paths: keep this Mac's user name out of the downloads.
export CARGO_TARGET_DIR="$PWD/target/release-build"
export RUSTFLAGS="--remap-path-prefix=$HOME=/build --remap-path-prefix=$PWD=/ntfs-ai"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
for t in aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-musl; do
  cargo build --release --locked --target "$t"
done

export COPYFILE_DISABLE=1 # no ._ files in the archives
# pack <name> <binary>: the binary and its licenses, in one archive
pack() {
  local dir="$OUT/$1"
  mkdir -p "$dir/rust-fs-ntfs"
  cp "$2" "$dir/ntfs-ai"
  cp README.md LICENSE-MIT LICENSE-APACHE NOTICE THIRD-PARTY-LICENSES.md "$dir/"
  cp engine/{LICENSE-MIT,LICENSE-APACHE,NOTICE,THIRD-PARTY-LICENSES.md} "$dir/rust-fs-ntfs/"
  tar --no-xattrs --uid 0 --gid 0 --uname root --gname root -czf "$OUT/$1.tar.gz" -C "$dir" .
}
R="$CARGO_TARGET_DIR"
lipo -create -output "$OUT/ntfs-ai" "$R/aarch64-apple-darwin/release/ntfs-ai" "$R/x86_64-apple-darwin/release/ntfs-ai"
sign --identifier com.ntfs-ai.cli "$OUT/ntfs-ai"
scripts/build-app.sh --cli "$OUT/ntfs-ai" --out "$OUT/app"
strip -S "$OUT/app/ntfs-ai.app/Contents/MacOS/ntfs-ai-app"
sign "$OUT/app/ntfs-ai.app/Contents/MacOS/ntfs-ai-app"
sign "$OUT/app/ntfs-ai.app"
scripts/build-app.sh --check --out "$OUT/app"
# No version in the names: the README links releases/latest/download.
pack ntfs-ai-macos-universal "$OUT/ntfs-ai"
pack ntfs-ai-linux-x86_64 "$R/x86_64-unknown-linux-musl/release/ntfs-ai"
tar --no-xattrs --uid 0 --gid 0 --uname root --gname root -czf "$OUT/ntfs-ai-app-macos.tar.gz" -C "$OUT/app" ntfs-ai.app

# Look inside the finished archives, not at what went into them.
me=$(id -un)
for f in "$OUT"/*.tar.gz; do
  x=$(mktemp -d)
  tar -xzf "$f" -C "$x"
  if grep -rlaF -e "$HOME" -e "/Users/$me" "$x"; then die "$(basename "$f") holds this Mac's home folder path"; fi
  if tar -tvzf "$f" | grep -F " $me "; then die "$(basename "$f") names this Mac's user"; fi
  rm -rf "$x"
  (cd "$OUT" && shasum -a 256 "$(basename "$f")" > "$(basename "$f").sha256")
done
[ "$("$OUT/ntfs-ai" --version)" = "ntfs-ai $VERSION" ] || die "the binary is not version $VERSION"
ls -l "$OUT"/*.tar.gz*

if [ "$PUBLISH" = 1 ]; then
  # GitHub makes the tag together with the release, so a failure leaves no tag behind.
  gh release create "$TAG" --repo abe238/ntfs-ai --target "$(git rev-parse HEAD)" --title "$TAG" --notes "$NOTES" "$OUT"/*.tar.gz "$OUT"/*.sha256
fi
