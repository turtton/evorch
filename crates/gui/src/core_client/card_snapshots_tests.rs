use super::*;
use crate::core_client::features::lanes::grants::LaneGrants;
use workbench_protocol::ids::{ProjectId, ThreadId};

fn page(n: u32) -> ArtifactRef {
    ArtifactRef {
        project: ProjectId::new("project").unwrap(),
        thread: ThreadId::new("thread").unwrap(),
        artifact_id: format!("artifact-{n:032x}"),
        digest: "a".repeat(64),
    }
}

fn image() -> ColorImage {
    ColorImage::filled([4, 2], egui::Color32::RED)
}

// Given: sixteen pictures, the oldest two of pages no longer in view
// When: a seventeenth arrives
// Then: the oldest page out of view goes, the count stays at the bound, and the new one is kept
#[test]
fn the_oldest_picture_out_of_view_makes_room_for_a_new_one() {
    let board = CardBoard::default();
    for n in 0..MAX_PICTURES as u32 {
        assert!(board.ready(&page(n), image(), &[]));
    }
    let shown: Vec<_> = (2..MAX_PICTURES as u32).map(page).collect();
    assert!(board.ready(&page(100), image(), &shown));
    assert_eq!(board.pictures(), MAX_PICTURES);
    assert!(!board.known(&page(0)), "the oldest out of view went");
    assert!(board.known(&page(1)) && board.known(&page(100)));
}

// Given: sixteen pictures of pages all in view
// When: another picture arrives
// Then: it is not kept and its page stays not taken, while the sixteen stay
#[test]
fn a_picture_that_would_push_out_a_card_in_view_is_not_kept() {
    let board = CardBoard::default();
    let shown: Vec<_> = (0..MAX_PICTURES as u32).map(page).collect();
    for artifact in &shown {
        assert!(board.ready(artifact, image(), &shown));
    }
    board.making(&page(100));
    assert!(!board.ready(&page(100), image(), &shown));
    board.forget(&page(100));
    assert_eq!(board.pictures(), MAX_PICTURES);
    assert!(!board.known(&page(100)));
}

// Given: failures and unavailable marks next to a full set of pictures
// When: a picture arrives for a page out of view
// Then: marks hold no pixels and do not count against the pictures
#[test]
fn failures_do_not_count_against_the_pictures() {
    let board = CardBoard::default();
    for n in 0..64 {
        board.failed(&page(1000 + n));
        board.unavailable(&page(2000 + n));
    }
    for n in 0..MAX_PICTURES as u32 {
        assert!(board.ready(&page(n), image(), &[]));
    }
    assert_eq!(board.pictures(), MAX_PICTURES);
    assert!(board.known(&page(1000)) && board.known(&page(2000)));
}

// Given: a page whose request gave way (making), and another that failed
// When: both are forgotten
// Then: only the one in the making goes back to not taken; a failure stays until cleared
#[test]
fn a_request_that_gave_way_is_not_a_failure() {
    let board = CardBoard::default();
    board.making(&page(1));
    board.failed(&page(2));
    board.forget(&page(1));
    board.forget(&page(2));
    assert!(!board.known(&page(1)));
    assert!(board.known(&page(2)));
    board.clear();
    assert!(!board.known(&page(2)));
}

// Given: a picture and a held cut made from a copy of the board
// When: the picture is drawn
// Then: it is uploaded once, and the copy shows none (a pictureless cut)
#[test]
fn a_picture_is_uploaded_once_and_a_clone_has_none() {
    let ctx = egui::Context::default();
    let board = CardBoard::default();
    assert!(matches!(board.view(&ctx, &page(1)), CardView::NotTaken));
    board.ready(&page(1), image(), &[]);
    let first = match board.view(&ctx, &page(1)) {
        CardView::Picture(texture) => texture.id(),
        _ => panic!("the picture"),
    };
    match board.view(&ctx, &page(1)) {
        CardView::Picture(texture) => assert_eq!(texture.id(), first),
        _ => panic!("the picture"),
    }
    assert!(matches!(
        board.clone().view(&ctx, &page(1)),
        CardView::NotTaken
    ));
}

// Given: two pages of one conversation that differ in the digest only
// When: one has a picture
// Then: the other does not: a picture belongs to the whole reference
#[test]
fn a_picture_belongs_to_the_whole_reference() {
    let ctx = egui::Context::default();
    let board = CardBoard::default();
    let mut other = page(1);
    other.digest = "b".repeat(64);
    board.ready(&page(1), image(), &[]);
    assert!(matches!(board.view(&ctx, &other), CardView::NotTaken));
}

fn shared_with_a_picture() -> crate::core_client::Shared {
    let shared = crate::core_client::Shared::default();
    shared.cache.card_snapshots.ready(&page(1), image(), &[]);
    shared
}

// Given: a card with a picture
// When: the connection is lost
// Then: the picture goes with it
#[test]
fn a_disconnect_drops_every_picture() {
    let mut shared = shared_with_a_picture();
    shared.connected = true;
    shared.disconnect();
    assert_eq!(shared.cache.card_snapshots.pictures(), 0);
}

