#!/bin/sh
# Build OpsBatch.app and OpsBatch-<version>-macos-<arch>.dmg into dist/.
#
#   packaging/macos/build.sh
#
# Optional environment:
#   OPSBATCH_TARGET      cargo target triple (e.g. x86_64-apple-darwin) for cross builds; ARCH follows it
#   OPSBATCH_FEATURES    cargo features (real-vault for production)
#   MACOS_SIGN_IDENTITY  "Developer ID Application: Name (TEAMID)" - without it the app is ad-hoc signed
#   APPLE_ID, APPLE_TEAM_ID, APPLE_APP_PASSWORD   notarize + staple the dmg (needs MACOS_SIGN_IDENTITY)
set -e
. "$(dirname "$0")/../common.sh"

if [ -n "$OPSBATCH_TARGET" ]; then
  case "$OPSBATCH_TARGET" in aarch64-*) ARCH=aarch64 ;; x86_64-*) ARCH=x86_64 ;; esac
  TARGET_ARGS="--target $OPSBATCH_TARGET"
  BIN="$ROOT/target/$OPSBATCH_TARGET/release/opsbatch"
else
  TARGET_ARGS=""
  BIN="$ROOT/target/release/opsbatch"
fi

cd "$ROOT"
# shellcheck disable=SC2086
cargo build --release --locked -p opsbatch $FEATURE_ARGS $TARGET_ARGS

APP="$DIST/OpsBatch.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/opsbatch"
cp "$ROOT/packaging/icons/icon.icns" "$APP/Contents/Resources/icon.icns"
sed "s/@VERSION@/$VERSION/g" "$ROOT/packaging/macos/Info.plist.in" > "$APP/Contents/Info.plist"
printf 'APPL????' > "$APP/Contents/PkgInfo"

if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
  codesign --force --options runtime --timestamp --entitlements "$ROOT/packaging/macos/entitlements.plist" --sign "$MACOS_SIGN_IDENTITY" "$APP"
elif [ "${OPSBATCH_REQUIRE_CODESIGN:-0}" = "1" ]; then
  echo "error: OPSBATCH_REQUIRE_CODESIGN=1 set, but MACOS_SIGN_IDENTITY is empty" >&2
  exit 1
else
  echo "warning: MACOS_SIGN_IDENTITY not set - ad-hoc signing (Gatekeeper will warn on other machines)" >&2
  codesign --force --sign - "$APP"
fi
codesign --verify --deep --strict "$APP"

DMG="$DIST/OpsBatch-$VERSION-macos-$ARCH.dmg"
STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE:-}"' EXIT
cp -R "$APP" "$STAGE/"
ln -s /Applications "$STAGE/Applications"
rm -f "$DMG"
# 显式计算映像容量并预留余量，同时使用 HFS+，避免 macOS 15 下 hdiutil 自动估算 APFS 临时映像偏小导致 No space left on device。
STAGE_KB="$(du -sk "$STAGE" | awk '{print $1}')"
DMG_SIZE_MB="$(( (STAGE_KB / 1024) + 64 ))"
hdiutil create -volname "OpsBatch $VERSION" -srcfolder "$STAGE" -size "${DMG_SIZE_MB}m" -fs HFS+ -ov -format UDZO "$DMG" >/dev/null
rm -rf "$STAGE"
STAGE=""

if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
  codesign --force --timestamp --sign "$MACOS_SIGN_IDENTITY" "$DMG"
  codesign --verify --strict "$DMG"
  if [ -n "${APPLE_ID:-}" ] && [ -n "${APPLE_TEAM_ID:-}" ] && [ -n "${APPLE_APP_PASSWORD:-}" ]; then
    xcrun notarytool submit "$DMG" --apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" --password "$APPLE_APP_PASSWORD" --wait
    xcrun stapler staple "$DMG"
  elif [ "${OPSBATCH_REQUIRE_NOTARIZE:-0}" = "1" ]; then
    echo "error: OPSBATCH_REQUIRE_NOTARIZE=1 set, but APPLE_ID / APPLE_TEAM_ID / APPLE_APP_PASSWORD are incomplete" >&2
    exit 1
  else
    echo "warning: APPLE_ID / APPLE_TEAM_ID / APPLE_APP_PASSWORD not set - dmg is signed but not notarized" >&2
  fi
fi
echo "$DMG"
