//! How the Evaluations tab is arranged for the width it has: one column that pages from the
//! groups to a thread, or the groups on the left and what is opened on the right.
//!
//! What the screen decides by width is one function ([`arrange`]) and the named constants here,
//! and nowhere else.

/// Narrower than this the tab is one column that pages: the groups, then one group's threads,
/// then one thread's page, with a way back.
pub(super) const NARROW_BELOW: f32 = 760.0;

/// From this width the groups keep their full column beside an opened trial's panel; narrower,
/// the groups shrink to a rail while a trial is open.
pub(super) const WIDE_FROM: f32 = 1280.0;

/// The width of the column of groups beside what is opened.
pub(super) const LIST_WIDTH: f32 = 280.0;

/// The width of the groups once they shrank to a rail of dots. Not the width of the side pane's
/// own rail.
pub(super) const RAIL_WIDTH: f32 = 44.0;

/// The width of the panel an opened trial takes at the right of the thread's page.
pub(super) const TRIALS_WIDTH: f32 = 300.0;

/// The least width the thread's page keeps beside the panel when the groups are a rail, and
/// when they are a full column. Under it the trial takes the whole width instead.
pub(super) const PANEL_MIN_MID: f32 = 380.0;
pub(super) const PANEL_MIN_WIDE: f32 = 480.0;

/// What the column of groups is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ListColumn {
    /// What is said of reading them, and the rows.
    Full,
    /// A button and a dot for each group; the rows open over the page from the button.
    Rail,
}

/// What is beside the groups.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Content {
    /// The open group's or thread's page.
    Page,
    /// The thread's page, with the opened trial in a panel `width` wide at its right.
    Panel { width: f32 },
    /// The opened trial over the whole width beside the groups.
    FullView,
}

/// The arrangement the tab takes for a width.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Arrangement {
    /// One column; each page replaces the one before.
    Stacked,
    /// The groups in a column of their own, and what is opened beside it.
    Split { list: ListColumn, content: Content },
}

/// The arrangement for `width`, the width the tab's content has, when a trial is open
/// (`trial_open`) and the person asked for it over the whole width (`full`).
pub(super) fn arrange(width: f32, trial_open: bool, full: bool) -> Arrangement {
    let split = |list, content| Arrangement::Split { list, content };
    if width < NARROW_BELOW {
        return Arrangement::Stacked;
    }
    if !trial_open {
        return split(ListColumn::Full, Content::Page);
    }
    if full {
        return split(ListColumn::Rail, Content::FullView);
    }
    let (list, list_width, least) = if width >= WIDE_FROM {
        (ListColumn::Full, LIST_WIDTH, PANEL_MIN_WIDE)
    } else {
        (ListColumn::Rail, RAIL_WIDTH, PANEL_MIN_MID)
    };
    if width - list_width - TRIALS_WIDTH < least {
        return split(ListColumn::Rail, Content::FullView);
    }
    split(
        list,
        Content::Panel {
            width: TRIALS_WIDTH,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel() -> Content {
        Content::Panel {
            width: TRIALS_WIDTH,
        }
    }

    // Given: the widths either side of the threshold
    // When: the arrangement is chosen with no trial open
    // Then: below it the tab is one column and from it the groups sit beside what is opened
    #[test]
    fn the_threshold_decides_between_one_column_and_the_split() {
        let page = Arrangement::Split {
            list: ListColumn::Full,
            content: Content::Page,
        };
        assert_eq!(arrange(759.0, false, false), Arrangement::Stacked);
        assert_eq!(arrange(760.0, false, false), page);
        assert_eq!(arrange(0.0, false, false), Arrangement::Stacked);
        assert_eq!(arrange(1920.0, false, false), page);
    }

    // Given: a trial that is open
    // When: the arrangement is chosen for a narrow, a middle and a wide tab
    // Then: narrow stays one column, the middle shrinks the groups to a rail beside the panel,
    //       and from 1280 the groups keep their column
    #[test]
    fn an_opened_trial_takes_a_panel_and_the_groups_shrink_below_the_wide_width() {
        assert_eq!(arrange(700.0, true, false), Arrangement::Stacked);
        for width in [760.0, 1000.0, 1279.0] {
            assert_eq!(
                arrange(width, true, false),
                Arrangement::Split {
                    list: ListColumn::Rail,
                    content: panel(),
                },
                "at {width}"
            );
        }
        for width in [1280.0, 1300.0, 1920.0] {
            assert_eq!(
                arrange(width, true, false),
                Arrangement::Split {
                    list: ListColumn::Full,
                    content: panel(),
                },
                "at {width}"
            );
        }
    }

    // Given: the person asked for the whole width
    // When: the arrangement is chosen at any width from the threshold
    // Then: the groups are a rail and the trial is the whole content; narrower it stays one column
    #[test]
    fn the_full_view_is_beside_a_rail_whatever_the_width() {
        for width in [760.0, 1000.0, 1280.0, 1920.0] {
            assert_eq!(
                arrange(width, true, true),
                Arrangement::Split {
                    list: ListColumn::Rail,
                    content: Content::FullView,
                },
                "at {width}"
            );
        }
        assert_eq!(arrange(700.0, true, true), Arrangement::Stacked);
    }
}
