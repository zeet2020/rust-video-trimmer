// Without this Windows opens a console next to the window.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

mod ffmpeg;
mod icons;
mod player;
mod theme;
mod timeline;

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use futures::StreamExt;
use gpui::{
    App, Bounds, Context, Corners, Decorations, ExternalPaths, FocusHandle, KeyBinding,
    MouseButton, MouseMoveEvent, PathPromptOptions, Pixels, RenderImage, SharedString,
    TitlebarOptions, Window, WindowBounds, WindowOptions, actions, canvas, div, point, prelude::*,
    px, relative, rgb, size, svg,
};
use player::Player;
use theme::*;
use timeline::{Edit, Keys};

actions!(
    cutter,
    [
        TogglePause,
        Open,
        StepBack,
        StepForward,
        KeyBack,
        KeyForward,
        JumpBack,
        JumpForward,
        SetA,
        SetB,
        Delete,
        Undo,
        Save,
        SaveSelection,
        Cancel,
        Pick,
        JoinPicks,
        Append
    ]
);

/// Seconds.
const JUMP: f64 = 30.;

/// File endings and what the menu calls them. The first keeps the one of the first video.
const CONTAINERS: [(&str, &str); 5] = [
    ("", "Same as source"),
    ("mp4", "MP4"),
    ("mkv", "MKV"),
    ("mov", "MOV"),
    ("ts", "TS"),
];

/// What the UI really painted, for `--bench`.
#[derive(Default)]
struct Painted {
    frames: AtomicU64,
    seek_sent: Mutex<Option<Instant>>,
    seek_ms: Mutex<Vec<f64>>,
}

/// A file in use. A thread fills `keys` and stops when `stop` is set.
struct Media {
    info: ffmpeg::Info,
    keys: Mutex<Keys>,
    /// Why keyframes are missing, until it has been shown.
    problem: Mutex<Option<String>>,
    stop: AtomicBool,
}

type Saving = Rc<RefCell<Option<(Arc<ffmpeg::Job>, JoinHandle<()>)>>>;

struct Cutter {
    player: Arc<Player>,
    painted: Arc<Painted>,
    focus: FocusHandle,
    files: HashMap<PathBuf, Arc<Media>>,
    edit: Edit,
    /// Index into `CONTAINERS`.
    container: usize,
    container_menu: bool,
    saving: Saving,
    message: String,
    frame: Option<Arc<RenderImage>>,
    bar: Rc<Cell<Bounds<Pixels>>>,
    /// Position under the mouse while scrubbing.
    dragging: Option<f64>,
    /// Repeats a jump while its button is held; dropping it stops that.
    holding: Option<gpui::Task<()>>,
}

impl Cutter {
    /// Opens the first file and appends the others, or appends all to what is open.
    fn add(
        &mut self,
        paths: Vec<PathBuf>,
        append: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let read = cx.background_executor().spawn(async move {
            let read = |path: PathBuf| {
                // On Windows canonicalize gives names like \\?\C:\x, which few programs can read.
                let full = if cfg!(windows) {
                    std::path::absolute(&path)
                } else {
                    path.canonicalize()
                };
                let path = full.map_err(|e| format!("{}: {e}", path.display()))?;
                path.to_str().ok_or("The file name is not valid UTF-8")?;
                let info = ffmpeg::info(&path)?;
                Ok((path, info))
            };
            paths
                .into_iter()
                .map(read)
                .collect::<Vec<Result<_, String>>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let read = read.await;
            let _ = this.update_in(cx, |this, window, cx| this.added(read, append, window, cx));
        })
        .detach();
    }

    fn added(
        &mut self,
        read: Vec<Result<(PathBuf, ffmpeg::Info), String>>,
        append: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut problems = Vec::new();
        let mut new = Vec::new();
        let mut first = (self.edit.clips.first().filter(|_| append))
            .map(|clip| self.files[&clip.source].info.clone());
        let replace = first.is_none();
        for file in read {
            let (path, info) = match file {
                Ok(file) => file,
                Err(e) => {
                    problems.push(e);
                    continue;
                }
            };
            let first = first.get_or_insert_with(|| info.clone());
            if let Some(problem) = first.mismatch(&info) {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                problems.push(format!("Can't append {name}: {problem}"));
                continue;
            }
            new.push((path, info));
        }
        self.message = problems.join(". ");
        cx.notify();
        if new.is_empty() {
            return;
        }
        if replace {
            self.close_files();
            self.edit = Edit::default();
            let name = new[0].0.file_name().unwrap_or_default().to_string_lossy();
            window.set_window_title(&name);
        }
        let clips = new.into_iter().map(|(source, info)| {
            let part = ffmpeg::Part {
                start: 0.,
                end: info.duration,
                gap: info.duration,
            };
            self.scan(&source, info);
            ffmpeg::Clip { source, part }
        });
        let clips = clips.collect();
        if replace {
            self.edit.clips = clips;
            self.show(0.);
        } else {
            let time = self.player.state().time;
            self.edit.append(clips);
            self.show(time);
        }
    }

    /// Reads the keyframes in the background.
    fn scan(&mut self, path: &Path, info: ffmpeg::Info) {
        if self.files.contains_key(path) {
            return;
        }
        let media = Arc::new(Media {
            info,
            keys: Mutex::default(),
            problem: Mutex::default(),
            stop: AtomicBool::new(false),
        });
        self.files.insert(path.into(), media.clone());
        let (file, mut ui) = (path.to_path_buf(), self.player.waker());
        std::thread::spawn(move || {
            let result = ffmpeg::keyframes(&file, |time| {
                media.keys.lock().unwrap().times.push(time);
                let _ = ui.try_send(());
                !media.stop.load(Relaxed)
            });
            if let Err(e) = result {
                let name = file.file_name().unwrap_or_default().to_string_lossy();
                let problem = format!("Can't find all keyframes of {name}: {e}");
                *media.problem.lock().unwrap() = Some(problem);
            }
            media.keys.lock().unwrap().complete = true;
            let _ = ui.try_send(());
        });
    }

