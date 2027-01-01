use egui::Color32;

/// The run phases the GUI shows, as one status vocabulary for badges, rows,
/// tooltips and notifications. `Stopped` is operator-stopped and resumable.
/// A run that waits is told apart by why: `Idle` finished its turn, `Question` and
/// `Approval` need the user (the two read as "Needs you" and differ in shape and hover),
/// and `Waiting` is any other wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadRunPhase {
    Stopped,
    Pending,
    Running,
    Waiting,
    Idle,
    Question,
    Approval,
    Done,
    Error,
}

impl ThreadRunPhase {
    /// The user has to act before the run goes on: an answer or an approval.
    pub const fn needs_user(self) -> bool {
        matches!(self, Self::Question | Self::Approval)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(non_snake_case)]
pub struct Palette {
    pub CANVAS: Color32,
    pub SURFACE: Color32,
    pub SURFACE_RAISED: Color32,
    pub OVERLAY: Color32,
    pub TEXT: Color32,
    pub TEXT_MUTED: Color32,
    pub BORDER: Color32,
    pub INPUT: Color32,
    pub ACCENT: Color32,
    pub ACCENT_FG: Color32,
    /// Link text, and a button's label in the accent colour. Graphite's `ACCENT` is too dark to be
    /// read as text (under 4.5:1 on its grounds).
    pub LINK: Color32,
    pub HOVER_ROW: Color32,
    pub ACTIVE_ROW: Color32,
    pub SELECTED_ROW: Color32,
    pub ERROR: Color32,
    pub ERROR_FG: Color32,
    pub ERROR_SURFACE: Color32,
    pub WARNING: Color32,
    pub WARNING_FG: Color32,
    pub WARNING_SURFACE: Color32,
    pub SUCCESS: Color32,
    pub INFO: Color32,
    pub RUNNING: Color32,
    pub WAITING: Color32,
    /// Thread row foreground / surface for an unanswered question.
    pub QUESTION_FG: Color32,
    pub QUESTION_SURFACE: Color32,
    /// Thread row foreground / surface for an unread report.
    pub UNREAD_FG: Color32,
    pub UNREAD_SURFACE: Color32,
    /// Thread row foreground / surface for work another process executes.
    pub EXTERNAL_WORKING_FG: Color32,
    pub EXTERNAL_WORKING_SURFACE: Color32,
    /// Foreground of a merged pull request (ADR 0043); always paired with the word and glyph.
    pub MERGED_FG: Color32,
    /// Background of a search match that is not the current one; `None` is `ACCENT` at 30%.
    pub SEARCH_MATCH: Option<Color32>,
}

impl Palette {
    pub const fn tokyo_night() -> Self {
        Self {
            CANVAS: Color32::from_rgb(0x1a, 0x1b, 0x26),
            SURFACE: Color32::from_rgb(0x1f, 0x23, 0x35),
            SURFACE_RAISED: Color32::from_rgb(0x29, 0x2e, 0x42),
            // Next blue-gray elevation: raised + (7, 7, 12), dark enough for `ERROR_FG` at 4.5:1.
            // folke's Moon `#2f334d` passes too, but buttons (raised) would fade into it.
            OVERLAY: Color32::from_rgb(0x30, 0x35, 0x4e),
            TEXT: Color32::from_rgb(0xc0, 0xca, 0xf5),
            // Official (enkia: Markdown text). folke's `dark5` #737aa2 is under 3:1 on `OVERLAY`.
            TEXT_MUTED: Color32::from_rgb(0x9a, 0xa5, 0xce),
            BORDER: Color32::from_rgb(0x29, 0x2e, 0x42),
            INPUT: Color32::from_rgb(0x16, 0x16, 0x1e),
            ACCENT: Color32::from_rgb(0x7a, 0xa2, 0xf7),
            LINK: Color32::from_rgb(0x7a, 0xa2, 0xf7),
            ACCENT_FG: Color32::from_rgb(0x1a, 0x1b, 0x26),
            HOVER_ROW: Color32::from_rgb(0x1f, 0x23, 0x35),
            ACTIVE_ROW: Color32::from_rgb(0x28, 0x34, 0x57),
            SELECTED_ROW: Color32::from_rgb(0x28, 0x34, 0x57),
            ERROR: Color32::from_rgb(0xdb, 0x4b, 0x4b),
            ERROR_FG: Color32::from_rgb(0xf7, 0x76, 0x8e),
            // Semantic surfaces: 85% canvas + 15% base role, rounded in sRGB.
            ERROR_SURFACE: Color32::from_rgb(0x37, 0x22, 0x2c),
            WARNING: Color32::from_rgb(0xff, 0x9e, 0x64),
            WARNING_FG: Color32::from_rgb(0xe0, 0xaf, 0x68),
            WARNING_SURFACE: Color32::from_rgb(0x3c, 0x2f, 0x2f),
            SUCCESS: Color32::from_rgb(0x9e, 0xce, 0x6a),
            INFO: Color32::from_rgb(0x2a, 0xc3, 0xde),
            RUNNING: Color32::from_rgb(0x7d, 0xcf, 0xff),
            WAITING: Color32::from_rgb(0x2a, 0xc3, 0xde),
            QUESTION_FG: Color32::from_rgb(0xff, 0x8a, 0xc7),
            // Semantic surfaces: 85% canvas + 15% base role, rounded in sRGB.
            QUESTION_SURFACE: Color32::from_rgb(0x3a, 0x25, 0x37),
            UNREAD_FG: Color32::from_rgb(0x7a, 0xa2, 0xf7),
            UNREAD_SURFACE: Color32::from_rgb(0x25, 0x2e, 0x48),
            EXTERNAL_WORKING_FG: Color32::from_rgb(0xbb, 0x9a, 0xf7),
            EXTERNAL_WORKING_SURFACE: Color32::from_rgb(0x30, 0x2c, 0x4b),
            MERGED_FG: Color32::from_rgb(0xbb, 0x9a, 0xf7),
            // The official search background `#3d59a1` at 50% over canvas. Opaque, so that the text on
            // it reads the same whatever is behind it.
            SEARCH_MATCH: Some(Color32::from_rgb(0x2c, 0x3a, 0x64)),
        }
    }

