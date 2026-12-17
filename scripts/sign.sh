# Sourced by the build and release scripts: SIGN is the identity for codesign.
# One lasting identity is what lets macOS keep a person's Full Disk Access across updates; an
# ad-hoc signature changes with every build, and macOS then treats the app as a new one.
# It is self-signed, so it says nothing about who made the app. Its key lives only in the
# maintainer's login keychain. Without it (anyone else's build) the signature is ad-hoc.
SIGN_NAME="ntfs-ai signing"
SIGN="-"
if security find-identity -p codesigning | grep -qF "\"$SIGN_NAME\""; then SIGN="$SIGN_NAME"; fi
# The hardened runtime keeps other programs from loading code into these two.
sign() { codesign --force -o runtime --timestamp=none --sign "$SIGN" "$@"; }
