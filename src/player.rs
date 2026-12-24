//! libmpv, rendered in software into BGRA images. All unsafe code lives here.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use futures::channel::mpsc::{Receiver as UiReceiver, Sender as UiSender, channel};
use gpui::RenderImage;
use libmpv2_sys::*;

#[derive(Clone, Copy)]
struct Handle(*mut mpv_handle);
// The mpv client API is thread-safe; only mpv_wait_event is limited to one thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

#[derive(Clone, Default)]
pub struct State {
    pub time: f64,
    pub paused: bool,
    /// Display size of the video, 0 until known.
    pub width: f64,
    pub height: f64,
    pub error: Option<String>,
    /// The player's clock is this much ahead, see `join`.
    lead: f64,
}

#[derive(Default)]
struct Seeks {
    running_since: Option<Instant>,
    /// Newest seek asked for while another one was running.
    next: Option<(f64, bool)>,
    /// When and where to the newest seek was asked for, on the timeline.
    last: Option<(Instant, f64)>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    seeks: Mutex<Seeks>,
    frame: Mutex<Option<Arc<RenderImage>>>,
    size: Mutex<(usize, usize)>,
    quit: AtomicBool,
    rendered: AtomicU64,
    replaced: AtomicU64,
    render_us: AtomicU64,
}

pub struct Player {
    mpv: Handle,
    shared: Arc<Shared>,
    wake_render: SyncSender<()>,
    ui: UiSender<()>,
    threads: Vec<JoinHandle<()>>,
}

impl Player {
    /// The receiver gets a message whenever the UI should redraw.
    pub fn new() -> Result<(Self, UiReceiver<()>), String> {
        let mpv = unsafe {
            // mpv refuses to start with a decimal comma.
            libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr());
            Handle(mpv_create())
        };
        if mpv.0.is_null() {
            return Err("mpv_create failed".into());
        }
        let shared = Arc::new(Shared::default());
        let (wake_render, render_rx) = sync_channel(1);
        let (ui_tx, ui_rx) = channel(1);
        // From here on Drop cleans up, also after an error.
        let mut player = Self {
            mpv,
            shared,
            wake_render,
            ui: ui_tx.clone(),
            threads: Vec::new(),
        };

        for (name, value) in [
            ("vo", "libmpv"),
            ("hwdec", "auto-copy-safe"),
            ("keep-open", "yes"),
            ("osd-level", "0"),
            // The software renderer can't rotate and aborts the program; see rotate().
            ("video-rotate", "no"),
        ] {
            let (name, value) = (cstr(name), cstr(value));
            check(unsafe { mpv_set_option_string(mpv.0, name.as_ptr(), value.as_ptr()) })?;
        }
        check(unsafe { mpv_initialize(mpv.0) })?;
        for (name, format) in [
            (c"time-pos", mpv_format_MPV_FORMAT_DOUBLE),
            (c"pause", mpv_format_MPV_FORMAT_FLAG),
            (c"dwidth", mpv_format_MPV_FORMAT_DOUBLE),
            (c"dheight", mpv_format_MPV_FORMAT_DOUBLE),
        ] {
            check(unsafe { mpv_observe_property(mpv.0, 0, name.as_ptr(), format) })?;
        }

        // The render context must exist before the file is loaded.
        let (ready_tx, ready_rx) = sync_channel(1);
        player.threads.push(std::thread::spawn({
            let (shared, ui, wake) = (
                player.shared.clone(),
                ui_tx.clone(),
                player.wake_render.clone(),
            );
            move || render_thread(mpv, &shared, wake, render_rx, ui, ready_tx)
        }));
        ready_rx.recv().map_err(|_| "render thread died")??;
        player.threads.push(std::thread::spawn({
            let shared = player.shared.clone();
            move || event_thread(mpv, &shared, ui_tx)
        }));