    /// Catppuccin Mocha: the official colours (`palette.json` 1.8.0 of
    /// <https://github.com/catppuccin/palette>) in the roles of the official style guide
    /// (`docs/style-guide.md` of <https://github.com/catppuccin/catppuccin>). A colour the
    /// palette does not name is an official colour at the stated opacity over Base.
    pub const fn catppuccin_mocha() -> Self {
        const BASE: Color32 = Color32::from_rgb(0x1e, 0x1e, 0x2e);
        const MANTLE: Color32 = Color32::from_rgb(0x18, 0x18, 0x25);
        const CRUST: Color32 = Color32::from_rgb(0x11, 0x11, 0x1b);
        const SURFACE_0: Color32 = Color32::from_rgb(0x31, 0x32, 0x44);
        const SURFACE_1: Color32 = Color32::from_rgb(0x45, 0x47, 0x5a);
        const SUBTEXT_0: Color32 = Color32::from_rgb(0xa6, 0xad, 0xc8);
        const TEXT: Color32 = Color32::from_rgb(0xcd, 0xd6, 0xf4);
        const LAVENDER: Color32 = Color32::from_rgb(0xb4, 0xbe, 0xfe);
        const BLUE: Color32 = Color32::from_rgb(0x89, 0xb4, 0xfa);
        const SAPPHIRE: Color32 = Color32::from_rgb(0x74, 0xc7, 0xec);
        const SKY: Color32 = Color32::from_rgb(0x89, 0xdc, 0xeb);
        const GREEN: Color32 = Color32::from_rgb(0xa6, 0xe3, 0xa1);
        const YELLOW: Color32 = Color32::from_rgb(0xf9, 0xe2, 0xaf);
        const RED: Color32 = Color32::from_rgb(0xf3, 0x8b, 0xa8);
        const MAUVE: Color32 = Color32::from_rgb(0xcb, 0xa6, 0xf7);
        const PINK: Color32 = Color32::from_rgb(0xf5, 0xc2, 0xe7);
        // Overlay 2 at 25%: the guide's selection background (20% - 30%).
        const SELECTION: Color32 = Color32::from_rgb(0x3b, 0x3d, 0x4f);
        Self {
            CANVAS: BASE,
            SURFACE: MANTLE,
            SURFACE_RAISED: SURFACE_0,
            // Menus and windows are a secondary pane (darker than Base), not a lighter Surface:
            // muted and red text fall under 4.5:1 on Surface 1.
            OVERLAY: MANTLE,
            TEXT,
            TEXT_MUTED: SUBTEXT_0,
            BORDER: SURFACE_1,
            INPUT: CRUST,
            ACCENT: BLUE,
            ACCENT_FG: BASE,
            LINK: BLUE,
            // Surface 0 at 50%, as the official VS Code port hovers a list row.
            HOVER_ROW: Color32::from_rgb(0x28, 0x28, 0x39),
            ACTIVE_ROW: SELECTION,
            SELECTED_ROW: SELECTION,
            ERROR: RED,
            ERROR_FG: RED,
            // Semantic surfaces: 85% Base + 15% of the foreground, rounded in sRGB.
            ERROR_SURFACE: Color32::from_rgb(0x3e, 0x2e, 0x40),
            WARNING: YELLOW,
            WARNING_FG: YELLOW,
            WARNING_SURFACE: Color32::from_rgb(0x3f, 0x3b, 0x41),
            SUCCESS: GREEN,
            INFO: SAPPHIRE,
            RUNNING: SKY,
            WAITING: LAVENDER,
            QUESTION_FG: PINK,
            QUESTION_SURFACE: Color32::from_rgb(0x3e, 0x37, 0x4a),
            UNREAD_FG: BLUE,
            UNREAD_SURFACE: Color32::from_rgb(0x2e, 0x35, 0x4d),
            EXTERNAL_WORKING_FG: MAUVE,
            EXTERNAL_WORKING_SURFACE: Color32::from_rgb(0x38, 0x32, 0x4c),
            MERGED_FG: MAUVE,
            // Blue at 25%: at 30% `TEXT` falls under 4.5:1 on a match on `ACTIVE_ROW`.
            SEARCH_MATCH: Some(Color32::from_rgba_premultiplied(34, 45, 63, 64)),
        }
    }

