//! What a conversation's page cards show of their pages: one still picture each, taken once.
//!
//! The board lives in the disposable [`super::cache::Cache`], so a new projection starts
//! with an empty one, and the cut held while a replacement loads (a clone) shows none. The
//! Browser feature fills it (`features/browser/snapshot.rs`); the cards only read it. A page
//! is never kept here: only a small image, or a short mark that it could not be taken.
//!
//! Every picture has a [`Holder`]: the conversation shown, or a lane board under a grant. The
//! methods without a holder are the conversation's.
//!
//! An image is uploaded as a texture by the first card that draws it, not by whoever made it,
//! so no work for a card that is not on screen is done and the image is uploaded once.
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard},
};

use egui::{ColorImage, Context, TextureHandle, TextureOptions};
use workbench_protocol::{
    ids::{ProjectId, ThreadId},
    namespaces::artifacts::ArtifactRef,
};

use super::features::lanes::grants::LaneGrants;

/// The size a picture is kept at: the size the page is captured at (960x540), so the card shows
/// it as it was taken, never enlarged.
pub const THUMB_WIDTH: u32 = 960;
pub const THUMB_HEIGHT: u32 = 540;
/// Pictures kept at once, of every holder. A failure keeps no pixels and is not counted.
pub const MAX_PICTURES: usize = 16;

/// What a card shows for one page.
#[derive(Clone)]
pub enum CardView {
    /// Not asked for yet, or given up for another request to take its turn.
    NotTaken,
    /// The picture is being made.
    Making,
    /// The page was read but its picture could not be made (kept for this conversation).
    Failed,
    /// No picture can be made here: no renderer, or the page is not one this window opens.
    Unavailable,
    Picture(TextureHandle),
}

enum Picture {
    Pending(ColorImage),
    Uploaded(TextureHandle),
}

/// Whose card a picture is for. A lane board's picture of another conversation's page is kept
/// apart from the ones the conversation takes: neither is ever shown as the other.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Holder {
    /// The conversation shown: its cards, images and reference chips.
    Selected,
    /// The board of `lead`, under the grant of the page's lane (see the lanes feature).
    LaneBoard { lead: ThreadId, grant: u64 },
}

/// The holder and the whole reference: no part of it alone says which page a picture is of.
type Key = (Holder, ProjectId, ThreadId, String, String);

fn key_for(holder: &Holder, artifact: &ArtifactRef) -> Key {
    (
        holder.clone(),
        artifact.project.clone(),
        artifact.thread.clone(),
        artifact.artifact_id.clone(),
        artifact.digest.clone(),
    )
}

fn key(artifact: &ArtifactRef) -> Key {
    key_for(&Holder::Selected, artifact)
}

enum Entry {
    Making,
    Ready {
        picture: Picture,
        order: u64,
        /// Put back by [`CardBoard::restore`] and not yet drawn as a still picture: the taking
        /// of another picture does not push it out before its card has shown it once.
        guarded: bool,
    },
    Failed,
    Unavailable,
}

impl Entry {
    fn is_ready(&self) -> bool {
        matches!(self, Entry::Ready { .. })
    }
}

#[derive(Default)]
struct Inner {
    entries: BTreeMap<Key, Entry>,
    order: u64,
    /// The cards of the frame last drawn, of every holder: another picture taken or put back
    /// does not push theirs out. It orders eviction and permits nothing.
    protected: BTreeSet<Key>,
}

/// The pictures of one projection. `Clone` gives an empty board: a held cut does not copy
/// pictures (and the texture handles inside them).
#[derive(Default)]
pub struct CardBoard {
    inner: Arc<Mutex<Inner>>,
}

