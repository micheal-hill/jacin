//! The toolbar for editing in the text field itself, and the block cursor
//!
//! What the toolbar shows (`Toolbar`) and where it goes (`toolbar_place`) are
//! independent of each other.

use serde::Serialize;
use tiny_skia::{Color, Paint, Pixmap, Rect, Transform};

use super::layout::{Rgba, mode_color, rgba};
use super::text_render::{TextRenderer, draw_border};
use super::theme::Theme;
use crate::config::ToolbarPosition;
use crate::field::Area;
use crate::neovim::Mode;

const PADDING: f32 = 8.0;
/// Space between the toolbar and the field
const GAP: i32 = 4;
/// A search box can be much narrower than a message
const MIN_WIDTH: i32 = 420;
/// How much of the text shows through the block cursor
const BLOCK_OPACITY: f32 = 0.45;
/// Width of the block cursor where there's no character, for its height
const EMPTY_CELL: f32 = 0.45;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Toolbar {
    pub mode: Mode,
    /// Such as "NORMAL". Empty when only a message is shown.
    pub label: String,
    pub recording: String,
    /// The command line, a message, or the keys of an unfinished command
    pub text: String,
    /// Byte offset of the cursor in `text`
    pub cursor: Option<usize>,
    /// Such as "3:14"
    pub position: String,
}

pub fn toolbar_height(renderer: &TextRenderer) -> i32 {
    renderer.line_height().ceil() as i32 + 6
}

/// Position and width of the toolbar, relative to the window, if it isn't
/// hidden. If the field has no room on the wanted side, it's on the other
/// side. Without a field, or room on either side, it's at the bottom of the
/// window.
pub fn toolbar_place(
    position: ToolbarPosition,
    field: Option<Area>,
    window: (i32, i32),
    height: i32,
) -> Option<(i32, i32, u32)> {
    let bottom = (window.1 - height - GAP).max(0);
    let [x, y, width, field_height] = field.unwrap_or([GAP, 0, window.0 - 2 * GAP, 0]);
    let width = width.max(MIN_WIDTH).min(window.0).max(1);
    let x = x.min(window.0 - width).max(0);
    let below = Some(y + field_height + GAP).filter(|y| y + height <= window.1);
    let above = Some(y - GAP - height).filter(|&y| y >= 0);
    let beside = match position {
        ToolbarPosition::Above => above.or(below),
        ToolbarPosition::Below => below.or(above),
        ToolbarPosition::Hidden => return None,
    };
    let y = beside.filter(|_| field.is_some()).unwrap_or(bottom);
    Some((x, y, width as u32))
}

pub fn draw_toolbar(
    toolbar: &Toolbar,
    width: u32,
    theme: &Theme,
    renderer: &mut TextRenderer,
) -> Option<Pixmap> {
    let height = toolbar_height(renderer) as u32;
    let mut pixmap = Pixmap::new(width, height)?;
    let (bg, fg) = (theme.bg, rgba(theme.msg));
    pixmap.fill(rgba((bg.0, bg.1, bg.2, 255)));
    // Like the popup's text rows
    let baseline = ((height as f32 + renderer.line_height() * 0.5) / 2.0).round();
    let mut x = PADDING;
    if !toolbar.label.is_empty() {
        let color = mode_color(toolbar.mode, theme.border);
        let label_width = renderer.measure_text(&toolbar.label) + 2.0 * PADDING;
        fill(
            &mut pixmap,
            [0.0, 0.0, label_width, height as f32],
            rgba(color),
        );
        renderer.draw_text(
            &mut pixmap,
            &toolbar.label,
            x,
            baseline,
            rgba(readable(color)),
        );
        x = label_width + PADDING;
    }
    if !toolbar.recording.is_empty() {
        let text = format!("recording @{}", toolbar.recording);
        renderer.draw_text(&mut pixmap, &text, x, baseline, rgba(theme.recording));
        x += renderer.measure_text(&text) + PADDING;
    }
    let position_width = renderer.measure_text(&toolbar.position);
    let end = width as f32 - PADDING - position_width;
    renderer.draw_text(&mut pixmap, &toolbar.position, end, baseline, fg);

    let line = toolbar.text.replace('\n', "  ");
    let cursor = toolbar.cursor.filter(|&at| line.is_char_boundary(at));
    let (text, cursor) = fit(&line, cursor, end - PADDING - x, renderer);
    if let Some(at) = cursor {
        let left = x + renderer.measure_text(&text[..at]);
        let cell = renderer.measure_text(" ");
        let color = theme.cursor.map_or(theme.fg, |pair| pair.bg);
        let area = [left, 3.0, cell, height as f32 - 6.0];
        fill(&mut pixmap, area, faded(color, BLOCK_OPACITY));
    }
    renderer.draw_text(&mut pixmap, &text, x, baseline, fg);
    draw_border(&mut pixmap, width, height, rgba(theme.border));
    Some(pixmap)
}

