// SPDX-License-Identifier: GPL-3.0-only
//
//! The scroll state every scrollable pane shares: offset, viewport height,
//! thumb geometry, and the press and drag on a scrollbar.

use crate::input_map::PointerKind;

/// The thumb never gets shorter than this, in track pixels.
const MIN_THUMB_HEIGHT: f32 = 16.0;

/// `offset` clamped to `0 ..= max(content - viewport, 0)`.
pub fn clamp_scroll(offset: f32, content: f32, viewport: f32) -> f32 {
    offset.clamp(0.0, (content - viewport).max(0.0))
}

/// One pane's scroll offset and viewport height, with the grab of a
/// scrollbar drag in progress. Heights and offsets are in pixels; the
/// scrollbar track is as tall as the viewport.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ScrollState {
    pub offset: f32,
    pub viewport: f32,
    /// Where a live drag grabbed the thumb, measured from its top edge.
    pub grab: Option<f32>,
}

impl ScrollState {
    /// The thumb's `(top, height)` in track pixels; the whole track when
    /// there is no content.
    pub fn thumb(&self, content: f32) -> (f32, f32) {
        if content <= 0.0 {
            return (0.0, self.viewport);
        }
        let height = (self.viewport * self.viewport / content).max(MIN_THUMB_HEIGHT);
        (self.offset * self.viewport / content, height)
    }

    /// A press on the scrollbar. A press on the thumb grabs it where it is
    /// drawn. A press on the bare track grabs the thumb's centre and returns
    /// the offset that centres the thumb under the pointer, when that
    /// differs from the current one. Content that fits the viewport takes no
    /// grab. `Up` drops the grab; `Move` carries no motion and is ignored.
    pub fn press(&mut self, kind: PointerKind, mouse_y: f32, content: f32) -> Option<f32> {
        match kind {
            PointerKind::Down if content <= self.viewport => {
                self.grab = None;
                None
            }
            PointerKind::Down => {
                let (top, height) = self.thumb(content);
                if mouse_y >= top && mouse_y < top + height {
                    self.grab = Some(mouse_y - top);
                    return None;
                }
                self.grab = Some(height / 2.0);
                let target = self.offset_for_thumb_top(mouse_y - height / 2.0, content);
                (target != self.offset).then_some(target)
            }
            PointerKind::Up => {
                self.grab = None;
                None
            }
            PointerKind::Move => None,
        }
    }

    /// The offset that puts the thumb under the pointer at its grab point,
    /// or `None` with no drag live.
    pub fn drag(&self, mouse_y: f32, content: f32) -> Option<f32> {
        let grab = self.grab?;
        Some(self.offset_for_thumb_top(mouse_y - grab, content))
    }

    fn offset_for_thumb_top(&self, thumb_top: f32, content: f32) -> f32 {
        let viewport = self.viewport.max(1.0);
        clamp_scroll(thumb_top * content / viewport, content, self.viewport)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(offset: f32, viewport: f32) -> ScrollState {
        ScrollState {
            offset,
            viewport,
            grab: None,
        }
    }

    #[test]
    fn clamp_scroll_holds_the_offset_inside_the_content() {
        assert_eq!(clamp_scroll(-5.0, 930.0, 460.0), 0.0);
        assert_eq!(clamp_scroll(100.0, 930.0, 460.0), 100.0);
        assert_eq!(clamp_scroll(9999.0, 930.0, 460.0), 470.0);
        assert_eq!(clamp_scroll(50.0, 300.0, 460.0), 0.0, "content that fits");
    }

    #[test]
    fn scroll_state_thumb_follows_offset_and_keeps_a_minimum() {
        assert_eq!(state(0.0, 460.0).thumb(0.0), (0.0, 460.0), "empty list");
        let (top, height) = state(100.0, 460.0).thumb(930.0);
        assert!((top - 100.0 * 460.0 / 930.0).abs() < 1e-4);
        assert!((height - 460.0 * 460.0 / 930.0).abs() < 1e-4);
        assert_eq!(state(0.0, 100.0).thumb(1_000_000.0).1, 16.0);
        assert_eq!(state(0.0, 0.5).thumb(930.0).1, 16.0, "viewport below 1 px");
        let (_, whole) = state(0.0, 460.0).thumb(300.0);
        assert!(whole > 460.0, "content that fits draws a full-track thumb");
    }

    #[test]
    fn scroll_state_thumb_press_grabs_without_jumping() {
        let mut scroll = state(100.0, 460.0);
        let (top, height) = scroll.thumb(930.0);
        let press = top + height / 2.0;
        assert_eq!(scroll.press(PointerKind::Down, press, 930.0), None);
        assert!((scroll.grab.unwrap() - height / 2.0).abs() < 1e-3);
        let moved = scroll.drag(press + 40.0, 930.0).unwrap();
        assert!((moved - (100.0 + 40.0 * 930.0 / 460.0)).abs() < 1e-3);
    }

    #[test]
    fn scroll_state_track_press_centres_the_thumb_and_grabs_its_centre() {
        let mut scroll = state(0.0, 460.0);
        let (_, height) = scroll.thumb(930.0);
        let press = 300.0;
        let jumped = scroll.press(PointerKind::Down, press, 930.0).unwrap();
        assert!((jumped - (press - height / 2.0) * 930.0 / 460.0).abs() < 1e-3);
        assert_eq!(scroll.grab, Some(height / 2.0));
    }

    #[test]
    fn scroll_state_drag_clamps_at_both_ends() {
        let mut scroll = state(0.0, 460.0);
        scroll.press(PointerKind::Down, 10.0, 930.0);
        assert_eq!(scroll.drag(-500.0, 930.0), Some(0.0));
        assert_eq!(scroll.drag(5000.0, 930.0), Some(470.0));
    }

    #[test]
    fn scroll_state_release_drops_the_grab_and_move_leaves_it() {
        let mut scroll = state(0.0, 460.0);
        assert_eq!(scroll.drag(100.0, 930.0), None, "no grab, no drag");
        scroll.press(PointerKind::Down, 10.0, 930.0);
        scroll.press(PointerKind::Move, 300.0, 930.0);
        assert!(scroll.grab.is_some(), "Move carries no motion");
        scroll.press(PointerKind::Up, 300.0, 930.0);
        assert_eq!(scroll.grab, None);
        assert_eq!(scroll.drag(100.0, 930.0), None);
    }

    #[test]
    fn scroll_state_viewport_below_one_pixel_divides_by_one() {
        let mut scroll = state(0.0, 0.5);
        scroll.press(PointerKind::Down, 4.0, 930.0);
        // A quarter pixel of thumb travel scales by 930 / 1, not 930 / 0.5.
        assert_eq!(scroll.drag(4.25, 930.0), Some(232.5));
    }

    #[test]
    fn scroll_state_content_that_fits_takes_no_grab() {
        for content in [300.0, 460.0, 0.0] {
            let mut scroll = state(0.0, 460.0);
            scroll.grab = Some(5.0);
            assert_eq!(scroll.press(PointerKind::Down, 10.0, content), None);
            assert_eq!(
                scroll.grab, None,
                "content {content}: the press drops a grab"
            );
            assert_eq!(scroll.drag(400.0, content), None, "content {content}");
        }
    }
}
