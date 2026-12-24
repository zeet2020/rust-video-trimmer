# Rust Video Trimmer

Cut and join videos without re-encoding: fast, and with no loss of quality. For Linux and Windows.

Open a video, mark a part with `A` and `B`, press `Delete` to remove it, and save the rest with `Ctrl+S`. `Ctrl+A` appends more files. Cuts begin at keyframes, because nothing is re-encoded.

## Built with

- [mpv](https://mpv.io) (libmpv) plays the preview.
- [FFmpeg](https://ffmpeg.org) finds keyframes, cuts and joins.
- [GPUI](https://github.com/zed-industries/gpui) draws the window.

## Build

On Ubuntu 24.04 or newer, with Rust installed:

```bash
sudo apt install libmpv-dev libxkbcommon-x11-dev ffmpeg
cargo run --release -- video.mp4
```

Packages: `cargo deb` (needs [cargo-deb](https://github.com/kornelski/cargo-deb)), `packaging/appimage.sh`, and on Windows `packaging/windows.sh`. GitHub builds all three on every push, see the Actions tab.

## Licence

[GPL-3.0-or-later](LICENSE). The AppImage and the Windows installer contain mpv and FFmpeg, which have their own licences (GPL).
