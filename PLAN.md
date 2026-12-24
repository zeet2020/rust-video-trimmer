# Rust Video Trimmer: native lossless video cutter (GPUI + libmpv + ffmpeg)

For the agent that builds this. Everything you need is here; you don't have the earlier conversation.

## Goal

A fast native app in the spirit of [LosslessCut](https://github.com/mifi/lossless-cut): open a video, scrub, mark segments, export them without re-encoding.

**This plan covers a prototype.** It must answer one question first: *can GPUI show video from libmpv smoothly enough for a cutting tool?* If not, stop and tell the user before building anything else.

Reasons for going native: a webview's `<video>` has no real frame stepping, supports different codecs on each system, and on this machine freezes on some files.

## Architecture

| Job | Tool |
|---|---|
| Window, timeline, buttons, shortcuts | GPUI |
| Preview: decoding, sound, sync, seeking, frame step | libmpv, inside the app |
| File info, keyframes | `ffprobe`, separate process |
| Cutting and merging | `ffmpeg`, separate process |

Don't link FFmpeg's libraries. Don't write a player. Don't use ffplay.

## Checked facts (2026-12-23)

Machine: Ubuntu 26.04, X11 (Cinnamon), 16 threads, 31 GB RAM, NVIDIA GTX 970 (driver 580). About 62 GB free disk.

Installed: Rust 1.100, clang 21, cmake, libmpv 0.41 with headers (client API 2.5), ffmpeg/ffprobe, Vulkan, Wayland, xcb and xkbcommon headers.

Crates:
- `gpui` 0.3.0 and `gpui_platform` 0.3.0. An app starts with `gpui_platform::application()`; see `examples/hello_world.rs` in the gpui crate.
- `gpui-component` 1.1.0 has ready-made widgets. Check that it accepts gpui 0.3.0 before using it. Not needed for milestone 1.
- `libmpv2` 7.0.1: safe wrapper for commands, properties and events. **Its render API only supports OpenGL.** Software rendering needs the raw functions in `libmpv2-sys` 4.0.1.
- `mpv-engine` 0.2.1 and `mpv-wgpu-player` 0.1.0 render mpv into a wgpu texture. Very new. Not evaluated.

GPUI limits that shape the design:
- `Window::paint_surface` and the `surface()` element are macOS only. On Linux and Windows there was no public way found to give GPUI your own GPU texture.
- `Window::paint_image` takes an `Arc<RenderImage>` in **BGRA**. Each `RenderImage::new` gets a new ID and a new upload, so call `drop_image` on the previous frame or GPU memory keeps growing.

## Milestone 1: video in a GPUI window (go / no-go)

One window, one file from the command line, play/pause with space, a bar to scrub.

**Route A, try first: software rendering.**
1. Create mpv with `vo=libmpv` and `hwdec=auto-copy-safe`. Call `setlocale(LC_NUMERIC, "C")` first; mpv refuses to start otherwise.
2. Create a render context with API type `sw`.
3. In mpv's update callback only wake the UI. Never call mpv from inside that callback.
4. Render into a buffer **the size of the video area on screen, not of the file**. mpv scales, so 4K files don't cost 4K uploads.
5. Use format `bgr0`. mpv wants the stride and pointer to be multiples of 64, but `RenderImage` has no row padding, so use a render width that is a multiple of 16. The fourth byte isn't alpha, so set it to 255 or the picture may be transparent.
6. Wrap it in a `RenderImage`, paint it, drop the previous one.
7. Render on a separate thread, keep only the newest frame, and never block the UI thread.

The screen is 2560×1440, so maximised at 60 fps means about 885 MB/s per copy. If A fails only when maximised, try a capped render size (GPUI scales it up) before Route B.

**Route B, if A is too slow:** let mpv draw into a native child window (`wid` option) placed over the video area. Fast, but nothing can be drawn on top of the video, and it doesn't work on Wayland. gpui's own `examples/native_view.rs` is macOS only, so on X11 you'd have to create the child window yourself with x11rb, using the parent's raw window handle.

**Route C:** share GPU textures, which means patching GPUI. Don't start this without asking the user.

**Measure in a release build, windowed and maximised:**

| Check | Target |
|---|---|
| 1080p at 60 fps | under 1% dropped frames over 60 s |
| 4K at 30 fps | under 1% dropped frames over 60 s |
| Scrubbing | new picture within 100 ms (H.264, 2 s between keyframes) |
| Memory | flat over 5 minutes of playback |
| Sound sync | mpv's `avsync` stays within ±40 ms |

Read `frame-drop-count`, `decoder-frame-drop-count` and `avsync` from mpv, **and** count frames GPUI really painted: mpv can't see frames lost after it hands them over.

The GTX 970 has no full hardware decode for HEVC or AV1, so those decode on the CPU. Report them separately from H.264.

These targets are proposals. **Report the numbers to the user and wait for a decision before milestone 2.**

## Milestone 2: cutting (built 2026-12-23)

The user chose an Avidemux-style interface instead of LosslessCut's segment list: one timeline, mark A and B, delete that part, save what is left as one file. "Save A-B" saves only the selection.

- **The timeline is the result** (changed 2026-12-24, as in Avidemux). `Edit` in `timeline.rs` holds a list of clips; append adds to it, delete splits it, undo restores the previous list. Saving writes exactly this list.
- **The player shows the clips as one video** through mpv's `edl://` format, in which every piece has a file, start and length. Checked picture by picture at the joins for MP4 and MKV.
- **MPEG-TS seeks land one keyframe late**, also without joining. So those pieces begin 0.3 s early in the player (the piece before ends 0.3 s early, only in the preview), and exact seeks start decoding 5 s early.
- **What follows a cut must start at a keyframe.** Deleting moves B back to one; the timeline shows in orange what will stay, and the message says how long it is. Without a keyframe between A and B, deleting is refused. B within 0.1 s of the end means the end, because the last picture begins a bit before it.
- **"Save A-B" and picking begin at the keyframe before A**, and the message says how much earlier that is.
- **Cutting:** seek 0.3 s before the keyframe, then drop every packet before it with the `noise` bitstream filter (`drop=lt(pts*tb,...)`). A plain `-ss <keyframe>` is wrong: MKV starts one keyframe too early, MPEG-TS one too late, and open-GOP HEVC leaves pictures that can't be decoded. `-avoid_negative_ts make_zero` is needed for joining.
- **Joining:** concat demuxer. Everything is written to a hidden folder next to the target and renamed at the end. The source file is never overwritten.
- **Joining:** the user wanted both parts of one video and separate files. `Ctrl+A` appends files to the end. `C` picks A-B as a clip, and `J` keeps only the picked clips, in the order they were picked. The list on the right reorders and removes clips.
- **Files must match to be joined** (`Info::mismatch`): codec, size, pixel format, rotation, HDR, sound format and number of tracks. H.265 and others must also have identical decoder setup: ffmpeg joins them without any warning, but the picture is destroyed. H.264 with different settings is fine (tested).
- **Dropping files:** on the video opens them, on the timeline or clip list appends them. GPUI reads only the first 4 KB of dropped names on X11, about 40 files.
- **Output format** (menu next to Save): same as source, MP4, MKV, MOV or TS, without re-encoding. An ending typed in the save dialog wins. Text subtitles are converted between MP4/MOV and MKV, and rewritten from MP4 to MP4, because copied ones move to a wrong time after a cut. MPEG-TS takes tracks it can't hold without an error (ProRes, text subtitles, rotation), so the first result is compared with the source and refused.
- **Rotated videos:** mpv's software renderer aborts the program on them, so `video-rotate=no` and a `transpose` filter are used.

Known limits:
- If A isn't at a keyframe, a few pictures after A can remain at the join, and sound has a gap of up to about 0.1 s there.
- MPEG-TS: the preview leaves out the last 0.3 s before a join (the saved file has it), and seeking is wrong if keyframes are more than 5 s apart.
- Wayland (tried 2026-12-24 in a nested `muffin --wayland`): playing, seeking, dropping files and the save dialog work. The app draws its own title bar and resize edges on compositors that leave them to it (GNOME, Cinnamon). Muffin sends wrong drop coordinates (checked with `WAYLAND_DEBUG=1`), so there a drop on the timeline opens instead of appending. Not tried on GNOME, KDE or Sway.
- The timeline has no zoom. Long files need the keyframe and frame buttons for precision.
- Keyframes are found by reading the whole file, which takes a while for big ones.
- AVI files don't say when their pictures are shown, so no keyframes are found and cuts can only begin at the start of the file. The program says so after opening one.

## Not in the prototype

Smart cut, waveform, thumbnails, project files, track selection, translations, settings, macOS, compatibility with LosslessCut projects. Don't add hooks for them.

## Code

Start with one crate and few files:

```
src/main.rs      app start, window, shortcuts
src/player.rs    mpv: all unsafe code lives here
src/timeline.rs  timeline element
src/ffmpeg.rs    ffprobe and ffmpeg processes
```

- Pass arguments to processes as a list, never through a shell. File names can contain spaces, `#`, `?`, quotes, or start with `-`.
- The render context must be freed before the mpv handle.
- Unit-test the pure parts: finding keyframes, building ffmpeg arguments, parsing progress.
- One integration test: make a clip, cut it, check duration and codec with `ffprobe`, and decode the result to check for errors.

## Packages

`.github/workflows/packages.yml` runs the tests and builds all three. The version comes from `Cargo.toml`; tag releases `v0.1.0` and so on.

- **`.deb`:** `cargo deb`, set up in `Cargo.toml`. Built on Ubuntu 24.04, because a build on 26.04 needs its newer glibc. It depends on the system's libmpv and ffmpeg.
- **AppImage:** `packaging/appimage.sh` builds `target/Rust_Video_Trimmer-<version>-x86_64.AppImage` with libmpv, the ffmpeg and ffprobe from the building machine, and glibc. `AppRun` uses the bundled glibc only if the machine's own is older. Tested in a clean Ubuntu 22.04 (software rendering).
- **Windows:** `packaging/windows.sh` makes an installer with Inno Setup. It downloads mpv's own libmpv build and gyan.dev's ffmpeg, both with a fixed version and checksum. It has to run on Windows, because GPUI compiles its shaders with `fxc.exe`. The installer isn't signed, so Windows warns about it.

## Test clips

Make them; don't rely on files elsewhere:

```bash
mkdir -p testdata && cd testdata
g() { ffmpeg -v error -y -f lavfi -i "testsrc2=s=$1:r=$2:d=$3" -f lavfi -i "sine=d=$3" -shortest "${@:4}"; }
g 1920x1080 60 70 -c:v libx264 -preset veryfast -g 120 -pix_fmt yuv420p -c:a aac 1080p60.mp4
g 3840x2160 30 70 -c:v libx264 -preset veryfast -g 60 -pix_fmt yuv420p -c:a aac 4k30.mp4
g 1280x720 25 20 -c:v libx265 -preset fast -x265-params keyint=50 -pix_fmt yuv420p10le -tag:v hvc1 -c:a aac hevc10.mp4
g 1280x720 25 20 -c:v libsvtav1 -preset 10 -g 50 -c:a aac av1.mkv
g 1280x720 25 20 -c:v prores -c:a pcm_s16le prores.mov
cp hevc10.mp4 'odd #1? name.mp4'
```

Keep `testdata/` out of git. `testsrc2` is easy to decode, so also test a real camera file or film: ask the user for one.

## Lessons from the earlier Wails port

- **Check the picture, not only the clock.** One "fix" there made the time counter run while the video was solid green. Compare pixels or look at screenshots.
- **Test on the real screen (`DISPLAY=:0`) as well as in Xephyr.** Xephyr has no GPU acceleration, so performance numbers from it mean nothing.
- **Playing one file proves little.** Try MP4 with the index at the start and at the end, MKV, and a file over 2 GB.
- Existing port, for reference only: `~/Public/lossless_cut_wails`. **Don't change it.** It has uncommitted work.

## Licence: GPL-3.0-or-later (decided 2026-12-24)

The packages contain GPL builds of mpv and ffmpeg, and GPUI is Apache-2.0, which goes together with GPL 3 but not with `GPL-2.0-only`. LosslessCut is `GPL-2.0-only`, so **don't copy or translate its source**. Its behaviour, and ffmpeg options from ffmpeg's own documentation, are fine to use. This isn't legal advice.

## Working rules

- Commit or push only when the user asks.
- Smallest thing that works; no abstractions for later.
- Report results honestly, with numbers. Say what wasn't tested.
