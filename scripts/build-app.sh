#!/bin/bash
# Builds the universal ntfs-ai.app menu-bar app.
#   scripts/build-app.sh [--out DIR] [--cli PATH] [--allow-stub]   build (default out: target/app)
#   scripts/build-app.sh --check [--out DIR] [--allow-stub]   verify an existing bundle
# Without --cli the Rust binary is built for both Mac architectures and joined with lipo.
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=target/app; CLI=""; CHECK=0; STUB=0
while [ $# -gt 0 ]; do
  case "$1" in
    --out) OUT="$2"; shift 2;;
    --cli) CLI="$2"; shift 2;;
    --check) CHECK=1; shift;;
    --allow-stub) STUB=1; shift;;
    *) echo "unknown option: $1" >&2; exit 2;;
  esac
done
VERSION=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)
[ -n "$VERSION" ] || { echo "cannot read version from Cargo.toml" >&2; exit 1; }
APP="$OUT/ntfs-ai.app"

check() {
  local bad=0
  fail() { echo "FAIL: $*" >&2; bad=1; }
  [ -d "$APP" ] || { echo "FAIL: $APP not found" >&2; exit 1; }
  codesign --verify --deep --strict "$APP" 2>/dev/null || fail "signature does not verify"
  local plist="$APP/Contents/Info.plist"
  [ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$plist")" = "$VERSION" ] || fail "bundle version differs from Cargo.toml ($VERSION)"
  [ "$(/usr/libexec/PlistBuddy -c 'Print :LSUIElement' "$plist")" = "true" ] || fail "LSUIElement is not set"
  [ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$plist")" = "com.ntfs-ai.app" ] || fail "bundle id"
  [ -f "$APP/Contents/Resources/ntfs-ai.icns" ] || fail "icon missing"
  for f in ntfs-ai-app ntfs-ai-cli; do
    local b="$APP/Contents/MacOS/$f"
    [ -x "$b" ] || { fail "$f missing"; continue; }
    if lipo -archs "$b" >/dev/null 2>&1; then
      local a; a=$(lipo -archs "$b")
      case "$a" in *arm64*) :;; *) fail "$f lacks arm64 (has: $a)";; esac
      case "$a" in *x86_64*) :;; *) fail "$f lacks x86_64 (has: $a)";; esac
    elif [ "$f" = ntfs-ai-cli ] && [ "$STUB" = 1 ]; then
      echo "note: $f is a script (allowed by --allow-stub); not a release build"
    else
      fail "$f is not a universal Mach-O binary"
    fi
  done
  if [ "$bad" = 0 ]; then echo "ok: $APP $VERSION (signature, architectures, version)"; else exit 1; fi
}

if [ "$CHECK" = 1 ]; then check; exit 0; fi

# 1. the Rust binary, both architectures
if [ -z "$CLI" ]; then
  for t in aarch64-apple-darwin x86_64-apple-darwin; do cargo build --release --locked --target "$t"; done
  mkdir -p target/app-cli
  lipo -create -output target/app-cli/ntfs-ai \
    target/aarch64-apple-darwin/release/ntfs-ai target/x86_64-apple-darwin/release/ntfs-ai
  CLI=target/app-cli/ntfs-ai
fi
[ -x "$CLI" ] || { echo "CLI not executable: $CLI" >&2; exit 1; }

# 2. the Swift app, both architectures
swift build -c release --arch arm64 --arch x86_64 --package-path app
BIN=$(swift build -c release --arch arm64 --arch x86_64 --package-path app --show-bin-path)

# 3. bundle
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN/ntfs-ai-app" "$APP/Contents/MacOS/ntfs-ai-app"
cp "$CLI" "$APP/Contents/MacOS/ntfs-ai-cli"
sed "s/@VERSION@/$VERSION/g" app/Resources/Info.plist > "$APP/Contents/Info.plist"

# 4. icon, from the brand logo
ICONSET=$(mktemp -d)/ntfs-ai.iconset; mkdir -p "$ICONSET"
LOGO=assets/brand/logo-512.png
for s in 16 32 128 256 512; do
  sips -z $s $s "$LOGO" --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
  sips -z $((s*2)) $((s*2)) "$LOGO" --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/ntfs-ai.icns"
rm -rf "$(dirname "$ICONSET")"

# 5. ad-hoc signature, inside out
codesign --force --sign - "$APP/Contents/MacOS/ntfs-ai-cli"
codesign --force --sign - "$APP/Contents/MacOS/ntfs-ai-app"
codesign --force --sign - "$APP"
echo "built $APP"
check
