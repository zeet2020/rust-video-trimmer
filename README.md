# Rust Video Trimmer

Cut and join videos without re-encoding: fast, and with no loss of quality. For Linux and Windows.

![Two videos on the timeline, with a part marked between A and B](assets/screenshot.png)

Open a video, mark a part with `A` and `B`, press `Delete` to remove it, and save the rest with `Ctrl+S`. `Ctrl+A` appends more files. Cuts begin at keyframes, because nothing is re-encoded.

## Known limits

- If A isn't at a keyframe, a few pictures after A can remain at the join, and the sound has a gap of up to about 0.1 s there.
- MPEG-TS: the preview leaves out the last 0.3 s before a join (the saved file has it), and seeking is wrong if keyframes are more than 5 s apart.
- AVI files don't say when their pictures are shown, so no keyframes are found and cuts can only begin at the start of the file. The program says so after opening one.
- Keyframes are found by reading the whole file, which takes a while for big ones.
- The timeline has no zoom. In long files, use the keyframe and frame buttons for precision.
- Wayland: tried only with Cinnamon's Muffin, not on GNOME, KDE or Sway. Muffin sends wrong drop positions, so files dropped on the timeline are opened instead of appended.

## Built with

- [mpv](https://mpv.io) (libmpv) plays the preview.
- [FFmpeg](https://ffmpeg.org) finds keyframes, cuts and joins.
- [GPUI](https://github.com/zed-industries/gpui) draws the window.
- [Barlow](https://github.com/jpt/barlow) is the typeface.

## Build

On Ubuntu 24.04 or newer, with Rust installed:

```bash
sudo apt install libmpv-dev libxkbcommon-x11-dev ffmpeg
cargo run --release -- video.mp4
```

Packages: `cargo deb` (needs [cargo-deb](https://github.com/kornelski/cargo-deb)), `packaging/appimage.sh`, and on Windows `packaging/windows.sh`. GitHub builds all three on every push, see the Actions tab.

## Licence

[GPL-3.0-or-later](LICENSE). The AppImage and the Windows installer contain mpv and FFmpeg, which have their own licences (GPL). The typeface is under the [SIL Open Font License](assets/Barlow-OFL.txt).