// Given: a card with a picture and a new projection that keeps the old cut for the screen
// Then: the kept cut has no picture
#[test]
fn the_cut_kept_for_a_new_projection_shows_no_pictures() {
    let mut shared = shared_with_a_picture();
    shared.selected_thread = Some(ThreadId::new("thread").unwrap());
    shared.replace_projection(crate::core_client::cache::Cache::default());
    assert_eq!(shared.cache.card_snapshots.pictures(), 0);
    if let Some(previous) = &shared.previous_transcript {
        assert_eq!(previous.card_snapshots.pictures(), 0);
    }
}

fn texture(ctx: &Context, name: &str) -> TextureHandle {
    ctx.load_texture(name, image(), TextureOptions::LINEAR)
}

/// A board holding `count` uploaded pictures of pages `0..count`, oldest first.
fn uploaded(ctx: &Context, count: u32) -> CardBoard {
    let board = CardBoard::default();
    for n in 0..count {
        assert!(board.ready(&page(n), image(), &[]));
        board.view(ctx, &page(n));
    }
    board
}

// Given: a full board and a picture that was put away while its card was a live page
// When: it is put back
// Then: it is kept whatever the board held, the oldest page out of view goes for it, and the
//       texture is the very one that was put away
#[test]
fn a_picture_put_back_is_always_kept_and_the_oldest_out_of_view_goes() {
    let ctx = Context::default();
    let board = uploaded(&ctx, MAX_PICTURES as u32);
    let away = texture(&ctx, "away");
    let shown: Vec<_> = (1..MAX_PICTURES as u32).map(page).collect();
    board.restore(&page(100), away.clone(), &shown);
    assert_eq!(board.pictures(), MAX_PICTURES);
    assert!(!board.known(&page(0)), "the oldest out of view went");
    assert_eq!(board.texture(&page(100)).unwrap().id(), away.id());
}

// Given: a full board whose every page is in view
// When: a picture is put back
// Then: it is still kept, and the oldest of the pages in view goes
#[test]
fn a_picture_put_back_pushes_out_the_oldest_in_view_when_all_are_in_view() {
    let ctx = Context::default();
    let board = uploaded(&ctx, MAX_PICTURES as u32);
    let shown: Vec<_> = (0..MAX_PICTURES as u32).map(page).collect();
    board.restore(&page(100), texture(&ctx, "away"), &shown);
    assert_eq!(board.pictures(), MAX_PICTURES);
    assert!(!board.known(&page(0)) && board.known(&page(100)));
}

// Given: a page whose picture was taken again while its card was live (a different one)
// When: the original is put back
// Then: the original replaces it, and nothing else goes
#[test]
fn a_picture_put_back_replaces_the_one_taken_again_for_the_same_page() {
    let ctx = Context::default();
    let board = uploaded(&ctx, 3);
    let away = texture(&ctx, "away");
    let taken_again = board.texture(&page(1)).unwrap();
    board.restore(&page(1), away.clone(), &[]);
    assert_eq!(board.pictures(), 3);
    assert_ne!(board.texture(&page(1)).unwrap().id(), taken_again.id());
    assert_eq!(board.texture(&page(1)).unwrap().id(), away.id());
}

// Given: a page whose picture is on the board
// When: what a request begun earlier ends with arrives (making, a failure, unavailable, another
//       picture)
// Then: the picture stays, whatever the request found
#[test]
fn what_a_late_request_finds_never_replaces_a_picture() {
    let ctx = Context::default();
    let board = uploaded(&ctx, 1);
    let before = board.texture(&page(0)).unwrap();
    board.making(&page(0));
    board.failed(&page(0));
    board.unavailable(&page(0));
    assert!(!board.ready(&page(0), image(), &[]));
    assert_eq!(board.texture(&page(0)).unwrap().id(), before.id());
    assert_eq!(board.failures(), 0);
}

// Given: a full board where a picture was put back and its card is not yet drawn
// When: another page's picture arrives, with every other page in view
// Then: the one put back is not pushed out (the new picture is not kept and waits); once its
//       card is drawn it can be
#[test]
fn a_picture_put_back_stays_until_its_card_has_been_drawn() {
    let ctx = Context::default();
    let board = uploaded(&ctx, MAX_PICTURES as u32 - 1);
    board.restore(&page(100), texture(&ctx, "away"), &[]);
    assert_eq!(board.pictures(), MAX_PICTURES);
    let others: Vec<_> = (0..MAX_PICTURES as u32 - 1).map(page).collect();
    board.making(&page(200));
    assert!(
        !board.ready(&page(200), image(), &others),
        "nothing else may go"
    );
    assert!(board.known(&page(100)));
    board.forget(&page(200));
    board.seen(&[page(100)]);
    assert!(board.ready(&page(200), image(), &others));
    assert!(
        !board.known(&page(100)),
        "the card was shown once, so it may go"
    );
}

