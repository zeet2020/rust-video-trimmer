//! Colours and type. The model is a film editing table: a grey-green bench, black instrument
//! windows, a pale strip of film, a yellow grease pencil and a red needle.
//! Each accent means one thing, wherever it appears.

use std::sync::Arc;

use gpui::{Font, FontFeatures, FontWeight};

pub const BENCH: u32 = 0x323834;
pub const KEY: u32 = 0x464e49;
pub const KEY_OVER: u32 = 0x58625c;
pub const KEY_DOWN: u32 = 0x282d2a;
/// Behind the clock, the empty timeline and tooltips.
pub const WELL: u32 = 0x131614;

pub const TEXT: u32 = 0xe6e9e0;
pub const QUIET: u32 = 0xa5aea6;

/// What will be saved, and the key that saves it.
pub const FILM: u32 = 0xbcc6b8;
pub const FILM_OVER: u32 = 0xd3dbcf;
/// Writing on film.
pub const INK: u32 = 0x161a17;
/// A, B and what lies between.
pub const MARK: u32 = 0xf7c51e;
/// Clips picked with C.
pub const PICK: u32 = 0x4fb286;
/// The current time.
pub const NEEDLE: u32 = 0xe5432b;

pub const BARLOW: &[u8] = include_bytes!("../assets/Barlow-Medium.ttf");

/// All digits are equally wide, so that running times stand still.
pub fn font() -> Font {
    Font {
        weight: FontWeight::MEDIUM,
        features: FontFeatures(Arc::new(vec![("tnum".into(), 1)])),
        ..gpui::font("Barlow")
    }
}