    fn close_files(&mut self) {
        for (_, media) in self.files.drain() {
            media.stop.store(true, Relaxed);
        }
    }

    /// Gives the player the clips as they are now.
    fn show(&self, time: f64) {
        let pieces = self.edit.clips.iter().map(|ffmpeg::Clip { source, part }| {
            let info = &self.files[source].info;
            player::Piece {
                path: source.to_string_lossy().into_owned(),
                start: info.start + part.start,
                length: part.end - part.start,
                late: info.late,
            }
        });
        let pieces: Vec<_> = pieces.collect();
        // At the very end there is no picture, and the old one would stay on screen.
        let last = (self.edit.duration() - 0.05).max(0.);
        self.player.load(&pieces, time.min(last));
    }

    fn ask_files(&mut self, append: bool, window: &mut Window, cx: &mut Context<Self>) {
        let answer = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update_in(cx, |this, window, cx| match answer {
                Ok(Ok(Some(mut paths))) => {
                    // The dialog returns them in no useful order.
                    paths.sort();
                    this.add(paths, append, window, cx);
                }
                Ok(Err(e)) => this.say(format!("Can't show the file dialog: {e}"), cx),
                _ => {}
            });
        })
        .detach();
    }

    fn say(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.message = message.into();
        cx.notify();
    }

    fn keys(&self) -> Keys {
        self.edit
            .keys(|file| self.files[file].keys.lock().unwrap().clone())
    }

    fn toggle_pause(&mut self) {
        let state = self.player.state();
        if state.paused && state.time >= self.edit.duration() - 0.1 {
            self.player.seek(0., true);
        }
        self.player.set_paused(!state.paused);
    }

    fn jump_key(&mut self, forwards: bool) {
        let time = self.player.state().time;
        let keys = self.keys();
        let key = if forwards {
            keys.after(time)
        } else {
            keys.before(time)
        };
        if let Some(key) = key {
            self.player.set_paused(true);
            self.player.seek(key, true);
        }
    }

    fn jump(&self, by: f64) {
        if !self.edit.clips.is_empty() {
            self.player.jump(by, self.edit.duration());
        }
    }

    fn jump_button(
        &self,
        icon: &'static str,
        tip: &'static str,
        by: f64,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        self.button(icon, tip, cx, |_, _, _| {})
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| {
                    this.jump(by);
                    this.holding = Some(cx.spawn(async move |this, cx| {
                        let mut wait = 400;
                        loop {
                            let timer = cx.background_executor().timer(Duration::from_millis(wait));
                            timer.await;
                            wait = 170;
                            if this.update(cx, |this, _| this.jump(by)).is_err() {
                                break;
                            }
                        }
                    }));
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.holding = None),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.holding = None),
            )
    }

    fn mark(&mut self, a: bool, cx: &mut Context<Self>) {
        if self.edit.clips.is_empty() {
            return;
        }
        let time = self.player.state().time;
        if a {
            self.edit.set_a(time);
        } else {
            self.edit.set_b(time);
        }
        self.say("", cx);
    }

    fn delete(&mut self, cx: &mut Context<Self>) {
        let keys = self.keys();
        match self.edit.delete(&keys) {
            Ok((time, rest)) => {
                self.show(time);
                self.say(
                    if rest > 0.001 {
                        format!(
                            "Deleted. The last {rest:.2} s before B stay: a cut has to end at a keyframe"
                        )
                    } else {
                        "Deleted".into()
                    },
                    cx,
                );
            }
            Err(e) => self.say(e, cx),
        }
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        let old = self.edit.clips.clone();
        let undone = self.edit.undo();
        if self.edit.clips != old {
            self.show(self.player.state().time);
        }
        self.say(if undone { "Undone" } else { "Nothing to undo" }, cx);
    }

    fn pick(&mut self, cx: &mut Context<Self>) {
        let keys = self.keys();
        match self.edit.pick(&keys) {
            Ok(early) => self.say(
                format!(
                    "Clip {} picked{}. Press J to keep only picked clips",
                    self.edit.picks.len(),
                    begins_early(early)
                ),
                cx,
            ),
            Err(e) => self.say(e, cx),
        }
    }

    fn join_picks(&mut self, cx: &mut Context<Self>) {
        let keys = self.keys();
        match self.edit.join_picks(&keys) {
            Ok(()) => {
                self.show(0.);
                self.say("This is the joined video. Ctrl+Z goes back", cx);
            }
            Err(e) => self.say(e, cx),
        }
    }

    /// Moves or removes clips from the list.
    fn rearrange(&mut self, change: impl FnOnce(&mut Vec<ffmpeg::Clip>), cx: &mut Context<Self>) {
        let mut clips = self.edit.clips.clone();
        change(&mut clips);
        self.edit.change(clips);
        self.show(0.);
        self.say("", cx);
    }

    fn save(&mut self, only_ab: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving.borrow().is_some() {
            return self.say("Still saving", cx);
        }
        // Decided now, so that later edits don't change what is saved.
        let (clips, early) = if only_ab {
            match self.edit.only_marked(&self.keys()) {
                Ok(marked) => marked,
                Err(e) => return self.say(e, cx),
            }
        } else if !self.edit.picks.is_empty() {
            return self.say(
                "Press J to keep only the picked clips, or Ctrl+Z to forget them. Then save",
                cx,
            );
        } else {
            (self.edit.clips.clone(), 0.)
        };
        let Some(first) = clips.first() else {
            return;
        };
        let joined = clips.iter().any(|clip| clip.source != first.source);
        let suffix = if joined { "merged" } else { "cut" };
        let name = ffmpeg::suggested_name(&first.source, suffix, CONTAINERS[self.container].0);
        self.ask_target(clips, early, name, window, cx);
    }

    fn ask_target(
        &mut self,
        clips: Vec<ffmpeg::Clip>,
        early: f64,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = clips[0].source.clone();
        let folder = source.parent().unwrap_or(Path::new("/"));
        let answer = cx.prompt_for_new_path(folder, Some(&name));
        cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| match answer {
                Ok(Ok(Some(target))) => match ffmpeg::with_ending(target, &name) {
                    Ok(target) => this.start_saving(clips, early, target, cx),
                    Err(e) => this.say(e, cx),
                },
                Ok(Err(e)) => this.say(format!("Can't show the file dialog: {e}"), cx),
                _ => {}
            });
        })
        .detach();
    }

    fn clip_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = div()
            .id("clips")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3();
        let last = self.edit.clips.len() - 1;
        for (i, ffmpeg::Clip { source, part }) in self.edit.clips.iter().enumerate() {
            let name = source.file_name().unwrap_or_default().to_string_lossy();
            // The same number and colour as on the timeline.
            let number = div()
                .flex_none()
                .min_w_6()
                .px_1()
                .text_center()
                .bg(rgb(FILM))
                .text_color(rgb(INK))
                .child(format!("{}", i + 1));
            let text = div()
                .flex_1()
                .min_w_0()
                .child(div().truncate().child(name.into_owned()))
                .child(div().text_xs().text_color(rgb(QUIET)).child(format!(
                    "{} - {}",
                    clock(part.start),
                    clock(part.end)
                )));
            let small = |button: gpui::Stateful<gpui::Div>| button.size_7().p_0();
            let up = self.button("up", "Move up", cx, move |this, _, cx| {
                if i > 0 {
                    this.rearrange(|clips| clips.swap(i, i - 1), cx)
                }
            });
            let down = self.button("down", "Move down", cx, move |this, _, cx| {
                if i < last {
                    this.rearrange(|clips| clips.swap(i, i + 1), cx)
                }
            });
            let remove = self.button("cancel", "Remove this clip", cx, move |this, _, cx| {
                this.rearrange(|clips| drop(clips.remove(i)), cx)
            });
            list = list.child(
                div()
                    .id(i)
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_3()
                    .child(number)
                    .child(text)
                    .child(
                        keys_group()
                            .flex_none()
                            .child(small(up).when(i == 0, dim))
                            .child(small(down).when(i == last, dim))
                            .child(small(remove)),
                    ),
            );
        }
        self.drop_zone(true, cx)
            .w_80()
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .gap_4()
            .p_4()
            .bg(rgb(BENCH))
            .child(format!("{} clips, joined in this order", last + 1))
            .child(list)
    }

    fn start_saving(
        &mut self,
        clips: Vec<ffmpeg::Clip>,
        early: f64,
        target: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if self.saving.borrow().is_some() {
            return self.say("Still saving", cx);
        }
        // Also those that aren't part of what is saved: the timeline or undo still needs them.
        if ffmpeg::is_one_of(&target, self.files.keys()) {
            return self.say("That video is open here. Choose another name.", cx);
        }
        let job = Arc::new(ffmpeg::Job::default());
        let mut ui = self.player.waker();
        let thread = std::thread::spawn({
            let job = job.clone();
            move || {
                let result = ffmpeg::save(&clips, &target, &job)
                    .map(|()| format!("Saved {}{}", target.display(), begins_early(early)));
                *job.result.lock().unwrap() = Some(result);
                let _ = ui.try_send(());
            }
        });
        *self.saving.borrow_mut() = Some((job, thread));
        self.say("", cx);
        // Progress has to move while the video is paused, too.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let running = this.update(cx, |this, cx| {
                    cx.notify();
                    this.saving.borrow().is_some()
                });
                if !running.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    fn cancel(&mut self) {
        if let Some((job, _)) = &*self.saving.borrow() {
            job.cancel.store(true, Relaxed);
        }
    }

    /// Runs whenever the player or another thread has news.
    fn update(&mut self, cx: &mut Context<Self>) {
        for media in self.files.values() {
            if let Some(problem) = media.problem.lock().unwrap().take() {
                self.message = problem;
            }
        }
        let result = self
            .saving
            .borrow()
            .as_ref()
            .and_then(|(job, _)| job.result.lock().unwrap().take());
        if let Some(result) = result {
            self.saving.take();
            self.message = result.unwrap_or_else(|e| e);
        }
        cx.notify();
    }

    fn scrub(&mut self, x: Pixels, exact: bool, cx: &mut Context<Self>) {
        let bar = self.bar.get();
        let duration = self.edit.duration();
        if duration <= 0. || bar.size.width <= px(0.) {
            return;
        }
        let time = ((x - bar.origin.x) / bar.size.width).clamp(0., 1.) as f64 * duration;
        self.dragging = (!exact).then_some(time);
        self.player.seek(time, exact);
        cx.notify();
    }

    fn title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let title = self
            .edit
            .clips
            .first()
            .map_or("Rust Video Trimmer".into(), |c| {
                let name = c.source.file_name().unwrap_or_default();
                name.to_string_lossy().into_owned()
            });
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_0p5()
            .p_1()
            .bg(rgb(BENCH))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_9()
                    .px_2()
                    .flex()
                    .items_center()
                    .on_mouse_down(MouseButton::Left, |e, window, _| {
                        if e.click_count == 2 {
                            window.zoom_window();
                        }
                    })
                    // Not when pressed, or the desktop would swallow the second click.
                    .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, window, cx| {
                        if e.dragging() && this.dragging.is_none() && !cx.has_active_drag() {
                            window.start_window_move();
                        }
                    }))
                    .on_mouse_down(MouseButton::Right, |e, window, _| {
                        window.show_window_menu(e.position);
                    })
                    .child(div().truncate().child(title)),
            )
            .child(self.button("minimise", "Minimise", cx, |_, window, _| {
                window.minimize_window()
            }))
            .child(
                self.button("maximise", "Maximise or restore", cx, |_, window, _| {
                    window.zoom_window()
                }),
            )
            .child(self.button("close", "Close", cx, |_, window, _| window.remove_window()))
    }

    /// A place to drop files on. While files are dragged over the window it says what happens.
    fn drop_zone(&self, append: bool, cx: &mut Context<Self>) -> gpui::Div {
        let hint = if append && !self.edit.clips.is_empty() {
            "Drop here to append"
        } else {
            "Drop here to open"
        };
        let hint = div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .border_2()
            .border_color(rgb(FILM))
            .bg(gpui::rgba(0x131614d0))
            .text_xl()
            .child(hint);
        div()
            .relative()
            .on_drop(cx.listener(move |this, files: &ExternalPaths, window, cx| {
                let mut paths = files.0.to_vec();
                paths.sort();
                this.add(paths, append, window, cx);
            }))
            .children(cx.has_active_drag().then(|| gpui::deferred(hint)))
    }

    /// A button with the output format; its menu opens upwards.
    fn container_choice(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut menu = div()
            .id("containers")
            .occlude()
            .absolute()
            .bottom_10()
            .left_0()
            .w_full()
            .p_1()
            .rounded_sm()
            .border_1()
            .border_color(rgb(KEY_OVER))
            .bg(rgb(WELL))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.container_menu = false;
                cx.notify();
            }));
        for (i, (_, name)) in CONTAINERS.into_iter().enumerate() {
            let chosen = i == self.container;
            menu = menu.child(
                div()
                    .id(name)
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .when(chosen, |item| item.bg(rgb(FILM)).text_color(rgb(INK)))
                    .when(!chosen, |item| item.hover(|style| style.bg(rgb(KEY))))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.container = i;
                        this.container_menu = false;
                        cx.notify();
                    }))
                    .child(name),
            );
        }
        let tip = "Output format, without re-encoding";
        let key = self.key("container", tip, cx, |this, _, cx| {
            this.container_menu = true;
            cx.notify();
        });
        let chosen = CONTAINERS[self.container].1;
        div()
            .relative()
            .child(
                key.w_48()
                    .px_3()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .gap_1p5()
                            .child(div().text_color(rgb(QUIET)).child("Output"))
                            .child(chosen),
                    )
                    .child(svg().path("up").size_3p5().text_color(rgb(QUIET))),
            )
            .children(self.container_menu.then(|| gpui::deferred(menu)))
    }

    fn button(
        &self,
        icon: &'static str,
        tip: &'static str,
        cx: &mut Context<Self>,
        click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        // What makes marks and picks has their colour on the timeline.
        let color = match icon {
            "set-a" | "set-b" => MARK,
            "add-clip" | "export" => PICK,
            _ => TEXT,
        };
        self.key(icon, tip, cx, click)
            .child(svg().path(icon).size_5().text_color(rgb(color)))
    }

    /// The one thing to do next, which looks like the film it makes.
    fn main_key(
        &self,
        id: &'static str,
        tip: &'static str,
        cx: &mut Context<Self>,
        click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        key(id, tip, [FILM, FILM_OVER, QUIET], cx, click).text_color(rgb(INK))
    }

    fn key(
        &self,
        id: &'static str,
        tip: &'static str,
        cx: &mut Context<Self>,
        click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        key(id, tip, [KEY, KEY_OVER, KEY_DOWN], cx, click)
    }

    /// What the window shows before there is a video.
    fn welcome(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let step = |keys: &[&'static str], text: &'static str| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .w_12()
                        .flex()
                        .justify_end()
                        .gap_1()
                        .children(keys.iter().map(|key| key_cap(key))),
                )
                .child(text)
        };
        div()
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_6()
            .child(div().text_2xl().child("Drop a video here"))
            .child(
                self.main_key(
                    "open-first",
                    "Open a video (Ctrl+O)",
                    cx,
                    |this, window, cx| this.ask_files(false, window, cx),
                )
                .px_5()
                .child("Open a video"),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .text_color(rgb(QUIET))
                    .child(step(&["A", "B"], "mark the start and end of a part"))
                    .child(step(&["Delete"], "takes it out"))
                    .child(step(&["Ctrl+S"], "saves the rest, without re-encoding")),
            )
    }

    fn video(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        canvas(
            |_, _, _| {},
            move |bounds, _, window, cx| {
                let scale = window.scale_factor();
                let state = this.read(cx).player.state();
                let area = (
                    f64::from(bounds.size.width) * scale as f64,
                    f64::from(bounds.size.height) * scale as f64,
                );
                let (render, shown) = fit(area, (state.width, state.height));
                let (old, frame) = this.update(cx, |this, _| {
                    this.player.set_size(render.0, render.1);
                    let old = match this.player.take_frame() {
                        Some(new) => {
                            this.painted.count(this.frame.as_deref(), &new);
                            this.frame.replace(new)
                        }
                        None => None,
                    };
                    (old, this.frame.clone())
                });
                if let Some(old) = old {
                    // Without this every frame would stay in GPU memory.
                    let _ = window.drop_image(old);
                }
                if let Some(frame) = frame {
                    let shown = size(px(shown.0 as f32 / scale), px(shown.1 as f32 / scale));
                    let free = bounds.size - shown;
                    let at = Bounds::new(
                        bounds.origin + point(free.width / 2., free.height / 2.),
                        shown,
                    );
                    let _ = window.paint_image(at, at, Corners::default(), frame, 0, false);
                }
            },
        )
        .size_full()
    }
}

