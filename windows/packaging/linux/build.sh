#!/usr/bin/env bash
set -euo pipefail
umask 022

if [[ $# != 2 ]]; then
    echo "Usage: $0 /path/to/release/hlas /path/to/output" >&2
    echo "Optional: APPIMAGETOOL and APPIMAGE_RUNTIME point to the pinned CI tools." >&2
    exit 2
fi

root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../../.." && pwd)
binary=$(realpath -- "$1")
[[ -f "$binary" && -x "$binary" ]] || { echo "Not an executable: $binary" >&2; exit 1; }
version=$(awk -F '"' '/^version = / {print $2; exit}' "$root/windows/Cargo.toml")
dpkg --validate-version "$version"
maintainer=$(awk -F '"' '/^authors = / {print $2; exit}' "$root/windows/Cargo.toml")
maintainer=${maintainer:-Eden Makers}
# Publisher contact from README.md; Cargo's Windows author has no email.
[[ "$maintainer" == *'<'* ]] || maintainer="$maintainer <tech@edenmakers.ai>"

# Inspect ELF metadata without running the supplied binary.
elf=$(objdump -p "$binary")
[[ "$elf" == *'file format elf64-x86-64'* ]] || { echo "Expected an x86-64 ELF binary" >&2; exit 1; }

mkdir -p -- "$2"
out=$(realpath -- "$2")
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
deb="$work/debian/hlas"
install -d -m 0755 "$deb/DEBIAN" "$deb/usr/bin" "$deb/usr/share/applications" \
    "$deb/usr/share/icons/hicolor/scalable/apps" "$deb/usr/share/doc/hlas"
install -m 0755 "$binary" "$deb/usr/bin/hlas"
install -m 0644 "$root/windows/packaging/linux/hlas.desktop" "$deb/usr/share/applications/hlas.desktop"
install -m 0644 "$root/brand/logo/hlas-icon-app.svg" "$deb/usr/share/icons/hicolor/scalable/apps/hlas.svg"
install -m 0644 "$root/windows/packaging/linux/copyright" "$deb/usr/share/doc/hlas/copyright"
if command -v dpkg-shlibdeps >/dev/null 2>&1; then
    # dpkg-shlibdeps requires source control metadata, even for an existing ELF.
    printf 'Source: hlas\n\nPackage: hlas\nArchitecture: amd64\n' > "$work/debian/control"
    depends=$(cd "$work" && dpkg-shlibdeps -O -e"$deb/usr/bin/hlas")
    [[ "$depends" == shlibs:Depends=?* ]] || { echo "No shlibs:Depends found" >&2; exit 1; }
    depends=${depends#shlibs:Depends=}
else
    # Fail on unmapped libraries rather than silently omitting dependencies.
    glibc=$(awk '/GLIBC_[0-9]/ {sub(/.*GLIBC_/, ""); print $1}' <<< "$elf" | sort -Vu | tail -n 1)
    declare -A seen=()
    dependencies=()
    while read -r library; do
        case "$library" in
            libc.so.6|libm.so.6|libdl.so.2|libpthread.so.0|librt.so.1|libresolv.so.2|ld-linux-x86-64.so.2)
                dependency="libc6${glibc:+ (>= $glibc)}" ;;
            libasound.so.2) dependency='libasound2t64 | libasound2' ;;
            libgcc_s.so.1) dependency=libgcc-s1 ;;
            libstdc++.so.6) dependency=libstdc++6 ;;
            libgomp.so.1) dependency=libgomp1 ;;
            *) echo "Unmapped NEEDED library: $library" >&2; exit 1 ;;
        esac
        if [[ -z ${seen[$dependency]:-} ]]; then
            dependencies+=("$dependency")
            seen[$dependency]=1
        fi
    done < <(awk '$1 == "NEEDED" {print $2}' <<< "$elf")
    [[ ${#dependencies[@]} -gt 0 ]] || { echo "No NEEDED libraries found" >&2; exit 1; }
    depends=$(printf '%s, ' "${dependencies[@]}")
    depends=${depends%, }
fi
cat <<EOF | gzip -n -9 > "$deb/usr/share/doc/hlas/changelog.gz"
hlas ($version) unstable; urgency=medium

  * Package the Linux desktop application.

 -- $maintainer  $(LC_ALL=C date -R)
EOF
installed_size=$(du -sk "$deb/usr" | cut -f1)
cat > "$deb/DEBIAN/control" <<EOF
Package: hlas
Version: $version
Architecture: amd64
Maintainer: $maintainer
Installed-Size: $installed_size
Depends: $depends
Suggests: gnome-shell-extension-appindicator | gnome-shell-extension-ubuntu-appindicators
Section: utils
Priority: optional
Homepage: https://hlas.dev
Description: Minimal desktop dictation with local and cloud engines
 Dictate into desktop applications using a keyboard shortcut.
 Local whisper.cpp transcription and optional cloud engines with your own keys.
EOF
# desktop-file-utils and hicolor-icon-theme register interest-noawait triggers
# for /usr/share/applications and /usr/share/icons/hicolor; no postinst needed.
dpkg-deb --build --root-owner-group "$deb" "$out/Hlas-linux-x64.deb"

artifacts=(Hlas-linux-x64.deb)
if [[ -z ${APPIMAGETOOL:-} ]]; then
    echo "APPIMAGETOOL is not set; skipping AppImage (no tools are downloaded locally)."
else
    # Published asset digests: AppImage/appimagetool 1.9.1 and
    # AppImage/type2-runtime 20251108 (releases/expanded_assets/<tag>).
    # Pass a runtime explicitly: appimagetool otherwise downloads a moving one.
    : "${APPIMAGE_RUNTIME:?Set APPIMAGE_RUNTIME to the pinned runtime-x86_64 file}"
    appimagetool=$(realpath -- "$APPIMAGETOOL")
    runtime=$(realpath -- "$APPIMAGE_RUNTIME")
    printf '%s  %s\n' \
        ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0 "$appimagetool" \
        2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d "$runtime" \
        | sha256sum --check --strict
    appdir="$work/Hlas.AppDir"
    install -d -m 0755 "$appdir"
    cp -a "$deb/usr" "$appdir/usr"
    install -m 0644 "$deb/usr/share/applications/hlas.desktop" "$appdir/hlas.desktop"
    install -m 0644 "$deb/usr/share/icons/hicolor/scalable/apps/hlas.svg" "$appdir/hlas.svg"
    ln -s usr/bin/hlas "$appdir/AppRun"
    # Extract the tool into scratch space; FUSE is not required on CI runners.
    (cd "$work" && "$appimagetool" --appimage-extract >/dev/null)
    ARCH=x86_64 VERSION="$version" "$work/squashfs-root/AppRun" \
        --runtime-file "$runtime" --no-appstream "$appdir" "$out/Hlas-linux-x64.AppImage"
    artifacts+=(Hlas-linux-x64.AppImage)
fi
(cd "$out" && sha256sum "${artifacts[@]}" > Hlas-linux-SHA256SUMS.txt)
echo "Packages written to $out"
