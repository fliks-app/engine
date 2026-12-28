#!/usr/bin/env bash
# Builds the tools pack of one platform into <out>/tools: ffmpeg, ffprobe, fpcalc, mkvmerge and
# mkvpropedit with their licences, from the pinned downloads of pins.env.
# Usage: build.sh darwin-arm64|windows-x64|windows-arm64 <out>
# windows-arm64 runs in MSYS2 CLANGARM64: neither chromaprint nor MKVToolNix releases that build.
set -euo pipefail
name="${1:?platform}"; out="${2:?out dir}"
here="$(cd "$(dirname "$0")" && pwd)"
. "$here/pins.env"
. "$here/../karaoke-pack/pins.env" # FFMPEG_VERSION and FFMPEG_SHA256, the source fpcalc is linked to
key="$(echo "$name" | tr 'a-z-' 'A-Z_')"
pin() { local v="${1}_${key}"; echo "${!v}"; }
dest="$out/tools"; work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$dest/licenses"

fetch() { # url sha256 file
  curl --proto '=https' --tlsv1.2 -fsSL -o "$work/$3" "$1"
  local got; got="$( (sha256sum "$work/$3" 2>/dev/null || shasum -a 256 "$work/$3") | cut -d' ' -f1)"
  [ "$got" = "$2" ] || { echo "sha256 of $1 is $got, pinned $2" >&2; exit 1; }
}
unzip_py() { python3 -I -c 'import sys,zipfile; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])' "$1" "$2"; }
# Copies the first directory holding `$2` under `$1` into `$3`.
copy_dir_of() { local f; f="$(find "$1" -name "$2" -type f | head -1)"; [ -n "$f" ] || { echo "$2 not found" >&2; exit 1; }; cp -R "$(dirname "$f")/." "$3/"; }