/// The text shown when the mouse rests on a button, with the shortcut at its end in brackets.
struct Tip(&'static str);

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let (text, key) = match self.0.strip_suffix(')').and_then(|t| t.rsplit_once(" (")) {
            Some((text, key)) => (text, Some(key)),
            None => (self.0, None),
        };
        div()
            .font(theme::font())
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_sm()
            .border_1()
            .border_color(rgb(KEY_OVER))
            .bg(rgb(WELL))
            .text_color(rgb(TEXT))
            .text_sm()
            .child(text)
            .children(key.map(key_cap))
    }
}

/// The name of a key on the keyboard.
fn key_cap(name: &'static str) -> gpui::Div {
    div()
        .px_1p5()
        .rounded_sm()
        .bg(rgb(KEY))
        .text_color(rgb(TEXT))
        .text_xs()
        .child(name)
}

/// A button without anything on it. The colours are for: normal, under the mouse, pressed.
fn key(
    id: &'static str,
    tip: &'static str,
    [normal, over, down]: [u32; 3],
    cx: &mut Context<Cutter>,
    click: impl Fn(&mut Cutter, &mut Window, &mut Context<Cutter>) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .role(gpui::Role::Button)
        .aria_label(tip)
        .h_9()
        .px_2()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .bg(rgb(normal))
        .hover(move |style| style.bg(rgb(over)))
        .active(move |style| style.bg(rgb(down)))
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, window, cx| click(this, window, cx)))
        .tooltip(move |_, cx| cx.new(|_| Tip(tip)).into())
}

