//! The clips that make up the result, one after the other, and drawing them.
//! Times are seconds from the start of the first clip, unless they belong to a `Part`.

use std::path::Path;

use gpui::{
    App, Background, Bounds, ContentMask, PathBuilder, Pixels, TextAlign, TextRun, Window, fill,
    pattern_slash, point, px, rgb, size,
};

use crate::{
    ffmpeg::{Clip, Part},
    theme::*,
};

/// Times closer than this are the same picture.
const SAME: f64 = 0.001;

/// The last picture begins a bit before the end, so B on it means the end.
// ponytail: too short below 10 pictures per second; use the real length of a picture then.
const LAST_PICTURE: f64 = 0.1;

#[derive(Clone, Default)]
pub struct Keys {
    pub times: Vec<f64>,
    pub complete: bool,
}

impl Keys {
    /// The last keyframe at or before `time`.
    pub fn at(&self, time: f64) -> Option<f64> {
        let after = self.times.partition_point(|&k| k <= time + SAME);
        self.times[..after].last().copied()
    }

    pub fn before(&self, time: f64) -> Option<f64> {
        self.at(time - 2. * SAME)
    }

    pub fn after(&self, time: f64) -> Option<f64> {
        let after = self.times.partition_point(|&k| k <= time + SAME);
        self.times.get(after).copied()
    }

    fn known_at(&self, time: f64) -> Result<f64, String> {
        if !self.complete && self.times.last().is_none_or(|&last| last <= time) {
            return Err("Still reading keyframes, try again in a moment".into());
        }
        self.at(time).ok_or("Open a video first".into())
    }
}

type Ranges = Vec<(f64, f64)>;

#[derive(Clone, Default)]
pub struct Edit {
    /// What the player shows and what is saved.
    pub clips: Vec<Clip>,
    /// Picked with C, in that order.
    pub picks: Ranges,
    pub a: Option<f64>,
    pub b: Option<f64>,
    before: Vec<(Vec<Clip>, Ranges)>,
}

impl Edit {
    pub fn duration(&self) -> f64 {
        self.clips.iter().map(|c| c.part.end - c.part.start).sum()
    }

    /// Each clip with the time at which it begins.
    pub fn starts(&self) -> impl Iterator<Item = (f64, &Clip)> {
        self.clips.iter().scan(0., |next, clip| {
            let start = *next;
            *next += clip.part.end - clip.part.start;
            Some((start, clip))
        })
    }

    /// Where a clip may begin. `of` gives the keyframes of a file.
    pub fn keys(&self, of: impl Fn(&Path) -> Keys) -> Keys {
        let mut all = Keys::default();
        for (offset, Clip { source, part }) in self.starts() {
            let keys = of(source);
            all.times.push(offset);
            let from = keys.times.partition_point(|&k| k <= part.start + SAME);
            let to = keys.times.partition_point(|&k| k < part.end - SAME);
            let inside = keys.times.get(from..to).unwrap_or_default();
            all.times
                .extend(inside.iter().map(|k| k - part.start + offset));
            // Everything up to the last one has to be known.
            if !keys.complete && keys.times.last().is_none_or(|&last| last < part.end) {
                return all;
            }
        }
        all.complete = true;
        all
    }

    pub fn set_a(&mut self, time: f64) {
        self.a = Some(time);
        self.b = self.b.filter(|&b| b > time + SAME);
    }

    pub fn set_b(&mut self, time: f64) {
        self.b = Some(time);
        self.a = self.a.filter(|&a| a < time - SAME);
    }

    /// Without A it begins at the start, without B it goes to the end.
    pub fn selection(&self) -> Option<(f64, f64)> {
        (self.a.is_some() || self.b.is_some())
            .then(|| (self.a.unwrap_or(0.), self.b.unwrap_or(self.duration())))
    }

