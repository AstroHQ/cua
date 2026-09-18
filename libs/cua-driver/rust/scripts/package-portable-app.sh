#!/usr/bin/env bash
#
# Package a PORTABLE, ad-hoc-signed CuaDriver.app from a local Rust build —
# for shipping a dev build into a VM (Tart/lume guest) over scp or a shared
# folder, where the official curl|sh installer can't reach your fork's changes.
#
# Why a separate script from _install-local-rust.sh:
#   _install-local-rust.sh builds AND installs into the *host's*
#   /Applications, signing with a host-local self-signed cert. That cert
#   isn't trusted in a guest, so the bundle would trip Gatekeeper/Taskgated
#   there. This script instead ad-hoc signs (`codesign --sign -`): the
#   signature is keyed to the binary's own cdhash and is fully self-contained,
#   so the guest accepts it with no cert-trust setup. The trade-off is that
#   TCC grants reset whenever the cdhash changes (i.e. every rebuild) — fine
#   for a test VM where you just re-grant once per build.
#
# Output:
#   rust/target/portable/CuaDriver.app        the bundle
#   rust/target/portable/CuaDriver-app.tar.gz tarball ready to scp
#
# Usage:
#   scripts/package-portable-app.sh            # release build (default)
#   scripts/package-portable-app.sh --debug    # debug build (faster)
set -euo pipefail

# rust workspace root (this script lives in rust/scripts/).
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SKELETON="$REPO_ROOT/scripts/CuaDriverBundle"

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "error: this packages a macOS .app; run it on a macOS host." >&2
    exit 1
fi

CONFIG="release"
case "${1:-}" in
    --debug) CONFIG="debug" ;;
    --release|"") CONFIG="release" ;;
    *) echo "error: unknown option $1 (use --debug or --release)" >&2; exit 1 ;;
esac

if [[ ! -d "$SKELETON/Contents" ]]; then
    echo "error: bundle skeleton missing at $SKELETON" >&2
    exit 1
fi

echo "==> cargo build ($CONFIG) -p cua-driver"
cd "$REPO_ROOT"
if [[ "$CONFIG" == "release" ]]; then
    cargo build --release -p cua-driver
else
    cargo build -p cua-driver
fi
BIN="$REPO_ROOT/target/$CONFIG/cua-driver"
[[ -x "$BIN" ]] || { echo "error: no binary at $BIN" >&2; exit 1; }

OUT_DIR="$REPO_ROOT/target/portable"
APP="$OUT_DIR/CuaDriver.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
# Copy the checked-in skeleton (Info.plist + Resources/AppIcon.icns), then
# drop the freshly built binary in as the bundle executable.
cp -R "$SKELETON/Contents/." "$APP/Contents/"
cp "$BIN" "$APP/Contents/MacOS/cua-driver"
chmod +x "$APP/Contents/MacOS/cua-driver"
rm -f "$APP/Contents/MacOS/.gitkeep"

# Stamp a recognizable dev version so `cua-driver --version` / Get Info don't
# masquerade as a real release.
if command -v plutil >/dev/null 2>&1; then
    VTAG="0.0.0-portable-$CONFIG"
    plutil -replace CFBundleShortVersionString -string "$VTAG" "$APP/Contents/Info.plist" 2>/dev/null || true
    plutil -replace CFBundleVersion -string "$VTAG" "$APP/Contents/Info.plist" 2>/dev/null || true
fi

# Ad-hoc sign the whole bundle (--deep covers the inner binary). No
# --entitlements: matches _install-local-rust.sh, which relies on TCC grants
# rather than entitlements for the dev loop.
echo "==> codesign (ad-hoc, portable)"
codesign --force --deep --sign - "$APP"
codesign --verify --deep --strict "$APP" && echo "    signature OK"

# Tar it up for transfer. Use COPYFILE_DISABLE so macOS doesn't inject
# ._AppleDouble resource-fork files that confuse extraction in the guest.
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

  # grant Accessibility + Screen Recording to "Cua Driver" in System Settings,
  # then the daemon/mcp will expose list_alerts. Start the daemon with:
  open -n -g -a CuaDriver --args serve
GUEST
