//! A page that may be too tall for its screen. The window then shows part of
//! it, and the rest scrolls below the heading. Lists on it scroll by rows.

use tiny_skia::{IntRect, Pixmap, PixmapPaint, Transform};
use winit::event::MouseScrollDelta;

use crate::draw::{Canvas, Theme, with_alpha};

/// The heading, which stays at the top while the rest scrolls
pub const HEADER_H: f32 = 64.0;

pub struct Page {
    /// How far it is scrolled, when it is taller than the window
    pub scroll: f32,
    /// The tallest the window's content may be on its screen
    pub max_view: f32,
}

impl Page {
    pub fn new() -> Self {
        Page {
            scroll: 0.0,
            max_view: f32::MAX,
        }
    }

    /// The window's content height for a page of `height`: all of it, or less
    /// on a small screen
    pub fn view_height(&self, height: f32) -> f32 {
        height.min(self.max_view)
    }

    /// Scrolls by `px` as far as a page of `height` goes, which may have
    /// changed; false when it did not move. The pointer stays put on screen
    /// while the page moves under it.
    pub fn scroll_by(&mut self, px: f32, height: f32, cursor: &mut Option<(f32, f32)>) -> bool {
        let on_screen = cursor.map(|p| self.to_view(p));
        let before = self.scroll;
        self.scroll = (before + px).clamp(0.0, height - self.view_height(height));
        *cursor = on_screen.map(|p| self.to_page(p));
        self.scroll != before
    }

    /// A point in the window's content to one on the page
    pub fn to_page(&self, p: (f32, f32)) -> (f32, f32) {
        if p.1 < HEADER_H {
            p
        } else {
            (p.0, p.1 + self.scroll)
        }
    }

    /// A point on the page to one in the window's content
    pub fn to_view(&self, p: (f32, f32)) -> (f32, f32) {
        if p.1 < HEADER_H {
            p
        } else {
            (p.0, p.1 - self.scroll)
        }
    }

    /// Where to draw the whole page before `show` puts it in `pix` (the
    /// window's content). `None` when it fits there as it is.
    pub fn whole(&self, pix: &Pixmap, height: f32, scale: f32) -> Option<Pixmap> {
        if height <= self.view_height(height) + 0.5 {
            return None;
        }
        Pixmap::new(pix.width(), (height * scale).ceil() as u32)
    }

    /// Draws the part of the page in view, with a scroll bar
    pub fn show(&self, page: &Pixmap, height: f32, c: &mut Canvas, t: &Theme) {
        let (scale, view_h) = (c.scale, self.view_height(height));
        let width = page.width() as f32 / scale;
        let mut put = |part: &Pixmap, y: i32| {
            c.pix.draw_pixmap(
                0,
                y,
                part.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
        };
        put(page, -(self.scroll * scale).round() as i32);
        if self.scroll > 0.0 {
            // The heading over it, as it is at the top
            let header = (HEADER_H * scale).round() as u32;
            let header = IntRect::from_xywh(0, 0, page.width(), header);
            if let Some(top) = header.and_then(|r| page.clone_rect(r)) {
                put(&top, 0);
            }
            c.hline(0.0, width, HEADER_H, t.border);
        }
        let track = view_h - HEADER_H;
        let thumb = (track * view_h / height).max(32.0);
        let y = HEADER_H + (track - thumb) * self.scroll / (height - view_h);
        c.fill_rrect(
            width - 7.0,
            y + 2.0,
            4.0,
            thumb - 4.0,
            2.0,
            with_alpha(t.dim, 0.5),
        );
    }
}

/// What the wheel or a trackpad scrolls by
#[derive(Clone, Copy)]
pub struct Turn {
    /// Down the page
    pub px: f32,
    /// A notch of a mouse wheel, which is a row of a list
    notch: bool,
}

impl Turn {
    pub fn new(delta: MouseScrollDelta, scale: f64) -> Self {
        let (px, notch) = match delta {
            MouseScrollDelta::LineDelta(_, y) => (-y * 48.0, true),
            MouseScrollDelta::PixelDelta(p) => ((-p.y / scale) as f32, false),
        };
        Turn { px, notch }
    }
}

/// How far a trackpad scrolls for a row of a list
const ROW: f32 = 40.0;

/// Scrolls lists by whole rows. A trackpad sends a few pixels at a time, so
/// what does not make a row yet is kept.
#[derive(Default)]
pub struct ListWheel {
    rest: f32,
}

impl ListWheel {
    /// The pointer left the list
    pub fn reset(&mut self) {
        self.rest = 0.0;
    }

