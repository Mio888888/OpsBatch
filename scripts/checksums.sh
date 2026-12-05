#!/bin/sh
# Write dist/SHA256SUMS ("<hash>  <file>") for every release asset. The in-app updater downloads this file next to
# the installer and refuses an installer whose hash is missing or different.
set -e
dir="${1:-$(cd "$(dirname "$0")/.." && pwd)/dist}"
cd "$dir"
rm -f SHA256SUMS
set --
for f in *.dmg *.app.tar.gz *.exe *.AppImage *.deb *.rpm; do
  [ -f "$f" ] && set -- "$@" "$f"
done
[ "$#" -gt 0 ] || { echo "no release assets in $dir" >&2; exit 1; }
if command -v sha256sum >/dev/null 2>&1; then
  sha256sum "$@" > SHA256SUMS
else
  shasum -a 256 "$@" > SHA256SUMS
fi
cat SHA256SUMS
