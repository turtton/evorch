//! Where the canvas sits when the keyboard or a zoom changes what the person can see (plan v3
//! B1). The browser reports the visual viewport (what is on the screen: the layout viewport less
//! the on-screen keyboard, panned by the browser when a field is focused); the canvas follows it,
//! so the field being typed in, and the sheet at the bottom, stay in view.
//!
//! The arithmetic is here so that it is tested on the desktop; `browser::viewport` listens for the
//! browser's events and applies the box with the CSSOM.

/// What the browser reports, in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    /// The layout viewport (`window.innerWidth` and `innerHeight`).
    pub layout_width: f64,
    pub layout_height: f64,
    /// The visual viewport (`window.visualViewport`).
    pub width: f64,
    pub height: f64,
    pub offset_left: f64,
    pub offset_top: f64,
    /// The pinch zoom.
    pub scale: f64,
}

/// The box the canvas fills.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StageBox {
    pub left: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
}

/// A pinch zoom past this is the person looking closer, not the keyboard: the canvas keeps the
/// layout viewport, so that zooming does not lay the screen out again at every step.
const ZOOMED: f64 = 1.01;

/// The box the canvas fills for `viewport`.
pub fn stage_box(viewport: Viewport) -> StageBox {
    let usable = viewport.width > 0.0 && viewport.height > 0.0;
    if !usable || viewport.scale > ZOOMED {
        return StageBox {
            left: 0.0,
            top: 0.0,
            width: viewport.layout_width,
            height: viewport.layout_height,
        };
    }
    StageBox {
        left: viewport.offset_left.max(0.0),
        top: viewport.offset_top.max(0.0),
        // Never taller than the layout viewport (a browser that reports a larger visual one).
        width: viewport.width.min(viewport.layout_width),
        height: viewport.height.min(viewport.layout_height),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phone() -> Viewport {
        Viewport {
            layout_width: 390.0,
            layout_height: 800.0,
            width: 390.0,
            height: 800.0,
            offset_left: 0.0,
            offset_top: 0.0,
            scale: 1.0,
        }
    }

    // Given: the keyboard is closed
    // Then: the canvas fills the layout viewport
    #[test]
    fn without_a_keyboard_the_canvas_fills_the_window() {
        let stage = stage_box(phone());
        assert_eq!(
            (stage.left, stage.top, stage.width, stage.height),
            (0.0, 0.0, 390.0, 800.0)
        );
    }

    // Given: the keyboard takes the lower half (the visual viewport is shorter)
    // Then: the canvas ends where the keyboard begins, so the bottom sheet is above it
    #[test]
    fn the_canvas_ends_above_the_keyboard() {
        let stage = stage_box(Viewport {
            height: 480.0,
            ..phone()
        });
        assert_eq!((stage.top, stage.height), (0.0, 480.0));
    }

    // Given: the browser panned the visual viewport down to a focused field (iOS)
    // Then: the canvas moves with it, and keeps the visible height
    #[test]
    fn the_canvas_follows_the_pan_of_the_browser() {
        let stage = stage_box(Viewport {
            height: 450.0,
            offset_top: 120.0,
            ..phone()
        });
        assert_eq!((stage.top, stage.height), (120.0, 450.0));
    }

    // Given: the person pinch-zoomed
    // Then: the canvas stays as the layout viewport (zoom is not a reason to lay the screen out)
    #[test]
    fn a_pinch_zoom_does_not_resize_the_canvas() {
        let stage = stage_box(Viewport {
            width: 195.0,
            height: 400.0,
            offset_left: 50.0,
            offset_top: 80.0,
            scale: 2.0,
            ..phone()
        });
        assert_eq!(
            (stage.left, stage.top, stage.width, stage.height),
            (0.0, 0.0, 390.0, 800.0)
        );
    }

    // Given: a browser that reports no visual viewport size yet
    // Then: the layout viewport is used
    #[test]
    fn an_empty_report_falls_back_to_the_layout_viewport() {
        let stage = stage_box(Viewport {
            width: 0.0,
            height: 0.0,
            ..phone()
        });
        assert_eq!((stage.width, stage.height), (390.0, 800.0));
    }
}