        Ok((player, ui_rx))
    }

    /// Shows `pieces` as one video, paused at `time`.
    pub fn load(&self, pieces: &[Piece], time: f64) {
        let (url, lead) = join(pieces);
        {
            let mut state = self.shared.state.lock().unwrap();
            (state.time, state.lead, state.error) = (time, lead, None);
        }
        *self.shared.seeks.lock().unwrap() = Seeks::default();
        self.set_paused(true);
        // Exact seeks begin decoding this much earlier.
        // ponytail: fails for keyframes further apart than this; use the real distance then.
        let early = if pieces.iter().any(|p| p.late) {
            "5"
        } else {
            "0"
        };
        command(self.mpv, &["set", "hr-seek-demuxer-offset", early]);
        command(self.mpv, &["set", "start", &format!("{:.6}", time + lead)]);
        command(self.mpv, &["loadfile", &url]);
    }

    /// Wakes the UI from another thread.
    pub fn waker(&self) -> UiSender<()> {
        self.ui.clone()
    }

    pub fn set_paused(&self, paused: bool) {
        command(
            self.mpv,
            &["set", "pause", if paused { "yes" } else { "no" }],
        );
    }

    /// One picture forwards or backwards; pauses.
    pub fn step(&self, forwards: bool) {
        command(
            self.mpv,
            &[if forwards {
                "frame-step"
            } else {
                "frame-back-step"
            }],
        );
    }

    pub fn state(&self) -> State {
        self.shared.state.lock().unwrap().clone()
    }

    /// Silent and endless; sound still runs, so sync can be measured.
    pub fn prepare_bench(&self) {
        command(self.mpv, &["set", "mute", "yes"]);
        command(self.mpv, &["set", "loop-file", "inf"]);
        self.set_paused(false);
    }

    /// Only the newest seek is kept while another one is running.
    pub fn seek(&self, time: f64, exact: bool) {
        let lead = self.state().lead;
        let mut seeks = self.shared.seeks.lock().unwrap();
        seeks.last = Some((Instant::now(), time));
        let time = time + lead;
        // The timeout covers a seek whose end was never reported.
        if seeks
            .running_since
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
        {
            seeks.next = Some((time, exact));
        } else {
            seeks.next = None;
            seeks.running_since = Some(Instant::now());
            send_seek(self.mpv, time, exact);
        }
    }

    /// Moves by some seconds. May be called as often as a held key repeats.
    pub fn jump(&self, by: f64, duration: f64) {
        let state = self.state();
        let last = self.shared.seeks.lock().unwrap().last;
        let from = match last.map(|(when, target)| (when.elapsed(), target)) {
            // Slow enough to see where it goes.
            Some((ago, _)) if ago < Duration::from_millis(150) => return,
            // The player may not have got there yet.
            Some((ago, target)) if ago < Duration::from_secs(1) => target,
            _ => state.time,
        };
        // There is no picture at the very end.
        self.seek((from + by).min(duration - 0.05).max(0.), true);
    }

    /// Size of the rendered picture in pixels; the width must be a multiple of 16.
    pub fn set_size(&self, width: usize, height: usize) {
        let mut size = self.shared.size.lock().unwrap();
        if *size != (width, height) {
            *size = (width, height);
            let _ = self.wake_render.try_send(());
        }
    }

    /// The newest frame, if there is one that wasn't taken yet.
    pub fn take_frame(&self) -> Option<Arc<RenderImage>> {
        self.shared.frame.lock().unwrap().take()
    }

    /// Blocks until mpv answers, so keep it off the UI thread.
    pub fn number(&self, name: &str) -> Option<f64> {
        number(self.mpv, name)
    }

    pub fn size(&self) -> (usize, usize) {
        *self.shared.size.lock().unwrap()
    }

    /// Frames rendered, frames replaced before the UI took them, total CPU time for rendering in µs.
    pub fn render_stats(&self) -> (u64, u64, u64) {
        let s = &self.shared;
        (
            s.rendered.load(Relaxed),
            s.replaced.load(Relaxed),
            s.render_us.load(Relaxed),
        )
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.shared.quit.store(true, Relaxed);
        let _ = self.wake_render.try_send(());
        unsafe { mpv_wakeup(self.mpv.0) };
        // The render thread frees its context, which must happen before the handle goes.
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        unsafe { mpv_terminate_destroy(self.mpv.0) };
    }
}