/// Buttons that belong together.
fn keys_group() -> gpui::Div {
    div().flex().gap_0p5()
}

/// For a button that has nothing to work on. It can still be pressed, and then says why.
fn dim(button: gpui::Stateful<gpui::Div>) -> gpui::Stateful<gpui::Div> {
    button.opacity(0.4)
}

impl Painted {
    fn count(&self, old: Option<&RenderImage>, new: &RenderImage) {
        self.frames.fetch_add(1, Relaxed);
        let mut sent = self.seek_sent.lock().unwrap();
        // A redraw of the old picture doesn't count as an answer to a seek.
        if let Some(start) = *sent
            && old.is_none_or(|old| old.as_bytes(0) != new.as_bytes(0))
        {
            let ms = start.elapsed().as_secs_f64() * 1000.;
            self.seek_ms.lock().unwrap().push(ms);
            *sent = None;
        }
    }
}

impl Render for Cutter {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let own_frame = matches!(window.window_decorations(), Decorations::Client { .. });
        let state = self.player.state();
        let keys = self.keys();
        let duration = self.edit.duration();
        let time = self.dragging.unwrap_or(state.time);
        let progress =
            (self.saving.borrow().as_ref()).map(|(job, _)| job.permille.load(Relaxed) as f32 / 10.);