    /// The clips between two times. `from` has to be one of `keys`.
    fn slice(&self, keys: &Keys, from: f64, to: f64) -> Vec<Clip> {
        self.starts()
            .filter_map(|(offset, clip)| {
                let part = clip.part;
                let start = from.max(offset);
                let end = to.min(offset + part.end - part.start);
                let part = if start > offset + SAME {
                    Part {
                        start: part.start + start - offset,
                        end: part.start + end - offset,
                        gap: keys.after(start).unwrap_or(end) - start,
                    }
                } else {
                    Part {
                        end: part.start + end - offset,
                        ..part
                    }
                };
                let source = clip.source.clone();
                (end - start > SAME).then_some(Clip { source, part })
            })
            .collect()
    }

    /// Whether deleting up to `b` leaves nothing after it.
    fn to_end(&self, b: f64) -> bool {
        b >= self.duration() - LAST_PICTURE
    }

    /// The end of A-B that deleting would leave, because a cut has to end at a keyframe.
    pub fn stays(&self, keys: &Keys) -> Option<(f64, f64)> {
        let (a, b) = self.selection()?;
        let key = keys.at(b)?.max(a);
        (!self.to_end(b) && key < b - SAME).then_some((key, b))
    }

    /// A-B, but beginning at a keyframe, and how much earlier than A that is.
    fn marked(&self, keys: &Keys) -> Result<(f64, f64, f64), String> {
        let (a, b) = self.selection().ok_or("Mark A or B first")?;
        let from = keys.known_at(a)?;
        if b - from <= SAME {
            return Err("Nothing between A and B".into());
        }
        Ok((from, b, a - from))
    }

    /// Replaces the clips; `undo` brings the old ones back.
    pub fn change(&mut self, clips: Vec<Clip>) {
        let picks = std::mem::take(&mut self.picks);
        self.before
            .push((std::mem::replace(&mut self.clips, clips), picks));
        (self.a, self.b) = (None, None);
    }

    pub fn can_undo(&self) -> bool {
        !self.before.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        let Some((clips, picks)) = self.before.pop() else {
            return false;
        };
        (self.clips, self.picks) = (clips, picks);
        (self.a, self.b) = (None, None);
        true
    }

    /// Adds to the end, which leaves all other times as they are.
    pub fn append(&mut self, clips: Vec<Clip>) {
        self.before.push((self.clips.clone(), self.picks.clone()));
        self.clips.extend(clips);
    }

    /// Removes A-B. What follows must begin with a keyframe, so B moves back to one.
    /// Returns where the cut is and how much of the end of the selection stays.
    pub fn delete(&mut self, keys: &Keys) -> Result<(f64, f64), String> {
        let duration = self.duration();
        let (a, b) = self.selection().ok_or("Mark A or B first")?;
        let end = if self.to_end(b) {
            duration
        } else {
            keys.known_at(b)?
        };
        if end <= a + SAME {
            return Err("No keyframe between A and B. Move B to a later keyframe (Up)".into());
        }
        let mut rest = self.slice(keys, 0., a);
        rest.extend(self.slice(keys, end, duration));
        if rest.is_empty() {
            return Err("That would remove everything".into());
        }
        self.change(rest);
        Ok((a, (b.min(duration) - end).max(0.)))
    }

    /// Remembers A-B as a clip for `join_picks`. Returns how much before A it begins.
    pub fn pick(&mut self, keys: &Keys) -> Result<f64, String> {
        let (from, to, early) = self.marked(keys)?;
        self.before.push((self.clips.clone(), self.picks.clone()));
        self.picks.push((from, to));
        (self.a, self.b) = (None, None);
        Ok(early)
    }

    /// Only the picked clips stay, in the order they were picked.
    pub fn join_picks(&mut self, keys: &Keys) -> Result<(), String> {
        if self.picks.is_empty() {
            return Err("Pick clips first: mark A and B, then press C".into());
        }
        let picked = self.picks.iter();
        let clips = picked.flat_map(|&(a, b)| self.slice(keys, a, b)).collect();
        self.change(clips);
        Ok(())
    }