    pub const fn graphite() -> Self {
        Self {
            CANVAS: Color32::from_rgb(0x0a, 0x0a, 0x0a),
            SURFACE: Color32::from_rgb(0x11, 0x11, 0x11),
            SURFACE_RAISED: Color32::from_rgb(0x14, 0x14, 0x14),
            OVERLAY: Color32::from_rgb(0x19, 0x19, 0x19),
            TEXT: Color32::from_rgb(0xf5, 0xf5, 0xf5),
            TEXT_MUTED: Color32::from_rgb(0x81, 0x81, 0x81),
            BORDER: Color32::from_rgb(0x19, 0x19, 0x19),
            INPUT: Color32::from_rgb(0x1e, 0x1e, 0x1e),
            ACCENT: Color32::from_rgb(0x34, 0x6b, 0xf1),
            LINK: Color32::from_rgb(0x60, 0xa5, 0xfa),
            ACCENT_FG: Color32::from_rgb(0xff, 0xff, 0xff),
            HOVER_ROW: Color32::from_rgb(0x13, 0x13, 0x13),
            ACTIVE_ROW: Color32::from_rgb(0x1a, 0x1b, 0x1b),
            SELECTED_ROW: Color32::from_rgb(0x11, 0x11, 0x11),
            ERROR: Color32::from_rgb(0xfb, 0x41, 0x4a),
            ERROR_FG: Color32::from_rgb(0xff, 0x64, 0x67),
            ERROR_SURFACE: Color32::from_rgb(0x30, 0x12, 0x14),
            WARNING: Color32::from_rgb(0xfe, 0x9a, 0x00),
            WARNING_FG: Color32::from_rgb(0xff, 0xb9, 0x00),
            WARNING_SURFACE: Color32::from_rgb(0x31, 0x21, 0x08),
            SUCCESS: Color32::from_rgb(0x34, 0xd3, 0x99),
            INFO: Color32::from_rgb(0x60, 0xa5, 0xfa),
            RUNNING: Color32::from_rgb(0x22, 0xd3, 0xee),
            WAITING: Color32::from_rgb(0x60, 0xa5, 0xfa),
            QUESTION_FG: Color32::from_rgb(0xf4, 0x72, 0xb6),
            QUESTION_SURFACE: Color32::from_rgb(0x2b, 0x13, 0x20),
            UNREAD_FG: Color32::from_rgb(0x60, 0xa5, 0xfa),
            UNREAD_SURFACE: Color32::from_rgb(0x12, 0x1f, 0x35),
            EXTERNAL_WORKING_FG: Color32::from_rgb(0xa7, 0x8b, 0xfa),
            EXTERNAL_WORKING_SURFACE: Color32::from_rgb(0x1f, 0x16, 0x35),
            MERGED_FG: Color32::from_rgb(0xa3, 0x71, 0xf7),
            SEARCH_MATCH: None,
        }
    }