        let empty = self.edit.clips.is_empty();
        let selection = self.edit.selection();
        let message: SharedString = if let Some(e) = state.error {
            format!("Can't play this file: {e}").into()
        } else if !self.message.is_empty() {
            self.message.clone().into()
        } else if !keys.complete {
            "Reading keyframes...".into()
        } else if let Some((a, b)) = selection {
            let length = b - a;
            match self.edit.stays(&keys) {
                Some((from, _)) if from <= a => {
                    "No keyframe between A and B. To delete, move B to a later keyframe (Up)".into()
                }
                Some((from, _)) => format!(
                    "A-B is {length:.2} s. Deleting leaves the striped {:.2} s, because a cut has to end at a keyframe",
                    b - from
                )
                .into(),
                None => format!("A-B is {length:.2} s").into(),
            }
        } else {
            "".into()
        };

        let bar = self.bar.clone();
        let edit = self.edit.clone();
        let timeline = canvas(
            move |bounds, _, _| bar.set(bounds),
            move |bounds, _, window, cx| timeline::paint(bounds, &edit, &keys, time, window, cx),
        )
        .size_full();

        let now = clock(time);
        let (seconds, thousandths) = now.split_at(now.len() - 4);
        let counter = div()
            .flex_none()
            .self_start()
            .w_48()
            .px_3()
            .py_1p5()
            .rounded_sm()
            .bg(rgb(WELL))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .text_size(px(32.))
                    .line_height(px(36.))
                    .child(seconds.to_string())
                    .child(
                        div()
                            .text_size(px(20.))
                            .text_color(rgb(QUIET))
                            .child(thousandths.to_string()),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(QUIET))
                    .child(format!("of {}", clock(duration))),
            );

        let (play, play_tip) = if state.paused || empty {
            ("play", "Play (Space)")
        } else {
            ("pause", "Pause (Space)")
        };
        let transport = [
            self.jump_button(
                "jump-back",
                "Back 30 seconds, hold to keep going (Shift+Left)",
                -JUMP,
                cx,
            ),
            self.button("key-back", "Previous keyframe (Down)", cx, |this, _, _| {
                this.jump_key(false)
            }),
            self.button("frame-back", "Previous frame (Left)", cx, |this, _, _| {
                this.player.step(false)
            }),
            self.button(play, play_tip, cx, |this, _, _| this.toggle_pause())
                .w_16(),
            self.button("frame-forward", "Next frame (Right)", cx, |this, _, _| {
                this.player.step(true)
            }),
            self.button("key-forward", "Next keyframe (Up)", cx, |this, _, _| {
                this.jump_key(true)
            }),
            self.jump_button(
                "jump-forward",
                "Forward 30 seconds, hold to keep going (Shift+Right)",
                JUMP,
                cx,
            ),
        ];
        let marks = [
            self.button("set-a", "Mark start A (A)", cx, |this, _, cx| {
                this.mark(true, cx)
            })
            .when(empty, dim),
            self.button("set-b", "Mark end B (B)", cx, |this, _, cx| {
                this.mark(false, cx)
            })
            .when(empty, dim),
            self.button("delete", "Delete A-B (Delete)", cx, |this, _, cx| {
                this.delete(cx)
            })
            .when(selection.is_none(), dim),
            self.button("undo", "Undo (Ctrl+Z)", cx, |this, _, cx| this.undo(cx))
                .when(!self.edit.can_undo(), dim),
        ];
        let picks = [
            self.button("add-clip", "Pick A-B as a clip (C)", cx, |this, _, cx| {
                this.pick(cx)
            })
            .when(selection.is_none(), dim),
            self.button(
                "export",
                "Keep only the picked clips, joined (J)",
                cx,
                |this, _, cx| this.join_picks(cx),
            )
            .when(self.edit.picks.is_empty(), dim),
        ];
        let files = [
            self.button("open", "Open a video (Ctrl+O)", cx, |this, window, cx| {
                this.ask_files(false, window, cx)
            }),
            self.button(
                "add-files",
                "Append files to the end (Ctrl+A)",
                cx,
                |this, window, cx| this.ask_files(true, window, cx),
            ),
        ];
        let save = if let Some(percent) = progress {
            let done = div()
                .absolute()
                .left_0()
                .bottom_0()
                .h_1()
                .w(relative(percent / 100.))
                .bg(rgb(FILM));
            keys_group()
                .child(
                    div()
                        .relative()
                        .w_64()
                        .h_9()
                        .px_3()
                        .flex()
                        .items_center()
                        .rounded_sm()
                        .bg(rgb(WELL))
                        .child(format!("Saving {percent:.0}%"))
                        .child(done),
                )
                .child(
                    self.button("cancel", "Cancel saving (Esc)", cx, |this, _, _| {
                        this.cancel()
                    }),
                )
        } else {
            keys_group()
                .child(self.container_choice(cx))
                .child(
                    self.key(
                        "save-ab",
                        "Save only A-B (Ctrl+Shift+S)",
                        cx,
                        |this, window, cx| this.save(true, window, cx),
                    )
                    .px_3()
                    .child("Save A-B")
                    .when(selection.is_none(), dim),
                )
                .child(
                    self.main_key(
                        "save",
                        "Save the timeline as one file (Ctrl+S)",
                        cx,
                        |this, window, cx| this.save(false, window, cx),
                    )
                    .px_5()
                    .child("Save")
                    .when(empty, dim),
                )
        };
        let buttons = div()
            .flex()
            .flex_wrap()
            .gap_x_4()
            .gap_y_2()
            .child(keys_group().children(transport.map(|key| key.when(empty, dim))))
            .child(keys_group().children(marks))
            .child(keys_group().children(picks))
            .child(keys_group().children(files))
            .child(save.ml_auto());

        div()
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Open, window, cx| this.ask_files(false, window, cx)))
            .on_action(cx.listener(|this, _: &TogglePause, _, _| this.toggle_pause()))
            .on_action(cx.listener(|this, _: &StepBack, _, _| this.player.step(false)))
            .on_action(cx.listener(|this, _: &StepForward, _, _| this.player.step(true)))
            .on_action(cx.listener(|this, _: &JumpBack, _, _| this.jump(-JUMP)))
            .on_action(cx.listener(|this, _: &JumpForward, _, _| this.jump(JUMP)))
            .on_action(cx.listener(|this, _: &KeyBack, _, _| this.jump_key(false)))
            .on_action(cx.listener(|this, _: &KeyForward, _, _| this.jump_key(true)))
            .on_action(cx.listener(|this, _: &SetA, _, cx| this.mark(true, cx)))
            .on_action(cx.listener(|this, _: &SetB, _, cx| this.mark(false, cx)))
            .on_action(cx.listener(|this, _: &Delete, _, cx| this.delete(cx)))
            .on_action(cx.listener(|this, _: &Undo, _, cx| this.undo(cx)))
            .on_action(cx.listener(|this, _: &Save, window, cx| this.save(false, window, cx)))
            .on_action(
                cx.listener(|this, _: &SaveSelection, window, cx| this.save(true, window, cx)),
            )
            .on_action(cx.listener(|this, _: &Cancel, _, _| this.cancel()))
            .on_action(cx.listener(|this, _: &Pick, _, cx| this.pick(cx)))
            .on_action(cx.listener(|this, _: &Append, window, cx| this.ask_files(true, window, cx)))
            .on_action(cx.listener(|this, _: &JoinPicks, _, cx| this.join_picks(cx)))
            // On the root, so that a drag may leave the bar.
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                if this.dragging.is_some() {
                    this.scrub(e.position.x, !e.dragging(), cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, e: &gpui::MouseUpEvent, _, cx| {
                    if this.dragging.is_some() {
                        this.scrub(e.position.x, true, cx);
                    }
                }),
            )
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .bg(rgb(0x000000))
            .font(theme::font())
            .text_color(rgb(TEXT))
            .text_sm()
            // Some Wayland desktops, such as GNOME, leave the frame to the program.
            .when(own_frame, |root| root.child(self.title_bar(cx)))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(
                        self.drop_zone(false, cx)
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(self.video(cx))
                            .children(empty.then(|| self.welcome(cx))),
                    )
                    .children((self.edit.clips.len() > 1).then(|| self.clip_list(cx))),
            )
            .child(
                self.drop_zone(true, cx)
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_3()
                    .bg(rgb(BENCH))
                    .child(
                        div()
                            .h(px(timeline::HEIGHT))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, e: &gpui::MouseDownEvent, _, cx| {
                                    this.scrub(e.position.x, false, cx)
                                }),
                            )
                            .child(timeline),
                    )
                    .child(
                        div().flex().gap_4().child(counter).child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(buttons)
                                .child(div().min_h_5().child(message)),
                        ),
                    ),
            )
            .children(
                (own_frame && !window.is_maximized())
                    .then(resize_edges)
                    .into_iter()
                    .flatten(),
            )
    }
}