    /// A-B, and how much before A it begins.
    pub fn only_marked(&self, keys: &Keys) -> Result<(Vec<Clip>, f64), String> {
        let (from, to, early) = self.marked(keys)?;
        Ok((self.slice(keys, from, to), early))
    }
}

/// Height of the scale above the strip, and of both.
const SCALE: f32 = 20.;
pub const HEIGHT: f32 = 70.;

/// Seconds from one number on the scale to the next, so that they don't touch.
fn scale_step(duration: f64, width: f32) -> f64 {
    let least = duration * 72. / f64::from(width);
    let steps = [
        1., 2., 5., 10., 15., 30., 60., 120., 300., 600., 900., 1800.,
    ];
    let step = steps.into_iter().find(|&step| step >= least);
    step.unwrap_or_else(|| (least / 3600.).ceil() * 3600.)
}

fn scale_text(seconds: f64) -> String {
    let s = seconds.round() as u64;
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", s / 60 % 60, s % 60),
    }
}

/// Draws in pixels from the top left corner of `bounds`.
struct Pen<'a> {
    bounds: Bounds<Pixels>,
    window: &'a mut Window,
    cx: &'a mut App,
}

impl Pen<'_> {
    fn area(&self, from: f32, to: f32, top: f32, bottom: f32) -> Bounds<Pixels> {
        let at = self.bounds.origin + point(px(from), px(top));
        Bounds::new(at, size(px((to - from).max(1.)), px(bottom - top)))
    }

    fn block(&mut self, from: f32, to: f32, top: f32, bottom: f32, color: impl Into<Background>) {
        let area = self.area(from, to, top, bottom);
        self.window.paint_quad(fill(area, color));
    }

    /// Text that is cut off at `to`.
    fn text(&mut self, text: String, from: f32, to: f32, top: f32, height: f32, color: u32) {
        let run = TextRun {
            len: text.len(),
            font: self.window.text_style().font(),
            color: rgb(color).into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = (self.window.text_system()).shape_line(text.into(), px(height), &[run], None);
        let area = self.area(from, to, top, top + height * 1.4);
        let mask = Some(ContentMask { bounds: area });
        self.window.with_content_mask(mask, |window| {
            let _ = line.paint(
                area.origin,
                area.size.height,
                TextAlign::Left,
                None,
                window,
                self.cx,
            );
        });
    }
}