/// A part of a file, in the file's own times.
pub struct Piece {
    /// Absolute, so that no file name can look like a URL.
    pub path: String,
    pub start: f64,
    pub length: f64,
    /// Seeking in this kind of file ends at the keyframe after the wanted one.
    pub late: bool,
}

/// mpv's own format for playing pieces of files as one video, and how much later than asked
/// for everything is in it. "Late" pieces begin early, at the cost of the end of the piece
/// before, so that seeking finds their first keyframe.
fn join(pieces: &[Piece]) -> (String, f64) {
    let mut before = f64::INFINITY;
    let early: Vec<f64> = pieces
        .iter()
        .map(|piece| {
            let room = std::mem::replace(&mut before, piece.length) / 2.;
            if piece.late { room.min(0.3) } else { 0. }
        })
        .collect();
    let entries = pieces.iter().enumerate().map(|(i, piece)| {
        let start = piece.start - early[i];
        let length = piece.length + early[i] - early.get(i + 1).unwrap_or(&0.);
        // The length in bytes allows any character in the name.
        format!(
            "%{}%{},{start:.6},{length:.6}",
            piece.path.len(),
            piece.path
        )
    });
    let entries: Vec<_> = entries.collect();
    (
        format!("edl://{}", entries.join(";")),
        early.first().copied().unwrap_or(0.),
    )
}

fn cstr(s: &str) -> CString {
    CString::new(s).expect("no NUL bytes in mpv strings")
}

fn check(code: c_int) -> Result<(), String> {
    if code >= 0 {
        return Ok(());
    }
    let text = unsafe { CStr::from_ptr(mpv_error_string(code)) };
    Err(format!("mpv: {}", text.to_string_lossy()))
}

fn command(mpv: Handle, args: &[&str]) {
    let args: Vec<CString> = args.iter().map(|a| cstr(a)).collect();
    let mut pointers: Vec<*const c_char> = args.iter().map(|a| a.as_ptr()).collect();
    pointers.push(ptr::null());
    if let Err(e) = check(unsafe { mpv_command_async(mpv.0, 0, pointers.as_mut_ptr()) }) {
        eprintln!("{e}");
    }
}

fn number(mpv: Handle, name: &str) -> Option<f64> {
    let name = cstr(name);
    let mut value = 0f64;
    let result = unsafe {
        mpv_get_property(
            mpv.0,
            name.as_ptr(),
            mpv_format_MPV_FORMAT_DOUBLE,
            (&raw mut value).cast(),
        )
    };
    (result >= 0).then_some(value)
}

/// Turns phone videos upright with a filter.
fn rotate(mpv: Handle) {
    let degrees = number(mpv, "current-tracks/video/demux-rotation").unwrap_or(0.);
    let filter = match degrees as i64 {
        90 => "lavfi=[transpose=clock]",
        180 => "lavfi=[hflip,vflip]",
        270 => "lavfi=[transpose=cclock]",
        _ => "",
    };
    command(mpv, &["vf", "set", filter]);
}

fn send_seek(mpv: Handle, time: f64, exact: bool) {
    let mode = if exact {
        "absolute+exact"
    } else {
        "absolute+keyframes"
    };
    command(mpv, &["seek", &format!("{time:.6}"), mode]);
}