/// Invisible strips along the window's edges to resize it with.
fn resize_edges() -> impl Iterator<Item = gpui::Div> {
    use gpui::{CursorStyle::*, ResizeEdge::*};
    let strip = || div().absolute();
    // The corners come last, so that they lie on top.
    [
        (Top, ResizeUpDown, strip().top_0().left_0().right_0().h_1()),
        (
            Bottom,
            ResizeUpDown,
            strip().bottom_0().left_0().right_0().h_1(),
        ),
        (
            Left,
            ResizeLeftRight,
            strip().left_0().top_0().bottom_0().w_1(),
        ),
        (
            Right,
            ResizeLeftRight,
            strip().right_0().top_0().bottom_0().w_1(),
        ),
        (
            TopLeft,
            ResizeUpLeftDownRight,
            strip().top_0().left_0().size_3(),
        ),
        (
            TopRight,
            ResizeUpRightDownLeft,
            strip().top_0().right_0().size_3(),
        ),
        (
            BottomLeft,
            ResizeUpRightDownLeft,
            strip().bottom_0().left_0().size_3(),
        ),
        (
            BottomRight,
            ResizeUpLeftDownRight,
            strip().bottom_0().right_0().size_3(),
        ),
    ]
    .into_iter()
    .map(|(edge, cursor, strip)| {
        strip
            .occlude()
            .cursor(cursor)
            .on_mouse_down(MouseButton::Left, move |_, window, _| {
                window.start_window_resize(edge)
            })
    })
}