    pub fn search_match(&self) -> Color32 {
        self.SEARCH_MATCH.unwrap_or(self.ACCENT.gamma_multiply(0.3))
    }
}

#[cfg(test)]
// GUI unit tests render on their own test threads, so isolate installed palettes there.
std::thread_local! {
    static CURRENT: std::cell::Cell<Palette> = const {
        std::cell::Cell::new(Palette::graphite())
    };
}

#[cfg(not(test))]
static CURRENT: std::sync::RwLock<Palette> = std::sync::RwLock::new(Palette::graphite());

pub fn palette() -> Palette {
    #[cfg(test)]
    {
        CURRENT.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        *CURRENT
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

pub fn install_palette(p: Palette) {
    #[cfg(test)]
    CURRENT.with(|current| current.set(p));
    #[cfg(not(test))]
    {
        *CURRENT
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = p;
    }
}
/// The selection fill of High Contrast, whose palette is Graphite's: its `WARNING_FG` at 58%, dark
/// enough for `ACCENT_FG` on it to be read, light enough to show on `WARNING_SURFACE`.
pub const HIGH_CONTRAST_SELECTION: Color32 = Color32::from_rgb(0x94, 0x6b, 0x00);

pub const STATUS_STROKE: f32 = 1.0;

pub const SP_1: f32 = 4.0;
pub const SP_2: f32 = 8.0;
pub const SP_3: f32 = 12.0;
pub const SP_4: f32 = 16.0;
pub const ROW_COMPACT: f32 = 36.0;
/// The composer input's least height with its padding: [`COMPOSER_INPUT_PAD`] above and below one
/// line of text.
pub const COMPOSER_MIN_HEIGHT: f32 = 32.0;
/// The padding (x, y) of the composer's text input on the desktop.
pub const COMPOSER_INPUT_PAD: (f32, f32) = (10.0, 4.0);
/// The height of a compact row or control: a tool call's header, a ghost button of the composer's
/// selector row, an item of an artifacts card, the header of the queue band.
pub const CONTROL_COMPACT: f32 = 20.0;
/// The visual side of the Web composer's controls. Their hit area stays [`TOUCH_TARGET`]: the
/// difference is made up by [`WEB_HIT_SLOP`] on each side.
pub const WEB_CONTROL: f32 = 40.0;
/// How far a Web control's hit area reaches past its drawn circle on each side. Two neighbours
/// 4 points apart split the gap between them at its midpoint.
pub const WEB_HIT_SLOP: f32 = (TOUCH_TARGET - WEB_CONTROL) / 2.0;
pub const COMPOSER_MAX_HEIGHT: f32 = 180.0;
/// sidebar の project / thread 行の高さ。ROW_COMPACT (36) はエディタ系 (agent.rs) 向けに残す。
pub const ROW_DENSE: f32 = 28.0;
/// 状態ドットの直径。半径は DOT_SIZE / 2.0 で導出する。
// 4px grid の半値例外: body 14px の cap height (~10px) に合わせる光学値。
pub const DOT_SIZE: f32 = 10.0;
pub const TAB_HEIGHT: f32 = 24.0;
// 4px grid の半値例外: タブ本体は TAB_HEIGHT で grid 整合しており、間隔のみ光学補正として 2px を使う。
pub const TAB_GAP: f32 = 2.0;
pub const TAB_MAX_WIDTH: f32 = 144.0;
/// The side of the button that hides an outer column of the dock (or pins a peek).
// Not on the 4px grid: two points under TAB_HEIGHT, so the button sits inside a tab bar.
pub const FOLD_BUTTON: f32 = 22.0;
/// The room every tab bar of the dock keeps free at its end, so that the hide button of the left
/// column (`SP_1` in from the column's edge) is never over a tab, however many tabs there are:
/// the button and `SP_1` either side of it.
pub const TAB_BAR_END_ROOM: f32 = FOLD_BUTTON + 2.0 * SP_1;
pub const TOPBAR: f32 = 52.0;
/// The smallest height (and width) of what a finger presses on the Web's one-column screens:
/// rows, the top bar's buttons, the sheet's buttons. The desktop dock keeps its own dimensions.
pub const TOUCH_TARGET: f32 = 44.0;
/// The font size (CSS pixels) of the page's text inputs on the Web: iOS zooms the page into a field
/// whose text is smaller, and does not zoom back.
pub const WEB_INPUT_FONT: f32 = 16.0;
/// The Web draws the dock from this width and height (points) up; below either it draws one
/// column. The height keeps a phone on its side (about 930 × 430) in one column.
pub const WEB_DOCK_MIN_WIDTH: f32 = 900.0;
pub const WEB_DOCK_MIN_HEIGHT: f32 = 600.0;

/// Agents telemetry grid の列幅希望下限。最後の手段でこれを下回る縮小も許容する。
pub const AGENTS_COL_MIN: f32 = 56.0;
/// Agents telemetry grid の列幅上限。自然幅が大きすぎる列を抑制する。
pub const AGENTS_COL_MAX: f32 = 160.0;
/// Provider settings modal の幅上限。viewport 幅の 60% を超えないよう制限する。
pub const PROVIDER_MODAL_MAX_WIDTH: f32 = 720.0;
/// Markdown table cell の左右余白。測幅・描画・内幅計算が同じ値を読む (`panes/markdown_render/table.rs`)。
pub const CELL_PAD_X: f32 = SP_2;

/// 操作部品 (`spacing.interact_size`) の最小幅。タブの寸法 (`TAB_HEIGHT`) とは独立に選ぶ。
pub const INTERACT_MIN_WIDTH: f32 = 40.0;
/// 操作部品 (`spacing.interact_size`) の最小高さ。現状はタブ高と同じ値だが、連動は強制しない。
pub const INTERACT_MIN_HEIGHT: f32 = 24.0;

pub const R_SM: u8 = 6;
pub const R_MD: u8 = 8;
pub const R_LG: u8 = 10;
pub const R_XL: u8 = 14;
pub const R_2XL: u8 = 20;
pub const R_PILL: u8 = u8::MAX;

pub const FONT_BODY: f32 = 14.0;
pub const FONT_SMALL: f32 = 12.0;
pub const FONT_MONO: f32 = 12.0;
pub const FONT_H1: f32 = 20.0;
pub const FONT_H2: f32 = 18.0;
pub const FONT_H3: f32 = 16.0;
pub const FONT_H4: f32 = 14.0;
pub const FONT_BADGE: f32 = 11.0;
/// Icon glyph size for icon-only buttons and row actions.
pub const FONT_ICON: f32 = 16.0;

/// Seconds for hover highlights to fade in and out.
pub const HOVER_FADE: f32 = 0.12;

pub fn text_style_h2() -> egui::TextStyle {
    egui::TextStyle::Name("h2".into())
}

pub fn text_style_h3() -> egui::TextStyle {
    egui::TextStyle::Name("h3".into())
}

pub fn text_style_h4() -> egui::TextStyle {
    egui::TextStyle::Name("h4".into())
}

pub fn text_style_badge() -> egui::TextStyle {
    egui::TextStyle::Name("badge".into())
}

pub fn phase_color(phase: ThreadRunPhase) -> Color32 {
    match phase {
        ThreadRunPhase::Pending => palette().TEXT_MUTED,
        ThreadRunPhase::Running => palette().RUNNING,
        ThreadRunPhase::Waiting => palette().WAITING,
        ThreadRunPhase::Idle => palette().TEXT_MUTED,
        ThreadRunPhase::Question | ThreadRunPhase::Approval => palette().WARNING_FG,
        ThreadRunPhase::Done => palette().SUCCESS,
        ThreadRunPhase::Error => palette().ERROR_FG,
        ThreadRunPhase::Stopped => palette().WARNING_FG,
    }
}

/// The one status vocabulary shared by badges, rows, tooltips and notifications.
pub fn phase_label(phase: ThreadRunPhase) -> &'static str {
    match phase {
        ThreadRunPhase::Pending => "Pending",
        ThreadRunPhase::Running => "Running",
        ThreadRunPhase::Waiting => "Waiting for input",
        ThreadRunPhase::Idle => "Idle",
        ThreadRunPhase::Question | ThreadRunPhase::Approval => "Needs you",
        ThreadRunPhase::Done => "Done",
        ThreadRunPhase::Error => "Failed",
        ThreadRunPhase::Stopped => "Stopped",
    }
}

/// Hover text for a phase: its label, plus how to continue when that is not obvious.
pub fn phase_hint(phase: ThreadRunPhase) -> &'static str {
    match phase {
        ThreadRunPhase::Stopped => STOPPED_HINT,
        ThreadRunPhase::Idle => IDLE_HINT,
        ThreadRunPhase::Question => QUESTION_HINT,
        ThreadRunPhase::Approval => APPROVAL_HINT,
        ThreadRunPhase::Pending
        | ThreadRunPhase::Running
        | ThreadRunPhase::Waiting
        | ThreadRunPhase::Done
        | ThreadRunPhase::Error => phase_label(phase),
    }
}

/// A run that finished its turn waits for the next message.
pub const IDLE_HINT: &str = "Idle — the turn is done; send a message to continue";

/// A blocking question holds the run until it is answered.
pub const QUESTION_HINT: &str = "Needs you — a question is waiting for an answer";

/// A tool call holds the run until it is approved or denied.
pub const APPROVAL_HINT: &str = "Needs you — a tool call is waiting for your approval";

/// How to resume a stopped run; shown on hover instead of a banner.
pub const STOPPED_HINT: &str =
    "Stopped — send a message or use the Continue button with an empty composer to resume";

/// A run its owner cancelled ends in `Error` on the wire but is not a failure.
pub const CANCELLED_LABEL: &str = "Cancelled";

pub fn cancelled_color() -> Color32 {
    palette().TEXT_MUTED
}

/// Pending questions and approvals: anything waiting on the user's decision.
pub fn attention_color() -> Color32 {
    palette().WARNING_FG
}

#[cfg(test)]
mod tests {
    use super::*;

