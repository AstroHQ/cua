#!/usr/bin/env bash
#
# Package a portable CuaDriver.app from a local Rust build for shipping a dev build into a VM (Tart/lume guest)
# over scp or a shared folder, where the official curl|sh installer can't reach our fork's changes.
#
# Why not _install-local-rust.sh: that builds AND installs into the *host's* /Applications as CuaDriverLocal.app,
# signed with a host-local self-signed cert the guest doesn't trust.
#
# Signing: uses the "Developer ID Application" identity from the login keychain when one exists, with hardened
# runtime + the same entitlements the upstream release uses. That gives a stable designated requirement (team id +
# bundle id), so TCC grants in the guest survive rebuilds. Falls back to ad-hoc (`--sign -`), where the requirement
# is the binary's cdhash and grants reset on every rebuild. Not notarized: the guest install clears quarantine and
# scp doesn't set it anyway. The release's keychain-access-groups entitlement is skipped; it needs a provisioning
# profile and only gates upstream's Computer History, which is pinned to trycua's team id regardless.
#
# Output:
#   rust/target/portable/CuaDriver.app        the bundle
#   rust/target/portable/CuaDriver-app.tar.gz tarball ready to scp
#
# Usage:
#   scripts/package-portable-app.sh [--debug|--release] [--adhoc] [--identity <sha1-or-name>]
#   CUA_PORTABLE_SIGN_IDENTITY=<sha1-or-name>   same as --identity
set -euo pipefail

# rust workspace root (this script lives in rust/scripts/).
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SKELETON="$REPO_ROOT/scripts/CuaDriverBundle"
ENTITLEMENTS="$REPO_ROOT/scripts/CuaDriver.entitlements"

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "error: this packages a macOS .app; run it on a macOS host." >&2
    exit 1
fi

CONFIG="release"
IDENTITY="${CUA_PORTABLE_SIGN_IDENTITY:-}"
ADHOC=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --debug) CONFIG="debug" ;;
        --release) CONFIG="release" ;;
        --adhoc) ADHOC=1 ;;
        --identity) shift; IDENTITY="${1:-}" ;;
        *) echo "error: unknown option $1" >&2; exit 1 ;;
    esac
    shift
done

if [[ ! -d "$SKELETON/Contents" ]]; then
    echo "error: bundle skeleton missing at $SKELETON" >&2
    exit 1
fi

# pick the signing identity up front so a missing cert fails before the long build
if [[ $ADHOC -eq 0 && -z "$IDENTITY" ]]; then
    IDENTITY="$(security find-identity -p codesigning -v 2>/dev/null \
        | grep 'Developer ID Application' | head -1 | awk '{print $2}' || true)"
fi
if [[ $ADHOC -eq 1 ]]; then
    IDENTITY=""
fi

# release strips debuginfo by default, and Xcode 27's `strip` on macOS 27 leaves proc-macro dylibs with a
# "mis-aligned LINKEDIT string pool" that dyld refuses to load, so every derive crate fails with E0463. debug
# never strips, which is why only release builds hit it
export CARGO_PROFILE_RELEASE_STRIP="${CARGO_PROFILE_RELEASE_STRIP:-none}"

echo "==> cargo build ($CONFIG) -p cua-driver -p cursor-theme-cli"
cd "$REPO_ROOT"
if [[ "$CONFIG" == "release" ]]; then
    cargo build --release -p cua-driver -p cursor-theme-cli
else
    cargo build -p cua-driver -p cursor-theme-cli
fi
BIN="$REPO_ROOT/target/$CONFIG/cua-driver"
[[ -x "$BIN" ]] || { echo "error: no binary at $BIN" >&2; exit 1; }

# the release bundle ships this next to cua-driver; `cua-driver cursor-theme` execs it by sibling path
THEME_BIN="$REPO_ROOT/target/$CONFIG/cua-cursor-theme"
[[ -x "$THEME_BIN" ]] || { echo "error: no cursor-theme sidecar at $THEME_BIN" >&2; exit 1; }

OUT_DIR="$REPO_ROOT/target/portable"
APP="$OUT_DIR/CuaDriver.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp -R "$SKELETON/Contents/." "$APP/Contents/"
cp "$BIN" "$APP/Contents/MacOS/cua-driver"
cp "$THEME_BIN" "$APP/Contents/MacOS/cua-cursor-theme"
chmod +x "$APP/Contents/MacOS/cua-driver" "$APP/Contents/MacOS/cua-cursor-theme"
rm -f "$APP/Contents/MacOS/.gitkeep"

# stamp a recognizable dev version so `cua-driver --version` / Get Info don't masquerade as a real release
if command -v plutil >/dev/null 2>&1; then
    VTAG="0.0.0-portable-$CONFIG"
    plutil -replace CFBundleShortVersionString -string "$VTAG" "$APP/Contents/Info.plist" 2>/dev/null || true
    plutil -replace CFBundleVersion -string "$VTAG" "$APP/Contents/Info.plist" 2>/dev/null || true
fi

if [[ -n "$IDENTITY" ]]; then
    # mirror the release: sidecar first without entitlements, then the bundle (which signs the main binary) with
    # them. no --deep; apple deprecated it and inner code is signed explicitly above
    echo "==> codesign (Developer ID: $IDENTITY)"
    codesign --force --timestamp --options runtime --sign "$IDENTITY" "$APP/Contents/MacOS/cua-cursor-theme"
    codesign --force --timestamp --options runtime --entitlements "$ENTITLEMENTS" --sign "$IDENTITY" "$APP"
else
    echo "==> codesign (ad-hoc; TCC grants in the guest reset on every rebuild)"
    codesign --force --sign - "$APP/Contents/MacOS/cua-cursor-theme"
    codesign --force --sign - "$APP"
fi
codesign --verify --deep --strict "$APP" && echo "    signature OK"
codesign -dvv "$APP" 2>&1 | grep -E '^(Authority|TeamIdentifier)=' | head -2 | sed 's/^/    /'

# COPYFILE_DISABLE so macOS doesn't inject ._AppleDouble resource-fork files that confuse extraction in the guest
TARBALL="$OUT_DIR/CuaDriver-app.tar.gz"
echo "==> tar -> $TARBALL"
( cd "$OUT_DIR" && COPYFILE_DISABLE=1 tar -czf "$TARBALL" CuaDriver.app )

echo ""
echo "Built: $APP"
echo "Ship:  $TARBALL"
echo ""
cat <<'GUEST'
Guest-side install (run INSIDE the VM after scp/shared-folder transfer):

  tar -xzf CuaDriver-app.tar.gz
  rm -rf /Applications/CuaDriver.app
  ditto CuaDriver.app /Applications/CuaDriver.app
  xattr -cr /Applications/CuaDriver.app                 # clear any quarantine
  mkdir -p ~/.local/bin
  ln -sf /Applications/CuaDriver.app/Contents/MacOS/cua-driver ~/.local/bin/cua-driver

  # stop any old daemon, then verify the new tool is present:
  pkill -f 'cua-driver serve' || true
  ~/.local/bin/cua-driver describe list_alerts

  # grant Accessibility + Screen Recording to "Cua Driver" in System Settings (once per build if ad-hoc signed,
  # once ever if Developer ID signed), then start the daemon with:
  open -n -g -a CuaDriver --args serve
GUEST