    /// Scrolls the list that starts at row `first`, or at `last` when it is
    /// at its end. True if it moved, `None` if it goes no further that way:
    /// then the page may.
    pub fn turn(&mut self, turn: Turn, first: &mut usize, last: usize) -> Option<bool> {
        let (up, down) = (turn.px < 0.0, turn.px > 0.0);
        if (up && *first == 0) || (down && *first >= last) {
            self.reset();
            return None;
        }
        if turn.notch || self.rest * turn.px < 0.0 {
            self.reset();
        }
        let rows = if turn.notch {
            down as isize - up as isize
        } else {
            self.rest += turn.px;
            let rows = (self.rest / ROW).trunc();
            self.rest -= rows * ROW;
            rows as isize
        };
        let next = first.saturating_add_signed(rows).min(last);
        let moved = next != *first;
        *first = next;
        Some(moved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::dpi::PhysicalPosition;

    /// Two fingers moving the content up by `px` on a screen of scale 2
    fn swipe(px: f64) -> Turn {
        let delta = PhysicalPosition::new(0.0, -px * 2.0);
        Turn::new(MouseScrollDelta::PixelDelta(delta), 2.0)
    }

    #[test]
    fn slow_scrolling_adds_up_to_rows() {
        let (mut wheel, mut first) = (ListWheel::default(), 0);
        let moved: Vec<_> = (0..8)
            .map(|_| wheel.turn(swipe(15.0), &mut first, 9))
            .collect();
        assert_eq!(first, 3, "120 px");
        assert!(moved.iter().all(|m| m.is_some()), "none is for the page");
        assert_eq!(moved.iter().filter(|m| **m == Some(true)).count(), 3);
        // The other way starts anew, and so does another list
        wheel.turn(swipe(39.0), &mut first, 9);
        wheel.turn(swipe(-39.0), &mut first, 9);
        assert_eq!(first, 3);
        wheel.reset();
        wheel.turn(swipe(-39.0), &mut first, 9);
        assert_eq!(first, 3);
        wheel.turn(swipe(-1.0), &mut first, 9);
        assert_eq!(first, 2);
    }

    #[test]
    fn the_page_gets_what_a_list_cannot_use() {
        let (mut wheel, mut first) = (ListWheel::default(), 0);
        assert_eq!(wheel.turn(swipe(-5.0), &mut first, 2), None);
        assert_eq!(wheel.turn(swipe(500.0), &mut first, 2), Some(true));
        assert_eq!(first, 2);
        assert_eq!(wheel.turn(swipe(5.0), &mut first, 2), None);
        // Nothing of it is left for the way back
        assert_eq!(wheel.turn(swipe(-39.0), &mut first, 2), Some(false));
        // Everything fits
        assert_eq!(wheel.turn(swipe(50.0), &mut 0, 0), None);
    }

    #[test]
    fn a_notch_is_a_row() {
        let (mut wheel, mut first) = (ListWheel::default(), 0);
        let notch = |x, y| Turn::new(MouseScrollDelta::LineDelta(x, y), 1.0);
        for y in [-1.0, -3.0, -0.1] {
            assert_eq!(wheel.turn(notch(0.0, y), &mut first, 9), Some(true));
        }
        assert_eq!(first, 3);
        // Sideways is no way to scroll a list
        assert_eq!(wheel.turn(notch(1.0, 0.0), &mut first, 9), Some(false));
        assert_eq!(first, 3);
    }
}
