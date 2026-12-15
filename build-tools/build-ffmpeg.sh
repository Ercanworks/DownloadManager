#!/bin/bash
# Builds the app's own small ffmpeg.exe and ffprobe.exe (LGPL, about 10 MB each instead of
# the 217 MB "full" builds) with only what Download Manager and yt-dlp use:
#   - remuxing HLS / MPEG-TS / MP4 / MKV / WebM without re-encoding (our HLS downloader,
#     yt-dlp's video+audio merge, yt-dlp's live HLS through ffmpeg)
#   - mp3 extraction (LAME) and the audio decoders it needs
#   - https through Windows' own TLS (Schannel), so ffprobe can read remote files
#
# Needs: Git Bash, MinGW-w64 gcc in C:\mingw64 (mingw32-make), and the sources in src/:
#   ffmpeg-<ver>.tar.xz (+ .asc, checked against https://ffmpeg.org/ffmpeg-devel.asc)
#   lame-3.100.tar.gz   (sha256 ddfe36cab873794038ae2c1210557ad34857a4b6bdc515785d1da9e175b1da1e)
#
# Usage: build-tools/build-ffmpeg.sh [work dir without spaces]
# The work dir must not contain spaces (libtool and ffmpeg's configure break on them).
# The results are copied to bin/.
set -euo pipefail

FFMPEG_VER=9.1
HERE="$(cd "$(dirname "$0")" && pwd)"
W="${1:-${TEMP:-/tmp}/dmbuild}"
W="$(cygpath -u "$W" 2>/dev/null || echo "$W")"
case "$W" in *' '*) echo "work dir must not contain spaces: $W" >&2; exit 1 ;; esac

mkdir -p "$W/src" "$W/prefix/lib" "$W/prefix/include/lame" "$W/tmp" "$W/shim"
# configure scripts call `make`; MinGW ships it as mingw32-make
printf '#!/bin/sh\nexec mingw32-make "$@"\n' > "$W/shim/make"
chmod +x "$W/shim/make"
export PATH="$W/shim:/c/mingw64/bin:$PATH"
export TMPDIR="$W/tmp" TEMP="$W/tmp" TMP="$W/tmp"

echo "ddfe36cab873794038ae2c1210557ad34857a4b6bdc515785d1da9e175b1da1e *$HERE/src/lame-3.100.tar.gz" | sha256sum -c -
cd "$W/src"
rm -rf "ffmpeg-$FFMPEG_VER" lame-3.100
tar xf "$HERE/src/ffmpeg-$FFMPEG_VER.tar.xz"
tar xf "$HERE/src/lame-3.100.tar.gz"

# LAME: static library only. `make install` fails on Git's "Program Files" path, so copy by hand.
cd "$W/src/lame-3.100"
./configure --host=x86_64-w64-mingw32 --prefix="$W/prefix" --disable-shared --enable-static \
    --disable-frontend --disable-decoder CFLAGS="-O2"
make -j"$(nproc)"
cp libmp3lame/.libs/libmp3lame.a "$W/prefix/lib/"
cp include/lame.h "$W/prefix/include/lame/"

cd "$W/src/ffmpeg-$FFMPEG_VER"
./configure \
    --prefix="$W/prefix" --arch=x86_64 --target-os=mingw64 --cc=gcc \
    --disable-everything --disable-autodetect --disable-doc --disable-debug --disable-ffplay \
    --disable-avdevice --disable-swscale --disable-x86asm \
    --enable-static --disable-shared --enable-w32threads --enable-network --enable-schannel \
    --enable-libmp3lame --enable-swresample \
    --enable-protocol=file,pipe,http,https,tcp,tls,crypto,data \
    --enable-demuxer=hls,mpegts,mov,matroska,mp3,aac,flac,ogg,wav,concat,ffmetadata,flv,avi \
    --enable-muxer=mp4,mov,ipod,matroska,webm,mp3,adts,mpegts,ffmetadata,ogg,opus,null \
    --enable-parser=h264,hevc,aac,aac_latm,mpegaudio,opus,vorbis,vp8,vp9,av1,ac3,flac \
    --enable-bsfs \
    --enable-decoder=aac,aac_latm,mp3,mp3float,opus,vorbis,flac,ac3,eac3,pcm_s16le,h264,hevc,vp9 \
    --enable-encoder=libmp3lame \
    --enable-filter=aresample,aformat,anull,abuffer,abuffersink,null,buffer,buffersink,format,atrim,trim \
    --extra-cflags="-I$W/prefix/include -O2" --extra-ldflags="-L$W/prefix/lib -static"
make -j"$(nproc)"

cp ffmpeg.exe ffprobe.exe "$HERE/../bin/"
ls -la "$HERE/../bin/ffmpeg.exe" "$HERE/../bin/ffprobe.exe"