jf="https://github.com/jellyfin/jellyfin-ffmpeg/releases/download/v${JELLYFIN_FFMPEG_VERSION}/jellyfin-ffmpeg_${JELLYFIN_FFMPEG_VERSION}_portable_"
cp_url="https://github.com/acoustid/chromaprint/releases/download/v${CHROMAPRINT_VERSION}/chromaprint-fpcalc-${CHROMAPRINT_VERSION}-"
mkv="https://mkvtoolnix.download"
fpcalc_src="https://github.com/acoustid/chromaprint/releases/tag/v${CHROMAPRINT_VERSION}"
mkv_src="https://mkvtoolnix.download/source.html"
case "$name" in
  darwin-arm64)
    fetch "${jf}macarm64-gpl.tar.xz" "$(pin JELLYFIN_FFMPEG_SHA256)" ff.tar.xz
    mkdir "$work/ff" && tar -xJf "$work/ff.tar.xz" -C "$work/ff"
    copy_dir_of "$work/ff" ffmpeg "$dest"
    fetch "${cp_url}macos-arm64.tar.gz" "$(pin CHROMAPRINT_SHA256)" cp.tar.gz
    mkdir "$work/cp" && tar -xzf "$work/cp.tar.gz" -C "$work/cp"
    cp "$(find "$work/cp" -name fpcalc -type f | head -1)" "$dest/"
    fetch "$mkv/macos/releases/${MKVTOOLNIX_VERSION}/MKVToolNix-${MKVTOOLNIX_VERSION}-1-arm64.dmg" "$(pin MKVTOOLNIX_SHA256)" mkv.dmg
    mnt="$work/mnt"; mkdir "$mnt"
    hdiutil attach -nobrowse -readonly -mountpoint "$mnt" "$work/mkv.dmg" >/dev/null
    for t in mkvmerge mkvpropedit; do cp "$(find "$mnt" -path '*Contents/MacOS/*' -name "$t" -type f | head -1)" "$dest/"; done
    # The macOS build links Qt from @executable_path/libs.
    cp -R "$(dirname "$(find "$mnt" -path '*Contents/MacOS/*' -name mkvmerge -type f | head -1)")/libs" "$dest/"
    hdiutil detach "$mnt" >/dev/null
    ;;
  windows-x64)
    fetch "${jf}win64-clang-gpl.zip" "$(pin JELLYFIN_FFMPEG_SHA256)" ff.zip
    unzip_py "$work/ff.zip" "$work/ff"
    copy_dir_of "$work/ff" ffmpeg.exe "$dest"
    fetch "${cp_url}windows-x86_64.zip" "$(pin CHROMAPRINT_SHA256)" cp.zip
    unzip_py "$work/cp.zip" "$work/cp"
    cp "$(find "$work/cp" -name fpcalc.exe -type f | head -1)" "$dest/"
    fetch "$mkv/windows/releases/${MKVTOOLNIX_VERSION}/mkvtoolnix-64-bit-${MKVTOOLNIX_VERSION}.zip" "$(pin MKVTOOLNIX_SHA256)" mkv.zip
    unzip_py "$work/mkv.zip" "$work/mkv"
    for t in mkvmerge mkvpropedit; do cp "$(find "$work/mkv" -name "$t.exe" -type f | head -1)" "$dest/"; done
    ;;
  windows-arm64)
    fetch "${jf}winarm64-clang-gpl.zip" "$(pin JELLYFIN_FFMPEG_SHA256)" ff.zip
    unzip -q "$work/ff.zip" -d "$work/ff"
    copy_dir_of "$work/ff" ffmpeg.exe "$dest"

    fetch "https://github.com/FFmpeg/FFmpeg/archive/refs/tags/n$FFMPEG_VERSION.tar.gz" "$FFMPEG_SHA256" ffmpeg.tgz
    fetch "https://github.com/acoustid/chromaprint/releases/download/v${CHROMAPRINT_VERSION}/chromaprint-${CHROMAPRINT_VERSION}.tar.gz" "$CHROMAPRINT_SOURCE_SHA256" chromaprint.tgz
    tar -xzf "$work/ffmpeg.tgz" -C "$work"
    tar -xzf "$work/chromaprint.tgz" -C "$work"
    # Decoding only: fpcalc reads audio and writes nothing.
    (cd "$work/FFmpeg-n$FFMPEG_VERSION" && ./configure --prefix="$work/deps" --cc=clang --enable-static --disable-shared \
      --disable-programs --disable-doc --disable-debug --disable-network --disable-autodetect \
      --disable-avdevice --disable-avfilter --disable-swscale --disable-encoders --disable-muxers >/dev/null &&
      make -j"$(nproc)" install >/dev/null)
    cmake -S "$work/chromaprint-${CHROMAPRINT_VERSION}" -B "$work/cp" -G Ninja -DCMAKE_BUILD_TYPE=Release \
      -DBUILD_SHARED_LIBS=OFF -DBUILD_TOOLS=ON -DFFT_LIB=kissfft -DFFMPEG_ROOT="$work/deps" \
      -DCMAKE_EXE_LINKER_FLAGS=-static
    cmake --build "$work/cp"
    cp "$(find "$work/cp" -name fpcalc.exe -type f | head -1)" "$dest/"

    mkdir "$work/mkv"
    while read -r p sha; do
      [ -n "$p" ] || continue
      fetch "https://repo.msys2.org/mingw/clangarm64/mingw-w64-clang-aarch64-$p-any.pkg.tar.zst" "$sha" mkv.pkg.tar.zst
      tar --zstd -xf "$work/mkv.pkg.tar.zst" -C "$work/mkv"
    done <<<"$MKVTOOLNIX_WINDOWS_ARM64_PACKAGES"
    root="$work/mkv/clangarm64"
    cp "$root/bin/mkvmerge.exe" "$root/bin/mkvpropedit.exe" "$dest/"
    # The DLLs they load, all from the pinned packages.
    for d in $(PATH="$root/bin:$PATH" ntldd -R "$root/bin/mkvmerge.exe" "$root/bin/mkvpropedit.exe" |
      tr '\\' '/' | grep -oi '[^ ]*/clangarm64/bin/[^ ]*\.dll' | sort -u); do
      cp "$root/bin/$(basename "$d")" "$dest/"
    done
    cp -R "$root/share/licenses/." "$dest/licenses/"
    # Only Windows on PATH, so a DLL missing from the pack is not found in MSYS2.
    for t in ffmpeg:-version ffprobe:-version fpcalc:-version mkvmerge:--version mkvpropedit:--version; do
      PATH=/c/Windows/System32 "$dest/${t%:*}.exe" "${t#*:}" >/dev/null || { echo "${t%:*} does not run" >&2; exit 1; }
    done
    mkv_src="https://packages.msys2.org/base/mingw-w64-mkvtoolnix"
    ;;
  *) echo "unknown platform $name" >&2; exit 2 ;;
esac

# The licences ship next to the binaries; the sources are the pinned releases above.
find "$work" -maxdepth 4 \( -iname 'COPYING*' -o -iname 'LICENSE*' \) -type f -exec cp -n {} "$dest/licenses/" \; || true
cat > "$dest/SOURCE" <<TXT
ffmpeg, ffprobe: jellyfin-ffmpeg ${JELLYFIN_FFMPEG_VERSION} (GPL), https://github.com/jellyfin/jellyfin-ffmpeg/releases/tag/v${JELLYFIN_FFMPEG_VERSION}
fpcalc: chromaprint ${CHROMAPRINT_VERSION} (LGPL-2.1+ / MIT), ${fpcalc_src}
mkvmerge, mkvpropedit: MKVToolNix ${MKVTOOLNIX_VERSION} (GPL-2.0), ${mkv_src}
TXT
