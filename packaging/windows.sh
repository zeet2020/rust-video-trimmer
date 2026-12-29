#!/bin/bash
# Builds target/windows/Rust_Video_Trimmer-<version>-setup.exe with libmpv and ffmpeg.
# Runs on Windows in Git Bash. Needs Rust for MSVC, LLVM, 7-Zip and Inno Setup 6.
set -euo pipefail
cd "$(dirname "$0")/.."
work=target/windows app=target/windows/app
rm -rf "$app"
mkdir -p "$app"

fetch() { # file, SHA-256, address
    [ -s "$work/$1" ] || curl -fL --retry 3 -o "$work/$1" "$3"
    echo "$2  $work/$1" | sha256sum -c
}
fetch mpv.zip b99e0d183024ae479d1b36a93fa262c0297dfb025b99715b98da377ffb6c2913 \
    https://github.com/mpv-player/mpv/releases/download/v0.42.0/libmpv-v0.42.0-x86_64-w64-mingw32-gpl.zip
fetch ffmpeg.7z a0c715acca3839bfd203e600a7775b83cfe3ff928a4eceb9ca54f2982365901c \
    https://github.com/GyanD/codexffmpeg/releases/download/8.0.1/ffmpeg-8.0.1-essentials_build.7z
7z x -y -o"$work/mpv" "$work/mpv.zip" > /dev/null
7z e -y -o"$app" "$work/ffmpeg.7z" ffmpeg-8.0.1-essentials_build/bin/{ffmpeg,ffprobe}.exe > /dev/null
cp "$work/mpv/libmpv-2.dll" LICENSE assets/Barlow-OFL.txt "$app/"

# Microsoft's linker needs its own kind of import library.
{ echo "LIBRARY libmpv-2.dll"; echo EXPORTS; grep -ohE '\bmpv_[a-z0-9_]+\(' "$work"/mpv/include/mpv/*.h | tr -d '(' | sort -u; } > "$work/mpv.def"
llvm-lib -def:"$work/mpv.def" -out:"$work/mpv.lib" -machine:x64

cargo build --release
cp target/release/rust_video_trimmer.exe "$app/rust-video-trimmer.exe"
VERSION=$(cargo pkgid | sed 's/.*[#@]//') "/c/Program Files (x86)/Inno Setup 6/ISCC.exe" packaging/windows.iss
ls -lh "$work"/*-setup.exe