fn event_thread(mpv: Handle, shared: &Shared, mut ui: UiSender<()>) {
    while !shared.quit.load(Relaxed) {
        let event = unsafe { &*mpv_wait_event(mpv.0, -1.0) };
        #[allow(non_upper_case_globals)]
        match event.event_id {
            mpv_event_id_MPV_EVENT_SHUTDOWN => break,
            mpv_event_id_MPV_EVENT_PROPERTY_CHANGE => {
                let property = unsafe { &*event.data.cast::<mpv_event_property>() };
                let name = unsafe { CStr::from_ptr(property.name) };
                let mut state = shared.state.lock().unwrap();
                if property.data.is_null() {
                    // No file, or it is just being loaded.
                    continue;
                }
                unsafe {
                    match name.to_bytes() {
                        b"time-pos" => {
                            state.time = (*property.data.cast::<f64>() - state.lead).max(0.)
                        }
                        b"dwidth" => state.width = *property.data.cast(),
                        b"dheight" => state.height = *property.data.cast(),
                        b"pause" => state.paused = *property.data.cast::<c_int>() != 0,
                        _ => {}
                    }
                }
            }
            mpv_event_id_MPV_EVENT_END_FILE => {
                let end = unsafe { &*event.data.cast::<mpv_event_end_file>() };
                if let Err(e) = check(end.error) {
                    shared.state.lock().unwrap().error = Some(e);
                }
            }
            mpv_event_id_MPV_EVENT_FILE_LOADED => rotate(mpv),
            mpv_event_id_MPV_EVENT_PLAYBACK_RESTART => next_seek(mpv, shared),
            // A failed seek never restarts playback.
            mpv_event_id_MPV_EVENT_COMMAND_REPLY if event.error < 0 => next_seek(mpv, shared),
            _ => continue,
        }
        let _ = ui.try_send(());
    }
}

fn next_seek(mpv: Handle, shared: &Shared) {
    let mut seeks = shared.seeks.lock().unwrap();
    seeks.running_since = None;
    if let Some((time, exact)) = seeks.next.take() {
        seeks.running_since = Some(Instant::now());
        send_seek(mpv, time, exact);
    }
}

/// mpv calls this from its own threads, and calling mpv from here isn't allowed.
unsafe extern "C" fn on_update(wake: *mut c_void) {
    let wake = unsafe { &*wake.cast::<SyncSender<()>>() };
    let _ = wake.try_send(());
}

fn render_thread(
    mpv: Handle,
    shared: &Shared,
    wake: SyncSender<()>,
    wake_rx: Receiver<()>,
    mut ui: UiSender<()>,
    ready: SyncSender<Result<(), String>>,
) {
    let mut context = ptr::null_mut();
    let mut params = [
        param(
            mpv_render_param_type_MPV_RENDER_PARAM_API_TYPE,
            MPV_RENDER_API_TYPE_SW.as_ptr().cast_mut().cast(),
        ),
        param(
            mpv_render_param_type_MPV_RENDER_PARAM_INVALID,
            ptr::null_mut(),
        ),
    ];
    let created =
        check(unsafe { mpv_render_context_create(&mut context, mpv.0, params.as_mut_ptr()) });
    let failed = created.is_err();
    let _ = ready.send(created);
    if failed {
        return;
    }
    // `wake` outlives the context, which is freed at the end of this function.
    unsafe {
        mpv_render_context_set_update_callback(
            context,
            Some(on_update),
            (&raw const wake).cast_mut().cast(),
        )
    };

    let mut buffer = Vec::new();
    let mut last_size = (0, 0);
    while wake_rx.recv().is_ok() && !shared.quit.load(Relaxed) {
        let flags = unsafe { mpv_render_context_update(context) };
        let new_frame = flags & mpv_render_update_flag_MPV_RENDER_UPDATE_FRAME as u64 != 0;
        let size = *shared.size.lock().unwrap();
        if size.0 == 0 || size.1 == 0 || !(new_frame || size != last_size) {
            continue;
        }
        last_size = size;
        let Some((pixels, took)) = render(context, &mut buffer, size) else {
            continue;
        };
        let pixels = image::RgbaImage::from_raw(size.0 as u32, size.1 as u32, pixels)
            .expect("buffer has the size of the image");
        let image = Arc::new(RenderImage::new(vec![image::Frame::new(pixels)]));
        if shared.frame.lock().unwrap().replace(image).is_some() {
            shared.replaced.fetch_add(1, Relaxed);
        }
        shared.rendered.fetch_add(1, Relaxed);
        shared.render_us.fetch_add(took.as_micros() as u64, Relaxed);
        let _ = ui.try_send(());
    }
    unsafe { mpv_render_context_free(context) };
}