    // A colour may stand for two phases (Idle and Pending are muted, Needs you and Stopped are
    // the warning colour) only where the glyph or the words tell them apart.
    #[test]
    fn every_phase_is_told_apart_by_colour_or_by_shape_and_words() {
        use crate::panes::phase_glyph::Glyph;
        let phases = [
            ThreadRunPhase::Pending,
            ThreadRunPhase::Running,
            ThreadRunPhase::Waiting,
            ThreadRunPhase::Idle,
            ThreadRunPhase::Question,
            ThreadRunPhase::Approval,
            ThreadRunPhase::Done,
            ThreadRunPhase::Error,
            ThreadRunPhase::Stopped,
        ];
        let looks: std::collections::HashSet<_> = phases
            .iter()
            .map(|phase| (phase_color(*phase), Glyph::of(*phase)))
            .collect();
        assert_eq!(looks.len(), phases.len(), "colour and shape");
    }

    #[test]
    fn every_phase_has_its_own_label() {
        let labelled = [
            ThreadRunPhase::Pending,
            ThreadRunPhase::Running,
            ThreadRunPhase::Waiting,
            ThreadRunPhase::Idle,
            ThreadRunPhase::Question,
            ThreadRunPhase::Done,
            ThreadRunPhase::Error,
            ThreadRunPhase::Stopped,
        ];
        let labels: std::collections::HashSet<_> = labelled
            .iter()
            .map(|phase| phase_label(*phase))
            .chain([CANCELLED_LABEL])
            .collect();
        assert_eq!(labels.len(), labelled.len() + 1);
        assert_eq!(phase_label(ThreadRunPhase::Error), "Failed");
        // A question and an approval both read as Needs you; the hover tells them apart.
        assert_eq!(phase_label(ThreadRunPhase::Question), "Needs you");
        assert_eq!(phase_label(ThreadRunPhase::Approval), "Needs you");
        assert_ne!(
            phase_hint(ThreadRunPhase::Question),
            phase_hint(ThreadRunPhase::Approval)
        );
    }

