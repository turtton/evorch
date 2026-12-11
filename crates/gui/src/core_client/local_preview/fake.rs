//! A mailbox-only owner for tests of what drives it: no worker and no helper. A test plays the
//! helper by taking the work the worker would execute and answering it, so the order in which
//! the owner asks for things is observable without a process or a clock.
use super::*;

pub(in crate::core_client) enum Served {
    Open {
        tab: TabId,
        html: Vec<u8>,
        viewport: Viewport,
    },
    Streaming {
        tab: TabId,
        enabled: bool,
    },
    Resize {
        tab: TabId,
        viewport: Viewport,
    },
    Action {
        tab: TabId,
        action: Action,
    },
    Input {
        input: Input,
    },
    Close,
    /// A close was taken and is left unconfirmed until [`LocalPreview::close_done`].
    Closing {
        tab: TabId,
    },
    /// The card snapshot was sent to the helper; it is answered by [`LocalPreview::answer_snapshot`].
    Snapshot {
        tab: TabId,
        html: Vec<u8>,
    },
}

impl LocalPreview {
    pub(in crate::core_client) fn detached() -> Self {
        Self {
            shared: Arc::new(Shared::default()),
            worker: None,
        }
    }

    /// The next thing the worker would do, done as a helper that accepts everything. An action
    /// stays in flight until [`Self::answer`].
    pub(in crate::core_client) fn serve_next(&self) -> Option<Served> {
        self.serve_next_holding(false)
    }

    /// [`Self::serve_next`], but an Open is not answered when `hold_open`: its tab stays opening
    /// until [`Self::open_ready`].
    pub(in crate::core_client) fn serve_next_holding(&self, hold_open: bool) -> Option<Served> {
        self.serve_next_with(hold_open, false)
    }

    /// [`Self::serve_next`], but a close is taken and not confirmed: the place stays held until
    /// [`Self::close_done`].
    pub(in crate::core_client) fn serve_next_holding_close(&self) -> Option<Served> {
        self.serve_next_with(false, true)
    }

    /// The helper confirms a close that was held.
    pub(in crate::core_client) fn close_done(&self, tab: TabId) {
        self.shared.state.lock().unwrap().held_closes.remove(&tab);
        finish_tab(&self.shared, tab, Error::Cancelled);
    }

    pub(in crate::core_client) fn serve_next_with(
        &self,
        hold_open: bool,
        hold_close: bool,
    ) -> Option<Served> {
        let next = self.shared.state.lock().unwrap().next();
        let (tab, work) = next?;
        Some(match work {
            Work::Open(open) => {
                if !hold_open {
                    commit_update(&self.shared, tab, Update::Opened(open.viewport));
                }
                Served::Open {
                    tab,
                    html: open.html,
                    viewport: open.viewport,
                }
            }
            Work::Close { .. } if hold_close => {
                self.shared.state.lock().unwrap().held_closes.insert(tab);
                Served::Closing { tab }
            }
            Work::Close { .. } => {
                finish_tab(&self.shared, tab, Error::Cancelled);
                Served::Close
            }
            Work::Streaming(enabled) => {
                commit_update(&self.shared, tab, Update::Streaming(enabled));
                Served::Streaming { tab, enabled }
            }
            Work::Resize(viewport) => {
                commit_update(&self.shared, tab, Update::Resized(viewport));
                Served::Resize { tab, viewport }
            }
            Work::Action(action) => Served::Action { tab, action },
            Work::Input(input) => Served::Input { input },
            Work::Snapshot(open) => {
                if let Some(slot) = self.shared.state.lock().unwrap().tabs.get_mut(&tab) {
                    slot.opened = true;
                }
                Served::Snapshot {
                    tab,
                    html: open.html,
                }
            }
        })
    }

    /// The helper answers an Open that was held.
    pub(in crate::core_client) fn open_ready(&self, tab: TabId, viewport: Viewport) {
        commit_update(&self.shared, tab, Update::Opened(viewport));
    }

    pub(in crate::core_client) fn answer(&self, tab: TabId, result: Result<ActionResult, Error>) {
        commit_update(&self.shared, tab, Update::Action(result));
    }

    /// The helper ended without being asked to (what the worker notes when its connection ends).
    pub(in crate::core_client) fn lose_helper(&self) {
        self.shared.state.lock().unwrap().helper_lost = true;
    }

    /// The helper answers a card snapshot (its tab is closed in the same step).
    pub(in crate::core_client) fn answer_snapshot(
        &self,
        tab: TabId,
        result: Result<Vec<u8>, Error>,
    ) {
        finish_snapshot(&self.shared, tab, result);
    }