/// The part of the text that fits: the start, or what is before the cursor
fn fit(
    text: &str,
    cursor: Option<usize>,
    room: f32,
    renderer: &mut TextRenderer,
) -> (String, Option<usize>) {
    let mut kept = text.to_string();
    let mut cursor = cursor;
    if let Some(at) = cursor.as_mut() {
        while *at > 0 && renderer.measure_text(&kept[..*at]) + renderer.measure_text(" ") > room {
            let first = kept.remove(0);
            *at -= first.len_utf8();
        }
    }
    let shortened = renderer.measure_text(&kept) > room;
    while !kept.is_empty() && renderer.measure_text(&kept) + renderer.measure_text("…") > room {
        if !shortened || cursor == Some(kept.len()) {
            break;
        }
        kept.pop();
    }
    if shortened && cursor != Some(kept.len()) {
        kept.push('…');
    }
    (kept, cursor)
}

/// The block cursor for a character: its area, relative to the window, and
/// its picture
pub fn draw_block([x, y, width, height]: Area, mode: Mode) -> Option<([i32; 2], Pixmap)> {
    let width = match width {
        0 => (height as f32 * EMPTY_CELL).round() as i32,
        width => width,
    };
    let mut pixmap = Pixmap::new(width.max(1) as u32, u32::try_from(height).ok()?)?;
    // Not the colorscheme's cursor, which may not be visible on the application
    let color = mode_color(mode, Theme::default().border);
    pixmap.fill(faded(color, BLOCK_OPACITY));
    Some(([x, y], pixmap))
}

fn faded(color: Rgba, opacity: f32) -> Color {
    let mut color = rgba((color.0, color.1, color.2, 255));
    color.set_alpha(opacity);
    color
}

/// Black or white, whichever is easier to read on a color
fn readable((r, g, b, _): Rgba) -> Rgba {
    let brightness = 299 * r as u32 + 587 * g as u32 + 114 * b as u32;
    if brightness > 128_000 {
        (0, 0, 0, 255)
    } else {
        (255, 255, 255, 255)
    }
}

fn fill(pixmap: &mut Pixmap, [x, y, width, height]: [f32; 4], color: Color) {
    let mut paint = Paint::default();
    paint.set_color(color);
    if let Some(rect) = Rect::from_xywh(x.round(), y.round(), width.round(), height.round()) {
        pixmap.fill_rect(rect, &paint, Transform::identity(), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ABOVE: ToolbarPosition = ToolbarPosition::Above;
    const BELOW: ToolbarPosition = ToolbarPosition::Below;

    fn place(position: ToolbarPosition, field: Area) -> (i32, i32, u32) {
        toolbar_place(position, Some(field), (1000, 800), 24).unwrap()
    }

    #[test]
    fn toolbar_is_beside_the_field() {
        assert_eq!(place(ABOVE, [100, 200, 600, 40]), (100, 172, 600));
        assert_eq!(place(BELOW, [100, 200, 600, 40]), (100, 244, 600));
    }

    #[test]
    fn toolbar_goes_to_the_other_side_without_room() {
        assert_eq!(place(ABOVE, [100, 10, 600, 40]), (100, 54, 600));
        assert_eq!(place(BELOW, [100, 760, 600, 40]), (100, 732, 600));
        // The field fills the window
        assert_eq!(place(ABOVE, [0, 0, 1000, 800]), (0, 772, 1000));
        assert_eq!(place(BELOW, [0, 0, 1000, 800]), (0, 772, 1000));
    }

    #[test]
    fn toolbar_without_a_field_is_at_the_bottom_of_the_window() {
        for position in [ABOVE, BELOW] {
            let place = toolbar_place(position, None, (1000, 800), 24);
            assert_eq!(place, Some((4, 772, 992)));
        }
    }

    #[test]
    fn toolbar_can_be_hidden() {
        let field = Some([100, 200, 600, 40]);
        let place = toolbar_place(ToolbarPosition::Hidden, field, (1000, 800), 24);
        assert_eq!(place, None);
    }

    #[test]
    fn toolbar_for_a_narrow_field_stays_in_the_window() {
        assert_eq!(place(BELOW, [900, 10, 90, 20]), (580, 34, 420));
        let place = toolbar_place(BELOW, Some([10, 10, 90, 20]), (200, 100), 24);
        assert_eq!(place, Some((0, 34, 200)));
    }

    #[test]
    fn long_text_is_cut_off() {
        let Some(mut renderer) = TextRenderer::new_monospace_with_family(16.0, None) else {
            return;
        };
        // The font may not be monospace, so how much is kept varies
        let room = renderer.measure_text("mmmmmm") + 0.1;
        let mut fit = |text: &str, cursor| {
            let (kept, at) = fit(text, cursor, room, &mut renderer);
            assert!(renderer.measure_text(&kept) <= room, "{kept} is too long");
            (kept, at)
        };
        assert_eq!(fit("mmmmmm", None), ("mmmmmm".into(), None));
        let (kept, _) = fit("mmmmmmmm", None);
        assert!(kept.starts_with("mmm") && kept.ends_with('…'), "{kept}");
        // The cursor stays in view
        let (kept, at) = fit("/mmmmmmmn", Some(9));
        assert!(kept.ends_with("mmmn"), "{kept}");
        assert_eq!(at, Some(kept.len()));
        assert_eq!(fit("/añb", Some(4)), ("/añb".into(), Some(4)));
    }

    #[test]
    fn block_for_a_missing_character_has_a_width() {
        let ([x, y], pixmap) = draw_block([5, 6, 0, 20], Mode::Normal).unwrap();
        assert_eq!((x, y, pixmap.width(), pixmap.height()), (5, 6, 9, 20));
        assert!(draw_block([5, 6, 7, -1], Mode::Normal).is_none());
    }
}
