#!/bin/bash
# Builds target/Rust_Video_Trimmer-<version>-x86_64.AppImage with libmpv, ffmpeg and all their libraries.
# The libraries come from this machine, and so does glibc, for machines with an older one.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release
version=$(cargo pkgid | sed 's/.*[#@]//')
dir=target/AppDir out=target/Rust_Video_Trimmer-$version-x86_64.AppImage
runtime=target/appimage-runtime-20251108
rm -rf "$dir"
mkdir -p "$dir"/{bin,lib,base,glibc}

cp target/release/rust_video_trimmer "$dir/bin/app.bin"
cp "$(command -v ffmpeg)" "$dir/bin/ffmpeg.bin"
cp "$(command -v ffprobe)" "$dir/bin/ffprobe.bin"
strip "$dir"/bin/app.bin

vulkan=$(ldconfig -p | awk '/libvulkan.so.1 .*x86-64/{print $NF; exit}')
{ echo "$vulkan"; for file in "$dir"/bin/*.bin "$vulkan"; do ldd "$file" | awk '/=> \//{print $3}'; done; } |
    sort -u | while read -r lib; do
    case $(basename "$lib") in
        ld-linux*|libc.so.*|libm.so.*|libmvec.so.*|libdl.so.*|librt.so.*|libpthread.so.*|libresolv.so.*|libutil.so.*|libanl.so.*)
            to=glibc ;;
        # The graphics driver of the other machine uses these too, so the newer ones must win.
        libstdc++*|libgcc_s*|libvulkan*|libwayland*|libdrm*|libgbm*|libGL*|libEGL*|libX*|libxcb*|libxkb*|libxshm*|libz.*|libzstd*|libexpat*|libffi*|libelf*|libudev*|libsystemd*|libcap.*|libva*|libvdpau*)
            to=base ;;
        *) to=lib ;;
    esac
    cp -L "$lib" "$dir/$to/"
done
cp -L /lib64/ld-linux-x86-64.so.2 "$dir/glibc/"
bundled=$(ldd --version | head -1 | grep -o '[0-9.]*$')

for name in ffmpeg ffprobe; do
    cat > "$dir/bin/$name" <<'EOF'
#!/bin/sh
exec "$LC_LOADER" --library-path "$LC_LIBRARIES" "$0.bin" "$@"
EOF
done
cat > "$dir/AppRun" <<EOF
#!/bin/sh
bundled=$bundled
EOF
cat >> "$dir/AppRun" <<'EOF'
here=$(dirname "$(readlink -f "$0")")
system=/usr/lib/x86_64-linux-gnu:/usr/lib64:/usr/lib
LC_LOADER=/lib64/ld-linux-x86-64.so.2
host=$("$LC_LOADER" --version 2>/dev/null | sed -n '1s/.*version \([0-9]*\.[0-9]*\).*/\1/p')
if [ -n "$host" ] && [ "$(printf '%s\n' "$bundled" "$host" | sort -V | head -1)" = "$bundled" ]; then
    LC_LIBRARIES=$here/lib:$system:$here/base
else
    LC_LOADER=$here/glibc/ld-linux-x86-64.so.2
    LC_LIBRARIES=$here/glibc:$here/base:$here/lib:$system
fi
export LC_LOADER LC_LIBRARIES PATH="$here/bin:$PATH"
exec "$LC_LOADER" --library-path "$LC_LIBRARIES" "$here/bin/app.bin" "$@"
EOF
chmod +x "$dir"/AppRun "$dir"/bin/*

cp packaging/rust-video-trimmer.{desktop,svg} LICENSE assets/Barlow-OFL.txt "$dir/"
ln -s rust-video-trimmer.svg "$dir/.DirIcon"

[ -s $runtime ] || curl -fL --retry 2 -o $runtime \
    https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64
echo "2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d  $runtime" | sha256sum -c
rm -f target/app.squashfs
mksquashfs "$dir" target/app.squashfs -root-owned -noappend -comp zstd -quiet -no-progress
cat $runtime target/app.squashfs > "$out"
rm target/app.squashfs
chmod +x "$out"
ls -lh "$out"
