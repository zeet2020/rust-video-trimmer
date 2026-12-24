//! The clips that make up the result, one after the other, and drawing them.
//! Times are seconds from the start of the first clip, unless they belong to a `Part`.

use std::path::Path;

use gpui::{Bounds, Pixels, Window, fill, point, px, rgb, rgba, size};

use crate::ffmpeg::{Clip, Part};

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

pub fn paint(bounds: Bounds<Pixels>, edit: &Edit, keys: &Keys, time: f64, window: &mut Window) {
    window.paint_quad(fill(bounds, rgb(0x3a3a3a)));
    let duration = edit.duration();
    if duration <= 0. {
        return;
    }
    let width = f32::from(bounds.size.width);
    let x = |t: f64| (t / duration).clamp(0., 1.) as f32 * width;
    let mut block = |from: f32, to: f32, top: f32, bottom: f32, color| {
        let height = bounds.size.height;
        let at = bounds.origin + point(px(from), height * top);
        let block = size(px((to - from).max(1.)), height * (bottom - top));
        window.paint_quad(fill(Bounds::new(at, block), color));
    };
    block(0., width, 0., 1., rgb(0x2f6fd0));
    // More keyframes than this would only be a solid bar.
    if (keys.times.len() as f32) < width / 4. {
        for &key in &keys.times {
            block(x(key), x(key) + 1., 0.7, 1., rgb(0xb8d4ff));
        }
    }
    for (start, _) in edit.starts().skip(1) {
        block(x(start) - 1., x(start) + 1., 0., 1., rgb(0x101010));
    }
    for &(from, to) in &edit.picks {
        block(x(from), x(to), 0., 0.2, rgb(0x34d399));
    }
    if let Some((a, b)) = edit.selection() {
        block(x(a), x(b), 0., 1., rgba(0xffffff50));
        // The part of the selection that deleting would leave.
        if !edit.to_end(b)
            && let Some(key) = keys.at(b)
            && key < b - SAME
        {
            block(x(key.max(a)), x(b), 0., 0.3, rgb(0xf59e0b));
        }
        for edge in [edit.a, edit.b].into_iter().flatten() {
            block(x(edge) - 1., x(edge) + 1., 0., 1., rgb(0xfacc15));
        }
    }
    block(x(time) - 1., x(time) + 1., 0., 1., rgb(0xffffff));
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