impl Clone for CardBoard {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl CardBoard {
    /// Another hold on the same board, for the feature that fills it.
    pub fn handle(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What `artifact`'s card shows. A picture not yet uploaded is, here, on the thread that
    /// draws.
    pub fn view(&self, ctx: &Context, artifact: &ArtifactRef) -> CardView {
        self.view_for(&Holder::Selected, ctx, artifact)
    }

    /// What `holder`'s card of `artifact` shows.
    pub fn view_for(&self, holder: &Holder, ctx: &Context, artifact: &ArtifactRef) -> CardView {
        let mut inner = self.lock();
        let name = format!("card-snapshot-{}", artifact.artifact_id);
        match inner.entries.get_mut(&key_for(holder, artifact)) {
            None => CardView::NotTaken,
            Some(Entry::Making) => CardView::Making,
            Some(Entry::Failed) => CardView::Failed,
            Some(Entry::Unavailable) => CardView::Unavailable,
            Some(Entry::Ready { picture, .. }) => {
                if let Picture::Pending(image) = picture {
                    let image = std::mem::take(image);
                    *picture =
                        Picture::Uploaded(ctx.load_texture(name, image, TextureOptions::LINEAR));
                }
                match picture {
                    Picture::Uploaded(texture) => CardView::Picture(texture.clone()),
                    Picture::Pending(_) => CardView::NotTaken,
                }
            }
        }
    }

    /// What the height of a card that shows `artifact`'s picture depends on: whether the picture
    /// is not taken, in the making, given up, or kept (and its size). A change of it is a change
    /// of what the conversation lays out, whether it comes from the making or the keeping.
    pub fn shape(&self, artifact: &ArtifactRef) -> (u8, [usize; 2]) {
        match self.lock().entries.get(&key(artifact)) {
            None => (0, [0, 0]),
            Some(Entry::Making) => (1, [0, 0]),
            Some(Entry::Failed | Entry::Unavailable) => (2, [0, 0]),
            Some(Entry::Ready { picture, .. }) => (
                3,
                match picture {
                    Picture::Pending(image) => image.resolution(),
                    Picture::Uploaded(texture) => texture.resolution(),
                },
            ),
        }
    }

    /// No renderer could take a picture of `artifact`: the card has nothing to run in place.
    pub fn is_unavailable(&self, artifact: &ArtifactRef) -> bool {
        matches!(
            self.lock().entries.get(&key(artifact)),
            Some(Entry::Unavailable)
        )
    }

    /// Any state is known: it is neither asked for again nor given another turn.
    pub fn known(&self, artifact: &ArtifactRef) -> bool {
        self.known_for(&Holder::Selected, artifact)
    }

    pub fn known_for(&self, holder: &Holder, artifact: &ArtifactRef) -> bool {
        self.lock().entries.contains_key(&key_for(holder, artifact))
    }

    pub fn pictures(&self) -> usize {
        self.lock()
            .entries
            .values()
            .filter(|entry| matches!(entry, Entry::Ready { .. }))
            .count()
    }

    #[cfg(test)]
    pub fn failures(&self) -> usize {
        self.lock()
            .entries
            .values()
            .filter(|entry| matches!(entry, Entry::Failed))
            .count()
    }

    /// What a result of the making of a picture writes never replaces a picture that is
    /// there: one put back by [`Self::restore`] is the page's own, whatever a request that
    /// started before it found.
    fn put(&self, holder: &Holder, artifact: &ArtifactRef, entry: Entry) {
        let mut inner = self.lock();
        let key = key_for(holder, artifact);
        if !inner.entries.get(&key).is_some_and(Entry::is_ready) {
            inner.entries.insert(key, entry);
        }
    }

    pub fn making(&self, artifact: &ArtifactRef) {
        self.making_for(&Holder::Selected, artifact);
    }

    pub fn making_for(&self, holder: &Holder, artifact: &ArtifactRef) {
        self.put(holder, artifact, Entry::Making);
    }

    pub fn failed(&self, artifact: &ArtifactRef) {
        self.failed_for(&Holder::Selected, artifact);
    }

    pub fn failed_for(&self, holder: &Holder, artifact: &ArtifactRef) {
        self.put(holder, artifact, Entry::Failed);
    }

    pub fn unavailable(&self, artifact: &ArtifactRef) {
        self.unavailable_for(&Holder::Selected, artifact);
    }

    pub fn unavailable_for(&self, holder: &Holder, artifact: &ArtifactRef) {
        self.put(holder, artifact, Entry::Unavailable);
    }

    /// The texture of the picture of `artifact` when it is already on the GPU side (a card
    /// that drew it has uploaded it). Another hold on the same texture: no pixel is copied.
    pub fn texture(&self, artifact: &ArtifactRef) -> Option<TextureHandle> {
        match self.lock().entries.get(&key(artifact)) {
            Some(Entry::Ready {
                picture: Picture::Uploaded(texture),
                ..
            }) => Some(texture.clone()),
            _ => None,
        }
    }

    /// Puts the picture `texture` back as the picture of `artifact`, always. A picture that is
    /// there for the same page (a request made again meanwhile) is replaced by it. At
    /// [`MAX_PICTURES`] one other picture goes: the oldest of a page neither in `shown` nor
    /// protected (see [`Self::protect`]), else the oldest of all. The picture put back is
    /// guarded until [`Self::seen`] says its card is drawn again.
    pub fn restore(&self, artifact: &ArtifactRef, texture: TextureHandle, shown: &[ArtifactRef]) {
        let mut inner = self.lock();
        let shown: Vec<Key> = shown.iter().map(key).collect();
        inner.entries.remove(&key(artifact));
        let kept = inner.entries.values().filter(|e| e.is_ready()).count();
        if kept >= MAX_PICTURES {
            let oldest = inner
                .entries
                .iter()
                .filter_map(|(key, entry)| match entry {
                    Entry::Ready { order, .. } => Some((
                        shown.contains(key) || inner.protected.contains(key),
                        *order,
                        key,
                    )),
                    _ => None,
                })
                .min()
                .map(|(_, _, key)| key.clone());
            if let Some(oldest) = oldest {
                inner.entries.remove(&oldest);
            }
        }
        inner.order += 1;
        let order = inner.order;
        inner.entries.insert(
            key(artifact),
            Entry::Ready {
                picture: Picture::Uploaded(texture),
                order,
                guarded: true,
            },
        );
    }

    /// The pages of the cards drawn in view now: what was put back for them has been shown.
    pub fn seen(&self, shown: &[ArtifactRef]) {
        let mut inner = self.lock();
        for artifact in shown {
            if let Some(Entry::Ready { guarded, .. }) = inner.entries.get_mut(&key(artifact)) {
                *guarded = false;
            }
        }
    }

    /// Back to not taken (a request that gave way, or was dropped, is not a failure).
    pub fn forget(&self, artifact: &ArtifactRef) {
        self.forget_for(&Holder::Selected, artifact);
    }

    pub fn forget_for(&self, holder: &Holder, artifact: &ArtifactRef) {
        let mut inner = self.lock();
        let key = key_for(holder, artifact);
        if matches!(inner.entries.get(&key), Some(Entry::Making)) {
            inner.entries.remove(&key);
        }
    }

    /// Keeps the picture of `artifact`. At [`MAX_PICTURES`] the oldest picture of a page not
    /// in `shown`, not protected (see [`Self::protect`]) and not put back by [`Self::restore`]
    /// and still unseen goes; when every picture is of such a page the new one is not kept (and
    /// the page stays not taken). A picture already there for the page is not replaced. True
    /// when the picture was kept.
    pub fn ready(&self, artifact: &ArtifactRef, image: ColorImage, shown: &[ArtifactRef]) -> bool {
        self.ready_for(&Holder::Selected, artifact, image, shown)
    }

    /// [`Self::ready`] for `holder`; `shown` is always of the conversation.
    pub fn ready_for(
        &self,
        holder: &Holder,
        artifact: &ArtifactRef,
        image: ColorImage,
        shown: &[ArtifactRef],
    ) -> bool {
        let mut inner = self.lock();
        let shown: Vec<Key> = shown.iter().map(key).collect();
        let new = key_for(holder, artifact);
        if inner.entries.get(&new).is_some_and(Entry::is_ready) {
            return false;
        }
        inner.entries.remove(&new);
        let kept = inner
            .entries
            .values()
            .filter(|entry| matches!(entry, Entry::Ready { .. }))
            .count();
        if kept >= MAX_PICTURES {
            let oldest = inner
                .entries
                .iter()
                .filter_map(|(key, entry)| match entry {
                    Entry::Ready { order, guarded, .. }
                        if !shown.contains(key) && !inner.protected.contains(key) && !guarded =>
                    {
                        Some((*order, key))
                    }
                    _ => None,
                })
                .min()
                .map(|(_, key)| key.clone());
            let Some(oldest) = oldest else {
                return false;
            };
            inner.entries.remove(&oldest);
        }
        inner.order += 1;
        let order = inner.order;
        inner.entries.insert(
            new,
            Entry::Ready {
                picture: Picture::Pending(image),
                order,
                guarded: false,
            },
        );
        true
    }

    /// The cards of the frame just drawn. True when the set is another one than before.
    pub fn protect(&self, cards: impl IntoIterator<Item = (Holder, ArtifactRef)>) -> bool {
        let cards: BTreeSet<Key> = cards
            .into_iter()
            .map(|(holder, artifact)| key_for(&holder, &artifact))
            .collect();
        let mut inner = self.lock();
        let changed = inner.protected != cards;
        inner.protected = cards;
        changed
    }

    /// Drops every lane board entry, in any state, whose grant `grants` no longer holds.
    pub(in crate::core_client) fn purge(&self, grants: &LaneGrants) {
        self.lock()
            .entries
            .retain(|(holder, project, thread, ..), _| match holder {
                Holder::Selected => true,
                Holder::LaneBoard { lead, grant } => {
                    grants.grant(project, lead, thread) == Some(*grant)
                }
            });
    }

    /// Everything goes: the conversation or the connection it was made for is gone.
    pub fn clear(&self) {
        self.lock().entries.clear();
    }
}

#[cfg(test)]
#[path = "card_snapshots_tests.rs"]
mod tests;