pub fn paint(
    bounds: Bounds<Pixels>,
    edit: &Edit,
    keys: &Keys,
    time: f64,
    window: &mut Window,
    cx: &mut App,
) {
    let mut pen = Pen { bounds, window, cx };
    let width = f32::from(bounds.size.width);
    let duration = edit.duration();
    if duration <= 0. || width < 1. {
        return pen.block(0., width, SCALE, HEIGHT, rgb(WELL));
    }
    let x = |t: f64| (t / duration).clamp(0., 1.) as f32 * width;

    let step = scale_step(duration, width);
    for i in 0..=(duration / step) as u32 {
        let time = f64::from(i) * step;
        let at = x(time);
        pen.block(at, at + 1., SCALE - 6., SCALE, rgb(QUIET));
        if at + 48. < width {
            pen.text(scale_text(time), at + 5., at + 60., 1., 12., QUIET);
        }
    }

    pen.block(0., width, SCALE, HEIGHT, rgb(FILM));
    if let Some((a, b)) = edit.selection() {
        pen.block(x(a), x(b), SCALE, HEIGHT, rgb(MARK));
    }
    if let Some((from, to)) = edit.stays(keys) {
        pen.block(x(from), x(to), SCALE, HEIGHT, rgb(FILM));
        pen.block(
            x(from),
            x(to),
            SCALE,
            HEIGHT,
            pattern_slash(rgb(MARK), 4., 4.),
        );
    }
    // More keyframes than this would only be a solid bar.
    if (keys.times.len() as f32) < width / 4. {
        for &key in &keys.times {
            pen.block(x(key), x(key) + 1., HEIGHT - 9., HEIGHT, rgb(INK));
        }
    }
    for (i, (start, clip)) in edit.starts().enumerate() {
        let (from, to) = (x(start), x(start + clip.part.end - clip.part.start));
        if i > 0 {
            pen.block(from - 1., from + 1., SCALE, HEIGHT, rgb(WELL));
        }
        if to - from > 32. {
            let name = clip.source.file_name().unwrap_or_default();
            let name = name.to_string_lossy();
            let text = if edit.clips.len() > 1 {
                format!("{}  {name}", i + 1)
            } else {
                name.into()
            };
            pen.text(text, from + 7., to - 5., SCALE + 3., 13., INK);
        }
    }
    for (i, &(from, to)) in edit.picks.iter().enumerate() {
        let (from, to) = (x(from), x(to));
        pen.block(from, to, SCALE + 23., SCALE + 38., rgb(PICK));
        pen.text(format!("{}", i + 1), from + 7., to, SCALE + 22., 12., INK);
    }
    // The flags stand outside of the selection, so that they never cover each other.
    for (letter, edge, left) in [("A", edit.a, true), ("B", edit.b, false)] {
        let Some(edge) = edge else { continue };
        let at = x(edge);
        pen.block(at - 1., at + 1., 0., HEIGHT, rgb(INK));
        let from = if left { at - 16. } else { at };
        let from = from.clamp(0., (width - 16.).max(0.));
        pen.block(from, from + 16., 0., SCALE - 3., rgb(MARK));
        pen.text(letter.into(), from + 4., from + 16., -0.5, 13., INK);
    }

    let at = x(time);
    pen.block(at - 1., at + 1., SCALE - 4., HEIGHT, rgb(NEEDLE));
    let mut head = PathBuilder::fill();
    let corner = |x: f32, y: f32| bounds.origin + point(px(at + x), px(SCALE + y));
    head.move_to(corner(-6., -8.));
    head.line_to(corner(6., -8.));
    head.line_to(corner(0., 2.));
    head.close();
    if let Ok(head) = head.build() {
        pen.window.paint_path(head, rgb(NEEDLE));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> Keys {
        Keys {
            times: vec![0., 2., 4., 6., 8.],
            complete: true,
        }
    }

    /// 10 s of one file with keyframes every 2 s.
    fn edit() -> Edit {
        Edit {
            clips: vec![clip("1", 0., 10.)],
            ..Default::default()
        }
    }

    fn clip(source: &str, start: f64, end: f64) -> Clip {
        let part = Part {
            start,
            end,
            gap: 2.,
        };
        Clip {
            source: source.into(),
            part,
        }
    }

    #[test]
    fn finds_keyframes() {
        let k = keys();
        assert_eq!(
            (k.at(5.), k.at(4.), k.at(3.9996)),
            (Some(4.), Some(4.), Some(4.))
        );
        assert_eq!((k.before(4.), k.before(0.)), (Some(2.), None));
        assert_eq!((k.after(4.), k.after(8.)), (Some(6.), None));
    }

    #[test]
    fn deletes_across_files_and_undoes() {
        let mut e = edit();
        e.append(vec![clip("2", 0., 10.)]);
        // Second file at 10 s, so its keyframes are at 10, 12, 14...
        (e.a, e.b) = (Some(1.), Some(15.));
        let k = e.keys(|_| keys());
        assert_eq!(k.times, [0., 2., 4., 6., 8., 10., 12., 14., 16., 18.]);
        assert_eq!(e.delete(&k), Ok((1., 1.)));
        assert_eq!(e.clips, [clip("1", 0., 1.), clip("2", 4., 10.)]);
        assert_eq!(e.keys(|_| keys()).times, [0., 1., 3., 5.]);

        // Within the second file, whose times are moved now, up to the end.
        e.a = Some(4.);
        assert_eq!(e.delete(&e.keys(|_| keys())), Ok((4., 0.)));
        assert_eq!(e.clips, [clip("1", 0., 1.), clip("2", 4., 7.)]);
        assert!(e.undo() && e.undo() && e.undo() && !e.undo());
        assert_eq!(e.clips, edit().clips);
    }

    #[test]
    fn deletes_up_to_the_last_picture() {
        let mut e = edit();
        (e.a, e.b) = (Some(5.), Some(10. - 1. / 30.));
        assert_eq!(e.delete(&keys()), Ok((5., 0.)));
        assert_eq!(e.clips, [clip("1", 0., 5.)]);
    }

    #[test]
    fn refuses_impossible_deletes() {
        let try_delete = |a, b, keys: &Keys| {
            let mut e = edit();
            (e.a, e.b) = (a, b);
            let result = e.delete(keys);
            assert!(result.is_ok() || e.clips == edit().clips);
            result
        };
        assert!(try_delete(None, None, &keys()).is_err());
        assert!(try_delete(Some(4.5), Some(5.5), &keys()).is_err());
        assert!(try_delete(Some(0.), None, &keys()).is_err());
        let reading = Keys {
            times: vec![0., 2.],
            complete: false,
        };
        assert!(try_delete(Some(1.), Some(5.), &reading).is_err());
        // While the first file is being read, nothing is known about the second.
        let mut e = edit();
        e.append(vec![clip("2", 0., 10.)]);
        let k = e.keys(|p| {
            if p == Path::new("1") {
                reading.clone()
            } else {
                keys()
            }
        });
        assert_eq!((k.times, k.complete), (vec![0., 2.], false));
    }

    #[test]
    fn shows_what_deleting_would_leave() {
        let mut e = edit();
        assert_eq!(e.stays(&keys()), None);
        (e.a, e.b) = (Some(1.), Some(5.));
        assert_eq!(e.stays(&keys()), Some((4., 5.)));
        assert_eq!(e.clone().delete(&keys()), Ok((1., 1.)));
        // Nothing can be deleted here.
        e.a = Some(4.5);
        assert_eq!(e.stays(&keys()), Some((4.5, 5.)));
        e.b = Some(6.);
        assert_eq!(e.stays(&keys()), None);
        e.b = None;
        assert_eq!(e.stays(&keys()), None, "goes to the end");
    }

    #[test]
    fn numbers_on_the_scale_have_room() {
        assert_eq!(scale_step(40., 1256.), 5.);
        for duration in [0.5, 7., 90., 5400., 40_000., 400_000.] {
            for width in [200., 1256., 2560.] {
                let step = scale_step(duration, width);
                assert!(step / duration * f64::from(width) >= 71.9);
            }
        }
        assert_eq!(
            (scale_text(65.), scale_text(3723.)),
            ("1:05".into(), "1:02:03".into())
        );
    }

    #[test]
    fn joins_picked_clips_in_order() {
        let mut e = edit();
        (e.a, e.b) = (Some(7.), Some(9.));
        assert_eq!(e.pick(&keys()), Ok(1.), "begins 1 s before A");
        (e.a, e.b) = (Some(2.), Some(3.));
        let marked = e.only_marked(&keys());
        assert_eq!(marked, Ok((vec![clip("1", 2., 3.)], 0.)));
        assert_eq!(e.pick(&keys()), Ok(0.));
        e.join_picks(&keys()).unwrap();
        assert_eq!(e.clips, [clip("1", 6., 9.), clip("1", 2., 3.)]);
        assert_eq!(e.duration(), 4.);
        assert!(e.undo());
        assert_eq!((e.clips, e.picks.len()), (edit().clips, 2));
    }
}
