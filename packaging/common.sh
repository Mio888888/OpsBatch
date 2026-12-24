#!/bin/sh
# Shared by the packaging scripts: workspace version, architecture name, output dir, cargo feature flags.
set -e
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
VERSION="${OPSBATCH_VERSION:-$(grep -m1 '^version' "$ROOT/Cargo.toml" | cut -d'"' -f2)}"
case "$VERSION" in
  ''|*[!0-9A-Za-z.+-]*) echo "error: invalid version format: $VERSION" >&2; exit 1 ;;
esac
echo "$VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+([+-][0-9A-Za-z.-]+)?$' || {
  echo "error: version must be valid SemVer (got: $VERSION)" >&2
  exit 1
}
case "${OPSBATCH_ARCH:-$(uname -m)}" in
  arm64|aarch64) ARCH=aarch64 ;;
  x86_64|amd64) ARCH=x86_64 ;;
  *) echo "unsupported architecture: $(uname -m)" >&2; exit 1 ;;
esac
DIST="${OPSBATCH_DIST:-$ROOT/dist}"
mkdir -p "$DIST"
# 默认启用 real-vault 防止误打出内存桩测试包；仅允许显式设置 OPSBATCH_DEV_VAULT=1 跳过。
if [ "${OPSBATCH_DEV_VAULT:-0}" = "1" ]; then
  FEATURES="${OPSBATCH_FEATURES:-}"
  if [ -z "$FEATURES" ]; then
    echo "warning: OPSBATCH_DEV_VAULT=1 set - building WITHOUT real-vault (isolated -dev data directory)" >&2
    FEATURE_ARGS=""
  else
    FEATURE_ARGS="--features $FEATURES"
  fi
else
  FEATURES="${OPSBATCH_FEATURES:-real-vault}"
  case ",$(echo "$FEATURES" | tr ' ' ',')," in
    *,real-vault,*) ;;
    *)
      echo "error: real-vault feature is required for packaging (set OPSBATCH_DEV_VAULT=1 only for local dev builds)" >&2
      exit 1
      ;;
  esac
  FEATURE_ARGS="--features $FEATURES"
fi
# Installer names are part of the update protocol (crates/ops-core/src/update.rs::installer_asset_name).
