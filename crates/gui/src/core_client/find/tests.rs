//! The matching and the bookkeeping of the find bar, without a window: the hits come from the
//! text the pieces of a message add up to, and the next frame marks them.
use super::*;

fn thread() -> Target {
    Target::Thread(ThreadId::new("thr-1").unwrap())
}

fn opened(query: &str) -> Find {
    Find {
        open: true,
        target: Some(thread()),
        query: query.into(),
        settled: query.into(),
        ..Find::default()
    }
}

/// Draws one frame: each `(message, pieces)` is a message the viewer lays out in these pieces.
fn frame(find: &mut Find, messages: &[(&str, &[TextPiece<'_>])]) -> Vec<(String, Vec<TextMark>)> {
    let ctx = egui::Context::default();
    let frame = find.frame(&thread()).expect("a frame while searching");
    let mut marked = Vec::new();
    for (message, pieces) in messages {
        let marker = frame.marker((*message).to_owned());
        let marks = pieces
            .iter()
            .flat_map(|piece| marker.marks(*piece))
            .collect();
        marked.push(((*message).to_owned(), marks));
    }
    find.end_frame(&ctx, frame);
    marked
}

fn text(text: &str) -> TextPiece<'_> {
    TextPiece::Text(text)
}

// Given: a text with capitals, a repeat and a hit that touches the previous one
// Then: every hit is found ignoring case, none overlaps another, and a char is a char
#[test]
fn hits_ignore_case_do_not_overlap_and_count_chars() {
    let needle = needle_of("aa");
    assert_eq!(find_all("aaa AA", &needle), [0..2, 4..6]);
    assert_eq!(find_all("日本語の日本", &needle_of("日本")), [0..2, 4..6]);
    let stan = find_all("İstanbul", &needle_of("stan"));
    assert_eq!((stan[0].start, stan[0].end), (1, 5));
    assert!(find_all("nothing", &needle_of("   ")).is_empty());
    assert!(find_all("", &needle).is_empty());
}

// Given: a message drawn as "see ", "bo" (bold), "ld" and " text"
// When: "bold" is searched for
// Then: it is one hit, and the next frame marks it on both sides of the style boundary
#[test]
fn a_hit_across_pieces_is_one_hit_marked_in_each() {
    let mut find = opened("bold");
    let pieces = [text("see "), text("bo"), text("ld"), text(" text")];
    frame(&mut find, &[("m", &pieces)]);
    assert_eq!(find.count(), 1);
    assert_eq!(find.hits[0].chars, 4..8);

    let marked = frame(&mut find, &[("m", &pieces)]);
    let ranges: Vec<_> = marked[0].1.iter().map(|mark| mark.range.clone()).collect();
    assert_eq!(ranges, [0..2, 0..2]);
    assert!(marked[0].1.iter().all(|mark| mark.fill == current_fill()));
    assert_eq!(
        marked[0].1.iter().filter(|mark| mark.reveal).count(),
        1,
        "it is scrolled to once"
    );
}

// Given: two paragraphs, "one" and "two", with a block boundary between
// When: "onetwo" and "one two" are searched for
// Then: neither is found: text on either side of a boundary is not one run; a soft line
//       break is a space
#[test]
fn a_block_boundary_ends_a_run_and_a_soft_break_is_a_space() {
    let mut find = opened("onetwo");
    let blocks = [
        TextPiece::Break,
        text("one"),
        TextPiece::Break,
        TextPiece::Break,
        text("two"),
        TextPiece::Break,
    ];
    frame(&mut find, &[("m", &blocks)]);
    assert_eq!(find.count(), 0);

    let mut find = opened("one two");
    frame(&mut find, &[("m", &blocks)]);
    assert_eq!(find.count(), 0, "a paragraph break is not a space");
    let soft = [text("one"), TextPiece::Space, text("two")];
    frame(&mut find, &[("m", &soft)]);
    assert_eq!(find.count(), 1);
}

// Given: hits in two messages, the second with two
// When: the next hit is asked for past the last, and the previous before the first
// Then: the hits are visited in drawing order and wrap, and the one marked current and
//       scrolled to is the one stepped to
#[test]
fn stepping_visits_hits_in_drawing_order_and_wraps() {
    let mut find = opened("x");
    let first = [text("x")];
    let second = [text("x and x")];
    let messages: [(&str, &[TextPiece<'_>]); 2] = [("a", &first), ("b", &second)];
    frame(&mut find, &messages);
    assert_eq!(find.position(), Some((1, 3)));
    let mut seen = Vec::new();
    for _ in 0..3 {
        find.step(true);
        seen.push(find.position().unwrap().0);
    }
    assert_eq!(seen, [2, 3, 1]);
    find.step(false);
    assert_eq!(find.position(), Some((3, 3)));

    let marked = frame(&mut find, &messages);
    let current: Vec<_> = marked
        .iter()
        .flat_map(|(message, marks)| marks.iter().map(move |mark| (message.clone(), mark)))
        .filter(|(_, mark)| mark.fill == current_fill())
        .collect();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].0, "b");
    assert_eq!(
        current[0].1.range,
        6..7,
        "the second hit of the second message"
    );
    assert!(current[0].1.reveal);
}

// Given: a search whose current hit is kept while the text drawn grows
// When: a hit appears before it, as an older page does
// Then: the current hit stays the same one, and its place among the hits moves
#[test]
fn the_current_hit_survives_hits_appearing_before_it() {
    let mut find = opened("x");
    let one = [text("x")];
    frame(&mut find, &[("b", &one)]);
    assert_eq!(find.position(), Some((1, 1)));
    frame(&mut find, &[("a", &one), ("b", &one)]);
    assert_eq!(find.position(), Some((2, 2)));
}

// Given: a message drawn in many pieces, each with several hits among multi-byte chars, and a
//        hit that runs over the end of one piece into the next
// Then: every piece's marks name the hits' text at its own byte offsets
#[test]
fn many_hits_in_many_pieces_are_marked_at_their_byte_offsets() {
    let mut find = opened("éa");
    let pieces: Vec<String> = (0..300).map(|n| format!("éa{n}日éa é")).collect();
    let mut drawn: Vec<TextPiece<'_>> = pieces.iter().map(|piece| text(piece)).collect();
    drawn.push(text("é"));
    drawn.push(text("a tail"));
    frame(&mut find, &[("m", &drawn)]);
    assert_eq!(find.count(), 300 * 2 + 1);

    let frame = find.frame(&thread()).expect("a frame while searching");
    let marker = frame.marker("m".to_owned());
    let mut named = 0;
    for piece in &drawn {
        let TextPiece::Text(shown) = piece else {
            unreachable!()
        };
        let marks = marker.marks(*piece);
        for mark in &marks {
            let marked = &shown[mark.range.clone()];
            assert!(
                matches!(marked, "éa" | "é" | "a"),
                "a mark names a part of a hit: {marked:?}"
            );
            named += marked.chars().count();
        }
    }
    assert_eq!(named, (300 * 2 + 1) * 2);
}