    #[test]
    fn status_colors_are_distinct_in_every_preset() {
        for p in [
            Palette::graphite(),
            Palette::tokyo_night(),
            Palette::catppuccin_mocha(),
        ] {
            let colors = [
                p.ACCENT,
                p.TEXT_MUTED,
                p.WARNING_FG,
                p.RUNNING,
                p.WAITING,
                p.SUCCESS,
                p.ERROR_FG,
            ];
            assert_eq!(
                colors
                    .into_iter()
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                colors.len()
            );
        }
    }

    // The scale stays ordered (a row never outgrows the next density, the dot fits in a dense
    // row). These hold at compile time, so a violation breaks the build of the tests.
    const _: () = {
        assert!(R_SM < R_MD);
        assert!(R_MD < R_LG);
        assert!(R_LG < R_XL);
        assert!(R_XL < R_PILL);
        assert!(AGENTS_COL_MIN < AGENTS_COL_MAX);
        assert!(ROW_DENSE < ROW_COMPACT);
        assert!(DOT_SIZE < ROW_DENSE / 2.0);
    };

    #[test]
    fn spacing_tokens_stay_on_the_four_pixel_grid() {
        for value in [
            SP_1,
            SP_2,
            SP_3,
            SP_4,
            ROW_COMPACT,
            ROW_DENSE,
            TAB_HEIGHT,
            TOPBAR,
            TOUCH_TARGET,
            AGENTS_COL_MIN,
            AGENTS_COL_MAX,
            CELL_PAD_X,
            INTERACT_MIN_WIDTH,
            INTERACT_MIN_HEIGHT,
        ] {
            assert!(value % 4.0 == 0.0, "{value} is not a multiple of 4");
        }
    }

    // The dimensions named after being inline literals keep the values they had.
    #[test]
    fn named_dimensions_keep_their_values() {
        assert_eq!((CELL_PAD_X, SP_2), (8.0, 8.0));
        assert_eq!((INTERACT_MIN_WIDTH, INTERACT_MIN_HEIGHT), (40.0, 24.0));
        let style = crate::theme::style::style_for(crate::theme::style::ThemePreset::Graphite);
        assert_eq!(style.spacing.interact_size, egui::vec2(40.0, 24.0));
    }
}