// Given: an upload that has not happened yet
// Then: there is no texture to take
#[test]
fn only_an_uploaded_picture_has_a_texture_to_take() {
    let ctx = Context::default();
    let board = CardBoard::default();
    assert!(board.ready(&page(1), image(), &[]));
    assert!(board.texture(&page(1)).is_none());
    board.view(&ctx, &page(1));
    assert!(board.texture(&page(1)).is_some());
}

fn lane() -> Holder {
    Holder::LaneBoard {
        lead: ThreadId::new("lead").unwrap(),
        grant: 1,
    }
}

/// Sixteen pictures of both holders, all of the frame last drawn.
fn full_and_protected() -> (CardBoard, Vec<(Holder, ArtifactRef)>) {
    let board = CardBoard::default();
    let cards: Vec<(Holder, ArtifactRef)> = (0..MAX_PICTURES as u32)
        .map(|n| {
            let holder = if n % 2 == 0 { Holder::Selected } else { lane() };
            (holder, page(n))
        })
        .collect();
    for (holder, artifact) in &cards {
        assert!(board.ready_for(holder, artifact, image(), &[]));
    }
    assert!(board.protect(cards.clone()));
    (board, cards)
}

// Given: sixteen pictures of the conversation and the lane board, all in the frame last drawn
// When: a picture of either holder arrives, or one is put back
// Then: no picture of the frame is pushed out by an arrival; one put back goes within the bound
#[test]
fn both_holders_share_the_places_and_the_frame_drawn_is_kept() {
    let (board, cards) = full_and_protected();
    assert!(!board.ready(&page(100), image(), &[]));
    assert!(!board.ready_for(&lane(), &page(100), image(), &[]));
    assert_eq!(board.pictures(), MAX_PICTURES);
    assert!(
        cards
            .iter()
            .all(|(holder, artifact)| board.known_for(holder, artifact))
    );

    let egui = egui::Context::default();
    let texture = egui.load_texture("t", image(), TextureOptions::LINEAR);
    // One of the frame is not among the pictures: the unprotected one makes room first.
    let keep: Vec<_> = cards[1..].to_vec();
    board.protect(keep);
    board.restore(&page(101), texture, &[]);
    assert_eq!(board.pictures(), MAX_PICTURES);
    assert!(!board.known_for(&cards[0].0, &cards[0].1));
}

// Given: sixteen pictures of the frame last drawn and one more page in view of each holder
// When: the two late pictures arrive in either order
// Then: the board ends the same: no picture of the frame goes and neither late one is kept
#[test]
fn the_order_of_two_arrivals_does_not_change_what_stays() {
    for holder in [Holder::Selected, lane()] {
        let states: Vec<Vec<bool>> = [false, true]
            .into_iter()
            .map(|reversed| {
                let (board, cards) = full_and_protected();
                let mut late = [(Holder::Selected, page(200)), (holder.clone(), page(201))];
                if reversed {
                    late.reverse();
                }
                for (holder, artifact) in &late {
                    assert!(!board.ready_for(holder, artifact, image(), &[]));
                }
                cards
                    .iter()
                    .map(|(holder, artifact)| board.known_for(holder, artifact))
                    .collect()
            })
            .collect();
        assert_eq!(states[0], states[1]);
        assert!(states[0].iter().all(|kept| *kept));
    }
}

// Given: a full board and a page first in view in this frame
// When: its picture arrives before the frame's set is told, and after
// Then: before, nothing of the earlier frame makes room for it and it stays not taken; once in
//       the set it is kept against the next arrival
#[test]
fn a_page_new_in_this_frame_is_protected_from_the_next_one() {
    let (board, mut cards) = full_and_protected();
    let new = page(300);
    cards.truncate(MAX_PICTURES - 1);
    assert!(board.protect(cards.clone()));
    assert!(
        board.ready(&new, image(), &[]),
        "the one left out made room"
    );

    let (board, mut cards) = full_and_protected();
    cards.truncate(MAX_PICTURES - 1);
    cards.push((Holder::Selected, new.clone()));
    assert!(board.protect(cards));
    assert!(board.ready(&new, image(), &[]));
    assert!(!board.ready(&page(302), image(), &[]));
    assert!(board.known(&new));
}

// Given: a protected picture of a lane board
// When: its grant is gone and the board is purged
// Then: it goes in any state, protected or not, and the conversation's pictures stay
#[test]
fn protection_never_keeps_a_revoked_picture() {
    let (board, cards) = full_and_protected();
    board.failed_for(&lane(), &page(400));
    board.making_for(&lane(), &page(401));
    board.purge(&LaneGrants::default());
    for (holder, artifact) in &cards {
        assert_eq!(
            board.known_for(holder, artifact),
            *holder == Holder::Selected
        );
    }
    assert!(!board.known_for(&lane(), &page(400)));
    assert!(!board.known_for(&lane(), &page(401)));
}