/// Sizes in pixels to render at and to show at, for a video in the given area.
/// Rendering never exceeds the video's own size: the GPU scales up for free, while bigger
/// frames cost upload time and made playback drop to 40 fps when maximised.
fn fit(area: (f64, f64), video: (f64, f64)) -> ((usize, usize), (f64, f64)) {
    if video.0 < 1. || video.1 < 1. || area.0 < 16. || area.1 < 1. {
        return ((0, 0), (0., 0.));
    }
    let scale = (area.0 / video.0).min(area.1 / video.1);
    let shown = (video.0 * scale, video.1 * scale);
    // mpv needs a multiple of 16.
    let width = ((shown.0.min(video.0) / 16.) as usize).max(1) * 16;
    let height = ((width as f64 * video.1 / video.0).round() as usize).max(1);
    if scale < 1. {
        // Show scaled-down video pixel for pixel, so the GPU doesn't blur it again.
        return ((width, height), (width as f64, height as f64));
    }
    ((width, height), shown)
}

/// Added to a message when A was moved back to a keyframe.
fn begins_early(seconds: f64) -> String {
    if seconds <= 0.001 {
        return String::new();
    }
    format!(" (begins {seconds:.2} s before A, at a keyframe)")
}

fn clock(seconds: f64) -> String {
    let ms = (seconds.max(0.) * 1000.).round() as u64;
    let (s, ms) = (ms / 1000, ms % 1000);
    format!("{}:{:02}:{:02}.{ms:03}", s / 3600, s / 60 % 60, s % 60)
}

/// Prints one line per second while playing, or the time each of 40 seeks took.
fn bench(kind: &str, seconds: u64, player: &Player, painted: &Painted) {
    // Files open paused, so first let it load.
    std::thread::sleep(Duration::from_secs(1));
    player.prepare_bench();
    std::thread::sleep(Duration::from_secs(2));
    let get = |name| player.number(name).unwrap_or(f64::NAN);
    if kind == "scrub" {
        player.set_paused(true);
        std::thread::sleep(Duration::from_millis(500));
        for exact in [false, true] {
            painted.seek_ms.lock().unwrap().clear();
            for i in 0..40 {
                // Steps through the file out of order, never the same place twice.
                let part = (i * 17 % 40) as f64 / 40. + 0.0123;
                *painted.seek_sent.lock().unwrap() = Some(Instant::now());
                player.seek(part * get("duration") * 0.95, exact);
                std::thread::sleep(Duration::from_millis(300));
            }
            let mut ms = painted.seek_ms.lock().unwrap().clone();
            ms.sort_by(f64::total_cmp);
            if ms.is_empty() {
                println!("exact={exact} no seek produced a picture");
                continue;
            }
            println!(
                "exact={exact} answered={}/40 median={:.0}ms p95={:.0}ms max={:.0}ms",
                ms.len(),
                ms[ms.len() / 2],
                ms[ms.len() * 95 / 100],
                ms[ms.len() - 1]
            );
        }
        return;
    }
    let numbers = || {
        let (rendered, replaced, us) = player.render_stats();
        (
            painted.frames.load(Relaxed),
            rendered,
            replaced,
            us,
            get("frame-drop-count"),
            get("decoder-frame-drop-count"),
        )
    };
    let first = numbers();
    let start = Instant::now();
    let mut worst_sync = 0f64;
    for second in 1..=seconds {
        std::thread::sleep(Duration::from_secs(1));
        let sync = get("avsync");
        worst_sync = worst_sync.max(sync.abs());
        let rss = std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| s.split(' ').nth(1)?.parse::<u64>().ok())
            .unwrap_or(0)
            * 4
            / 1024;
        let painted = painted.frames.load(Relaxed) - first.0;
        println!(
            "t={second} painted={painted} avsync={sync:.6} audio-video={:.3} audio_rate={} rss={rss}MB",
            get("audio-pts") - get("time-pos"),
            get("audio-out-params/samplerate"),
        );
    }
    let last = numbers();
    let wall = start.elapsed().as_secs_f64();
    let expected = wall * get("container-fps");
    let shown = (last.0 - first.0) as f64;
    println!(
        "size={:?} wall={wall:.1}s expected={expected:.0} rendered={} painted={shown} \
         missing={:.2}% replaced={} mpv_drops={} decoder_drops={} worst_avsync={worst_sync:.4} \
         render_cpu={:.2}ms",
        player.size(),
        last.1 - first.1,
        (1. - shown / expected) * 100.,
        last.2 - first.2,
        last.4 - first.4,
        last.5 - first.5,
        (last.3 - first.3) as f64 / (last.1 - first.1).max(1) as f64 / 1000.,
    );
}