    /// A frame of the helper, kept only while the tab is shown and streaming.
    pub(in crate::core_client) fn publish(&self, tab: TabId, frame: Arc<ReceivedFrame>) {
        let state = self.shared.state.lock().unwrap();
        if let Some(slot) = state.tabs.get(&tab)
            && slot.visible
            && slot.streaming
            && !slot.cancelled
        {
            slot.output.lock().unwrap().frame = Some(frame);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: a shown tab whose "start streaming" was sent but whose answer never came
    // When: the owner gives up on that request and the tab is then dropped
    // Then: the helper is told to stop streaming once before the tab is closed, because the
    //       start may have taken effect
    #[test]
    fn an_unanswered_streaming_start_is_stopped_once_before_the_close() {
        let scope = Scope {
            connection: 1,
            selection: 1,
        };
        let local = LocalPreview::detached();
        local.set_scope(Some(scope));
        let tab = local
            .open(
                scope,
                Open {
                    html: b"<p>x</p>".to_vec(),
                    viewport: Viewport {
                        width: 64,
                        height: 64,
                    },
                    frame_rate: 30,
                    timeout_ms: 1000,
                },
            )
            .unwrap();
        let id = match local.serve_next() {
            Some(Served::Open { tab, .. }) => tab,
            _ => panic!("the page is opened first"),
        };
        tab.set_visible(true);
        let (asked, work) = local.shared.state.lock().unwrap().next().unwrap();
        assert!(matches!(work, Work::Streaming(true)) && asked == id);
        fail_update(&local.shared, id, Error::Cancelled, true, false);
        drop(tab);
        assert!(matches!(
            local.serve_next(),
            Some(Served::Streaming { enabled: false, .. })
        ));
        assert!(matches!(local.serve_next(), Some(Served::Close)));
    }

    fn snapshot_scope() -> (LocalPreview, Scope) {
        let scope = Scope {
            connection: 1,
            selection: 1,
        };
        let local = LocalPreview::detached();
        local.set_scope(Some(scope));
        (local, scope)
    }

    // Given: a card snapshot the worker has not sent yet
    // When: the window accepts a pane Open (before its page is read)
    // Then: the snapshot is not sent and ends as set aside, and no snapshot starts while the Open
    //       is on its way; one can start again once it is over
    #[test]
    fn an_accepted_open_stops_an_unsent_snapshot_and_keeps_others_from_starting() {
        let (local, scope) = snapshot_scope();
        let snapshot = local.open_snapshot(scope, b"<p>card</p>".to_vec()).unwrap();
        local.set_foreground(scope, true);
        assert!(matches!(
            snapshot.status(),
            Status::Ended(Error::Superseded)
        ));
        assert!(matches!(local.serve_next(), Some(Served::Close)));
        assert!(local.serve_next().is_none(), "the snapshot was not sent");
        assert!(matches!(
            local.open_snapshot(scope, b"<p>card</p>".to_vec()),
            Err(Error::Busy)
        ));
        assert_eq!(local.snapshot_room(scope), SnapshotRoom::Wait);
        local.set_foreground(scope, false);
        assert_eq!(local.snapshot_room(scope), SnapshotRoom::Free);
        assert!(local.open_snapshot(scope, b"<p>card</p>".to_vec()).is_ok());
    }

    // Given: a card snapshot that was sent and has not been answered
    // When: the window accepts a pane Open, and the snapshot is answered afterwards
    // Then: it is closed at once, without the answer, and the late picture is discarded
    #[test]
    fn an_accepted_open_closes_a_sent_snapshot_and_its_late_picture_is_discarded() {
        let (local, scope) = snapshot_scope();
        let snapshot = local.open_snapshot(scope, b"<p>card</p>".to_vec()).unwrap();
        let id = match local.serve_next() {
            Some(Served::Snapshot { tab, .. }) => tab,
            _ => panic!("the snapshot is sent first"),
        };
        local.set_foreground(scope, true);
        assert!(matches!(
            snapshot.status(),
            Status::Ended(Error::Superseded)
        ));
        assert!(matches!(local.serve_next(), Some(Served::Close)));
        local.answer_snapshot(id, Ok(b"\x89PNG late".to_vec()));
        assert!(snapshot.take_result().is_none());
        assert!(matches!(
            snapshot.status(),
            Status::Ended(Error::Superseded)
        ));
    }
}
