#!/bin/zsh
# Puts the installers and update feeds on hlas.dev (web/download/, not in git)
# and deploys the site. Downloads and updates then work without GitHub.
#
#   tools/site-downloads.sh                    Mac files from dist/, Windows installer
#                                              and Linux files from this version's release
#   tools/site-downloads.sh path/to/setup.exe  Windows installer from a local file
#
# Writes web/download/:
#   Hlas-mac-arm64.dmg, Hlas-<version>-arm64.dmg   Mac installer (the stable name
#                                                  is what the site links to)
#   appcast.xml                                    Sparkle feed for Mac updates
#   Hlas-windows-x64-setup.exe                     Windows installer
#   Hlas-linux-x64.deb, Hlas-linux-x64.AppImage     Linux CPU packages (optional)
#   Hlas-linux-x64-vulkan.tar.gz                   Experimental Linux GPU build (optional)
#   Hlas-linux-SHA256SUMS.txt                      Linux checksums (optional)
#   latest.json                                    version the Windows app compares with
# Linux assets over the Workers static asset limit stay on the GitHub release.
set -euo pipefail

ROOT="${0:A:h:h}"
cd "$ROOT"
VERSION="$(awk '/CFBundleShortVersionString:/ {print $2}' project.yml)"
OUT=web/download

DMG="dist/Hlas-$VERSION-arm64.dmg"
for f in "$DMG" dist/appcast.xml; do
  [[ -f "$f" ]] || { print -u2 "Missing $f. Run make release first."; exit 1; }
done
grep -q "<sparkle:shortVersionString>$VERSION<" dist/appcast.xml || { print -u2 'dist/appcast.xml is for another version.'; exit 1; }
grep -q 'url="https://hlas.dev/download/' dist/appcast.xml || { print -u2 'dist/appcast.xml points outside hlas.dev. Rebuild it with tools/appcast.py.'; exit 1; }
# Resolve release membership once. Linux files are optional: if the release
# cannot be listed, keep the Mac and Windows steps going and leave the Linux
# downloads as they are (an API or auth failure is not a missing asset).
LINUX_SKIP=0
RELEASE_ASSETS="$(gh release view "v$VERSION" --json assets --jq '.assets[].name')" || {
  print -u2 "Warning: could not list assets on release v$VERSION; Linux downloads are left unchanged."
  LINUX_SKIP=1
  RELEASE_ASSETS=""
}
DOWNLOAD_TMP="$(mktemp -d)"
trap 'rm -rf "$DOWNLOAD_TMP"' EXIT

WIN="${1:-}"
if [[ -z "$WIN" ]]; then
  WIN="$DOWNLOAD_TMP/Hlas-windows-x64-setup.exe"
  gh release download "v$VERSION" -p Hlas-windows-x64-setup.exe -O "$WIN" \
    || { print -u2 "Could not download the Windows installer from v$VERSION. Pass a local file instead."; exit 1; }
fi
[[ -f "$WIN" ]] || { print -u2 "Missing Windows installer: $WIN"; exit 1; }

LINUX_FILES=(Hlas-linux-x64.deb Hlas-linux-x64.AppImage Hlas-linux-x64-vulkan.tar.gz Hlas-linux-SHA256SUMS.txt)
# Stage every available asset before touching published downloads. A failed
# transfer is not evidence that an optional asset is absent from the release.
for f in "${LINUX_FILES[@]}"; do
  (( LINUX_SKIP )) && break
  if printf '%s\n' "$RELEASE_ASSETS" | grep -Fxq -- "$f"; then
    gh release download "v$VERSION" -p "$f" -O "$DOWNLOAD_TMP/$f" || {
      print -u2 "Warning: could not download $f from v$VERSION; Linux downloads are left unchanged."
      LINUX_SKIP=1
    }
  fi
done

mkdir -p "$OUT"
cp "$DMG" "$OUT/"
cp "$DMG" "$OUT/Hlas-mac-arm64.dmg"
cp dist/appcast.xml "$OUT/appcast.xml"
cp "$WIN" "$OUT/Hlas-windows-x64-setup.exe"

MAX_ASSET_BYTES=$((25 * 1024 * 1024))
for f in "${LINUX_FILES[@]}"; do
  (( LINUX_SKIP )) && break
  if [[ -f "$DOWNLOAD_TMP/$f" ]]; then
    size="$(wc -c < "$DOWNLOAD_TMP/$f")"
    if (( size > MAX_ASSET_BYTES )); then
      print -u2 "Warning: $f ($size bytes) exceeds the 25 MiB static asset limit; keeping it on GitHub only."
      rm -f "$OUT/$f"
    else
      cp "$DOWNLOAD_TMP/$f" "$OUT/$f"
    fi
  else
    print -u2 "Warning: $f is absent from release v$VERSION; continuing without it."
    # Do not publish a previous release's file under the stable Linux name.
    rm -f "$OUT/$f"
  fi
done
print -r -- "{\"version\": \"$VERSION\", \"page\": \"https://hlas.dev/#download\"}" > "$OUT/latest.json"

(cd web && node _src/build.mjs >/dev/null && ../cloud/node_modules/.bin/wrangler deploy)
for f in Hlas-mac-arm64.dmg appcast.xml Hlas-windows-x64-setup.exe latest.json "${LINUX_FILES[@]}"; do
  code="$(curl -s -o /dev/null -w '%{http_code}' "https://hlas.dev/download/$f")"
  print "$code https://hlas.dev/download/$f"
done
