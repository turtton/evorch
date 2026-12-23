//! How the Evaluations tab is arranged for the width it has: one column that pages from the
//! groups to a thread, or the groups on the left and what is opened on the right.
//!
//! The threshold lives here and nowhere else, so that what the screen decides by width is one
//! function and one named constant.

/// Narrower than this the tab is one column that pages: the groups, then one group's threads,
/// then one thread's page, with a way back.
pub(super) const NARROW_BELOW: f32 = 760.0;

/// The width of the column of groups beside what is opened.
pub(super) const LIST_WIDTH: f32 = 280.0;

/// The arrangement the tab takes for a width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Arrangement {
    /// One column; each page replaces the one before.
    Stacked,
    /// The groups in a column of their own, and the opened group or thread beside it.
    Split,
}

/// The arrangement for `width`, the width the tab's content has.
pub(super) fn arrange(width: f32) -> Arrangement {
    if width < NARROW_BELOW {
        Arrangement::Stacked
    } else {
        Arrangement::Split
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: the widths either side of the threshold
    // When: the arrangement is chosen
    // Then: below it the tab is one column and from it the groups sit beside what is opened
    #[test]
    fn the_threshold_decides_between_one_column_and_the_split() {
        assert_eq!(arrange(NARROW_BELOW - 1.0), Arrangement::Stacked);
        assert_eq!(arrange(NARROW_BELOW), Arrangement::Split);
        assert_eq!(arrange(0.0), Arrangement::Stacked);
        assert_eq!(arrange(1920.0), Arrangement::Split);
    }
}