fn main() {
    let mut files = Vec::new();
    let mut maximised = false;
    let mut bench_args = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--max") => maximised = true,
            Some("--bench") => {
                let mut next = || args.next().and_then(|a| a.into_string().ok());
                let kind = next().unwrap_or_default();
                let seconds = next().and_then(|s| s.parse().ok()).unwrap_or(60);
                bench_args = Some((kind, seconds));
            }
            _ => files.push(PathBuf::from(arg)),
        }
    }

    gpui_platform::application()
        .with_assets(icons::Icons)
        .run(move |cx: &mut App| {
            // Without it the system's font is used.
            if let Err(e) = cx.text_system().add_fonts(vec![BARLOW.into()]) {
                eprintln!("{e}");
            }
            cx.bind_keys([
                KeyBinding::new("space", TogglePause, None),
                KeyBinding::new("ctrl-o", Open, None),
                KeyBinding::new("left", StepBack, None),
                KeyBinding::new("right", StepForward, None),
                KeyBinding::new("shift-left", JumpBack, None),
                KeyBinding::new("shift-right", JumpForward, None),
                KeyBinding::new("down", KeyBack, None),
                KeyBinding::new("up", KeyForward, None),
                KeyBinding::new("a", SetA, None),
                KeyBinding::new("b", SetB, None),
                KeyBinding::new("i", SetA, None),
                KeyBinding::new("o", SetB, None),
                KeyBinding::new("delete", Delete, None),
                KeyBinding::new("ctrl-z", Undo, None),
                KeyBinding::new("ctrl-s", Save, None),
                KeyBinding::new("ctrl-shift-s", SaveSelection, None),
                KeyBinding::new("escape", Cancel, None),
                KeyBinding::new("c", Pick, None),
                KeyBinding::new("ctrl-a", Append, None),
                KeyBinding::new("j", JoinPicks, None),
            ]);
            let (player, mut redraw) = match Player::new() {
                Ok(opened) => opened,
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
            let player = Arc::new(player);
            let painted = Arc::new(Painted::default());
            let saving = Saving::default();
            cx.on_window_closed({
                let saving = saving.clone();
                move |cx, _| {
                    // Let the thread stop ffmpeg and remove its temporary files.
                    if let Some((job, thread)) = saving.take() {
                        job.cancel.store(true, Relaxed);
                        let _ = thread.join();
                    }
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
            let view = {
                let (player, painted) = (player.clone(), painted.clone());
                cx.new(|cx| Cutter {
                    player,
                    painted,
                    focus: cx.focus_handle(),
                    files: HashMap::new(),
                    edit: Edit::default(),
                    container: 0,
                    container_menu: false,
                    saving,
                    message: String::new(),
                    frame: None,
                    bar: Rc::default(),
                    dragging: None,
                    holding: None,
                })
            };
            let root = view.clone();
            cx.open_window(
                WindowOptions {
                    titlebar: Some(TitlebarOptions {
                        title: Some("Rust Video Trimmer".into()),
                        ..Default::default()
                    }),
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    // The default halves the frame rate while another window has focus.
                    inactive_frame_interval: None,
                    ..Default::default()
                },
                move |window, cx| {
                    let focus = root.read(cx).focus.clone();
                    window.focus(&focus, cx);
                    if maximised {
                        // WindowBounds::Maximized had no effect here on X11 (Cinnamon).
                        window.zoom_window();
                    }
                    if !files.is_empty() {
                        root.update(cx, |this, cx| this.add(files, false, window, cx));
                    }
                    root
                },
            )
            .detach_and_log_err(cx);

            let view = view.downgrade();
            cx.spawn(async move |cx| {
                while redraw.next().await.is_some() {
                    if view.update(cx, |this, cx| this.update(cx)).is_err() {
                        break;
                    }
                }
            })
            .detach();

            if let Some((kind, seconds)) = bench_args {
                let (done_tx, done) = futures::channel::oneshot::channel();
                std::thread::spawn(move || {
                    bench(&kind, seconds, &player, &painted);
                    drop(player);
                    let _ = done_tx.send(());
                });
                cx.spawn(async move |cx| {
                    let _ = done.await;
                    cx.update(|cx| cx.quit());
                })
                .detach();
            }
            cx.activate(true);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_never_renders_above_video_size() {
        let hd = (1920., 1080.);
        assert_eq!(fit((2560., 1284.), hd).0, (1920, 1080));
        assert_eq!(fit((1280., 721.), hd), ((1280, 720), (1280., 720.)));
        assert_eq!(fit((2560., 1284.), (3840., 2160.)).0, (2272, 1278));
        // Portrait keeps its shape and fills the height.
        assert_eq!(fit((2560., 1280.), (1080., 1920.)).1, (720., 1280.));
        assert_eq!(fit((2560., 1284.), (0., 0.)).0, (0, 0));
    }
}