fn param(type_: mpv_render_param_type, data: *mut c_void) -> mpv_render_param {
    mpv_render_param { type_, data }
}

/// 64-byte aligned pixels, as mpv wants them.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Pixels16([u32; 16]);

fn render(
    context: *mut mpv_render_context,
    buffer: &mut Vec<Pixels16>,
    (width, height): (usize, usize),
) -> Option<(Vec<u8>, Duration)> {
    assert!(width.is_multiple_of(16));
    buffer.resize(width / 16 * height, Pixels16([0; 16]));
    let mut size = [width as c_int, height as c_int];
    let mut stride = width * 4;
    let mut params = [
        param(
            mpv_render_param_type_MPV_RENDER_PARAM_SW_SIZE,
            size.as_mut_ptr().cast(),
        ),
        param(
            mpv_render_param_type_MPV_RENDER_PARAM_SW_FORMAT,
            c"bgr0".as_ptr().cast_mut().cast(),
        ),
        param(
            mpv_render_param_type_MPV_RENDER_PARAM_SW_STRIDE,
            (&raw mut stride).cast(),
        ),
        param(
            mpv_render_param_type_MPV_RENDER_PARAM_SW_POINTER,
            buffer.as_mut_ptr().cast(),
        ),
        param(
            mpv_render_param_type_MPV_RENDER_PARAM_INVALID,
            ptr::null_mut(),
        ),
    ];
    // CPU time, because mpv sleeps in here until the frame is due.
    let start = thread_cpu_time();
    if let Err(e) = check(unsafe { mpv_render_context_render(context, params.as_mut_ptr()) }) {
        eprintln!("{e}");
        return None;
    }
    // The fourth byte is garbage; GPUI reads it as alpha.
    let mut pixels = Vec::with_capacity(stride * height);
    for block in buffer.iter_mut() {
        for pixel in &mut block.0 {
            *pixel |= u32::from_ne_bytes([0, 0, 0, 255]);
        }
        let bytes = unsafe { std::slice::from_raw_parts(block.0.as_ptr().cast::<u8>(), 64) };
        pixels.extend_from_slice(bytes);
    }
    Some((pixels, thread_cpu_time() - start))
}

/// Only `--bench` shows this.
#[cfg(windows)]
fn thread_cpu_time() -> Duration {
    Duration::ZERO
}

#[cfg(not(windows))]
fn thread_cpu_time() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_pieces() {
        let piece = |path: &str, start, length, late| Piece {
            path: path.into(),
            start,
            length,
            late,
        };
        let (url, lead) = join(&[piece("/a;,é", 0., 3., false), piece("/b", 6., 2., false)]);
        assert_eq!(
            (url.as_str(), lead),
            (
                "edl://%6%/a;,é,0.000000,3.000000;%2%/b,6.000000,2.000000",
                0.
            )
        );
        // Every join stays at the same time after the lead.
        let (url, lead) = join(&[piece("/a", 1.4, 3., true), piece("/b", 7.4, 2., true)]);
        assert_eq!(
            (url.as_str(), lead),
            ("edl://%2%/a,1.100000,3.000000;%2%/b,7.100000,2.300000", 0.3)
        );
    }
}
