//! Button icons, drawn on a 24x24 grid. GPUI uses only the shape and colours it with the text colour.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

pub struct Icons;

impl AssetSource for Icons {
    fn load(&self, name: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(shape(name).map(|shape| {
            let svg = format!(
                r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="#000" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">{shape}</svg>"##
            );
            Cow::Owned(svg.into_bytes())
        }))
    }

    fn list(&self, _: &str) -> Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

fn shape(name: &str) -> Option<&'static str> {
    Some(match name {
        "open" => r#"<path d="M3 19V5h6l2 3h10v11z"/>"#,
        "key-back" => r##"<path d="M5 5v14"/><path fill="#000" d="M19 5v14L9 12z"/>"##,
        "frame-back" => r#"<path d="M15 5l-7 7 7 7"/>"#,
        "play" => r##"<path fill="#000" d="M7 4l13 8-13 8z"/>"##,
        "pause" => r##"<path fill="#000" d="M6 5h3v14H6zM15 5h3v14h-3z"/>"##,
        "jump-back" => r#"<path d="M12 5l-7 7 7 7M19 5l-7 7 7 7"/>"#,
        "jump-forward" => r#"<path d="M5 5l7 7-7 7M12 5l7 7-7 7"/>"#,
        "frame-forward" => r#"<path d="M9 5l7 7-7 7"/>"#,
        "key-forward" => r##"<path d="M19 5v14"/><path fill="#000" d="M5 5v14l10-7z"/>"##,
        // The letters stand inside the bracket that opens or closes the selection.
        "set-a" => r#"<path d="M7 3H3v18h4M10 17l5-11 5 11M12 13.5h6"/>"#,
        "set-b" => {
            r#"<path d="M17 3h4v18h-4M5 6v11h5a2.8 2.8 0 0 0 0-5.6H5M5 6h4.3a2.7 2.7 0 0 1 0 5.4"/>"#
        }
        "delete" => r#"<path d="M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13M10 11v5M14 11v5"/>"#,
        "undo" => r#"<path d="M8 4L4 8l4 4M4 8h10a5.5 5.5 0 0 1 0 11H8"/>"#,
        "save" => r#"<path d="M4 4h13l3 3v13H4zM8 4v5h7V4M7 20v-7h10v7"/>"#,
        "save-ab" => r#"<path d="M7 3H3v18h4M17 3h4v18h-4M12 6v10M8 12.5l4 4 4-4"/>"#,
        "add-clip" => r#"<path d="M7 3H3v18h4M17 3h4v18h-4M12 8v8M8 12h8"/>"#,
        "add-files" => r#"<path d="M13 3H5v18h14V9zM13 3v6h6M12 12v6M9 15h6"/>"#,
        "export" => r#"<path d="M4 4h6v6H4zM4 14h6v6H4zM10 7h4v10h-4M14 12h7M18 9l3 3-3 3"/>"#,
        "up" => r#"<path d="M5 15l7-7 7 7"/>"#,
        "down" => r#"<path d="M5 9l7 7 7-7"/>"#,
        "cancel" => r#"<path d="M6 6l12 12M18 6L6 18"/>"#,
        "minimise" => r#"<path d="M5 18h14"/>"#,
        "maximise" => r#"<path d="M5 5h14v14H5z"/>"#,
        "close" => r#"<path d="M6 6l12 12M18 6L6 18"/>"#,
        _ => return None,
    })
}
