//! The Ctrl+K thread search: a modal that narrows the threads this client already holds by
//! title at once, adds what the core's `search_threads` finds in the thread texts of the
//! project it was opened in, and opens the one chosen (ADR 0045, E5).
//!
//! The title rows never wait for the core. The core's page-by-page search (its rules are in
//! `features::workspace`'s `body_search`) only adds rows: a thread this client can open
//! that the titles did not list, and the snippet around the first match.
use workbench_protocol::{
    ids::{ProjectId, ThreadId},
    views::ThreadSummary,
};

use super::cache::Cache;
use super::features::workspace::{SearchScope, SearchState, SearchStop, SearchView};
use super::web_shell::dom as web_dom;
use crate::theme::text::{h3, muted};
use crate::theme::tokens::*;
use crate::theme::widgets::surface_frame;

const QUERY_HINT: &str = "Search threads by title and text";
/// The field of the search among the page's elements.
const DOM_KEY: &str = "thread-search-query";
const NEEDS_PROJECT: &str = "Select a project to search the text of its threads";
const SEARCHING: &str = "Searching thread text…";
const INDEX_OFF: &str = "Thread text search is switched off; only titles are searched";
const TITLE_SCAN_LIMITED: &str = "Older titles matched whole words only";
pub(super) const QUERY_LABEL: &str = "Thread search query";
const NO_MATCHES: &str = "No matching threads";
const RESULT_MAX_HEIGHT: f32 = 360.0;

/// One thread the search offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub project: ProjectId,
    pub thread: ThreadId,
    pub title: String,
    pub archived: bool,
    /// Redacted text around the first match in the thread, when the core found one.
    pub snippet: Option<String>,
}

/// The threads of `project` (every project when `None`) whose title holds each word of
/// `query`, ignoring case, newest first. A blank query matches every thread. Use the
/// same current title and archive state as the sidebar.
///
/// The replacement point for the core's `search_threads`: same inputs, rows out.
pub fn search_titles(cache: &Cache, project: Option<&ProjectId>, query: &str) -> Vec<Row> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut found: Vec<(&ThreadSummary, Row)> = cache
        .threads
        .values()
        .filter(|summary| project.is_none_or(|project| &summary.project == project))
        .filter_map(|summary| {
            let lowered = summary.title.to_lowercase();
            words.iter().all(|word| lowered.contains(word)).then(|| {
                let row = Row {
                    project: summary.project.clone(),
                    thread: summary.id.clone(),
                    title: summary.title.clone(),
                    archived: summary.archived,
                    snippet: None,
                };
                (summary, row)
            })
        })
        .collect();
    found.sort_by(|(left, _), (right, _)| {
        (right.updated_at, &right.id).cmp(&(left.updated_at, &left.id))
    });
    found.into_iter().map(|(_, row)| row).collect()
}

/// The title rows plus what the core found for the same project and query: its snippets
/// go to the rows already listed, and a thread this client can open that the titles did not
/// list is added after them. The core's hits of another query or project are not shown.
fn merge_rows(
    mut rows: Vec<Row>,
    view: &SearchView<'_>,
    cache: &Cache,
    scope: Option<&SearchScope>,
) -> Vec<Row> {
    let Some(scope) = scope.filter(|scope| view.scope == Some(*scope)) else {
        return rows;
    };
    for hit in view.hits {
        let snippet = hit.snippet.clone();
        if let Some(row) = rows.iter_mut().find(|row| row.thread == hit.thread) {
            if row.snippet.is_none() {
                row.snippet = snippet;
            }
            continue;
        }
        let Some(summary) = cache
            .threads
            .get(hit.thread.as_str())
            .filter(|summary| summary.project == scope.project)
        else {
            continue;
        };
        if hit.title_only && !title_still_matches(&scope.query, &summary.title) {
            continue;
        }
        rows.push(Row {
            project: summary.project.clone(),
            thread: summary.id.clone(),
            title: summary.title.clone(),
            archived: summary.archived,
            snippet,
        });
    }
    rows
}

/// Match the acceptance rule of `TitleQuery::score` / `word_score` in
/// `runtime/src/meta/threads/host.rs`, without re-ranking the core's results.
fn title_still_matches(query: &str, title: &str) -> bool {
    let title = title.to_lowercase();
    query.split_whitespace().all(|word| {
        let mut rest = title.chars();
        word.to_lowercase().chars().all(|c| rest.any(|t| t == c))
    })
}

/// Keys pressed this frame that act on the search.
#[derive(Debug, Clone, Copy, Default)]
struct Keys {
    down: bool,
    up: bool,
    enter: bool,
    escape: bool,
}

/// What a frame of the open modal decided.
pub enum Outcome {
    Open(Row),
    Close,
}

/// A button of the core search's status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Search more: the next pages of the core's search.
    Continue,
    /// Search again from the first page.
    Research,
}

#[derive(Default)]
pub struct ThreadSearch {
    open: bool,
    /// The project the search was opened in: the selected one, else every project.
    project: Option<ProjectId>,
    query: String,
    selected: usize,
    focus_pending: bool,
    /// An IME conversion is open in the query field.
    composing: bool,
    keys: Keys,
    /// The status line's button clicked this frame, for the window to pass on.
    request: Option<Request>,
    /// Where the rows are scrolled to and how tall the view was in the last frame.
    scroll_y: f32,
    view_height: f32,
    /// The text changed: the rows start from the top again.
    scroll_reset: bool,
    /// The query as of the last frame that had no IME conversion open.
    settled: String,
}

impl ThreadSearch {
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// What the core is asked to search: the project the modal was opened in and the
    /// trimmed query. `None` while closed, without a project, or with a blank query.
    ///
    /// The query is the last one typed outside an IME conversion: while one is open the
    /// field holds text still being converted, which is not searched until it is committed.
    pub fn scope(&self) -> Option<SearchScope> {
        let query = self.settled.trim();
        (self.open && !query.is_empty())
            .then(|| {
                self.project.clone().map(|project| SearchScope {
                    project,
                    query: query.to_owned(),
                })
            })
            .flatten()
    }

    /// The status line's button clicked in the last frame, once.
    pub fn take_request(&mut self) -> Option<Request> {
        self.request.take()
    }

    /// Where the rows are scrolled to and how tall their view is, for the tests.
    #[cfg(test)]
    pub(super) fn scroll_view(&self) -> (f32, f32) {
        (self.scroll_y, self.view_height)
    }

    fn settle_query(&mut self) {
        if !self.composing {
            self.settled.clone_from(&self.query);
        }
    }

    pub(super) fn open(&mut self, project: Option<ProjectId>) {
        *self = Self {
            open: true,
            project,
            focus_pending: true,
            ..Self::default()
        };
    }

    fn close(&mut self) {
        *self = Self::default();
    }

    /// Before the dock is drawn: Ctrl+K opens or closes the search, and while it is open
    /// its keys leave the frame's input, so Esc closes it instead of stopping the chat
    /// behind it and the arrows do not move the composer's cursor.
    pub fn begin_frame(&mut self, ctx: &egui::Context, selected_project: Option<&ProjectId>) {
        // Another modal owns input: Ctrl+K is left alone, so two modals never stack.
        let can_toggle = self.open || ctx.memory(|memory| memory.top_modal_layer()).is_none();
        if can_toggle && web_dom::consume_key_any(ctx, egui::Modifiers::COMMAND, egui::Key::K) {
            if self.open {
                self.close();
            } else {
                self.open(selected_project.cloned());
            }
        }
        if !self.open {
            return;
        }
        let (for_ime, composing) = ctx.input(|input| ime_keys(&input.events, self.composing));
        self.composing = composing;
        let none = egui::Modifiers::NONE;
        let keys = Keys {
            down: web_dom::consume_key_any(ctx, none, egui::Key::ArrowDown),
            up: web_dom::consume_key_any(ctx, none, egui::Key::ArrowUp),
            enter: web_dom::consume_key_any(ctx, none, egui::Key::Enter),
            escape: web_dom::consume_key_any(ctx, none, egui::Key::Escape),
        };
        if !for_ime {
            self.keys = keys;
        }
    }

    /// Draws the modal when open. `Open` and `Close` have already closed it.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        cache: &Cache,
        search: SearchView<'_>,
    ) -> Option<Outcome> {
        if !self.open {
            return None;
        }
        let keys = std::mem::take(&mut self.keys);
        let mut outcome = keys.escape.then_some(Outcome::Close);
        let focus = std::mem::take(&mut self.focus_pending);
        let query_before = self.query.clone();
        let scope = self.scope();
        let rows = merge_rows(
            search_titles(cache, self.project.as_ref(), &self.query),
            &search,
            cache,
            scope.as_ref(),
        );
        let searched = scope
            .as_ref()
            .is_some_and(|scope| search.scope == Some(scope));
        let waiting_for_project = self.project.is_none() && !self.query.trim().is_empty();
        let mut request = None;
        // The rows were found for the text as it was before this frame's typing, so a
        // key that arrives with a keystroke acts on those rows, as the person saw them.
        self.selected = step(self.selected, rows.len(), keys.up, keys.down);
        let reset_scroll = std::mem::take(&mut self.scroll_reset);
        let mut clicked = None;
        let modal = egui::Modal::new(egui::Id::unique("core-thread-search"))
            .backdrop_color(palette().OVERLAY)
            .frame(surface_frame(palette().SURFACE_RAISED))
            .show(ctx, |ui| {
                ui.set_width(
                    (ctx.viewport_rect().width() * 0.6).min(PROVIDER_MODAL_MAX_WIDTH) - SP_4 * 4.0,
                );
                ui.spacing_mut().item_spacing = egui::vec2(SP_2, SP_2);
                ui.label(h3("Search threads"));
                if web_dom::available(ui.ctx()) {
                    // The page's element: egui's text edit gets no keyboard in a browser tab.
                    web_dom::Field::line(DOM_KEY, QUERY_LABEL)
                        .hint(QUERY_HINT)
                        .focus(focus)
                        .show(
                            ui,
                            &mut self.query,
                            egui::vec2(ui.available_width(), ROW_COMPACT),
                        );
                } else {
                    let query = ui.add(
                        egui::TextEdit::singleline(&mut self.query)
                            .hint_text(QUERY_HINT)
                            .desired_width(f32::INFINITY),
                    );
                    query.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::TextInput, true, QUERY_LABEL)
                    });
                    if focus {
                        query.request_focus();
                    }
                }
                let searching =
                    searched && matches!(search.state, SearchState::Ready | SearchState::Searching);
                if rows.is_empty() && !searching {
                    ui.label(muted(NO_MATCHES));
                }
                // Every row can be scrolled to and chosen. Only the rows in view are laid out, so
                // a project with thousands of threads costs no more than one with a few.
                let lines = if rows.iter().any(|row| row.snippet.is_some()) {
                    2.0
                } else {
                    1.0
                };
                let spacing = ui.spacing().item_spacing.y;
                // A title button is as tall as its text and padding when that is more than the minimum.
                let line = ui.spacing().interact_size.y.max(
                    ui.text_style_height(&egui::TextStyle::Button)
                        + 2.0 * ui.spacing().button_padding.y,
                );
                let row_height = line * lines + spacing * (lines - 1.0);
                let pitch = row_height + spacing;
                // The view's height follows from the rows, not from last frame's layout, so
                // it does not creep while rows are added.
                let height = (rows.len() as f32 * pitch).min(RESULT_MAX_HEIGHT);
                let mut area = egui::ScrollArea::vertical()
                    .min_scrolled_height(height)
                    .max_height(height)
                    .auto_shrink([false, false]);
                if reset_scroll {
                    area = area.vertical_scroll_offset(0.0);
                } else if keys.up || keys.down {
                    let top = self.selected as f32 * pitch;
                    let bottom = top + row_height;
                    if top < self.scroll_y {
                        area = area.vertical_scroll_offset(top);
                    } else if bottom > self.scroll_y + self.view_height {
                        area = area.vertical_scroll_offset(bottom - self.view_height);
                    }
                }
                let selected = self.selected;
                let output = area.show_rows(ui, row_height, rows.len(), |ui, range| {
                    for index in range {
                        let row = &rows[index];
                        ui.scope(|ui| {
                            ui.set_min_height(row_height);
                            let label = if row.archived {
                                format!("{} (archived)", row.title)
                            } else {
                                row.title.clone()
                            };
                            // One line, cut with an ellipsis: a wrapped title would be taller
                            // than the fixed row the scroll position is worked out from, and
                            // the chosen row could stay below the view.
                            let title = egui::Button::selectable(index == selected, label)
                                .truncate()
                                .min_size(egui::vec2(ui.available_width(), 0.0));
                            if ui.add(title).clicked() {
                                clicked = Some(row.clone());
                            }
                            if let Some(snippet) = &row.snippet {
                                ui.add(egui::Label::new(muted(snippet)).truncate());
                            }
                        });
                    }
                });
                self.scroll_y = output.state.unclamped_offset().y;
                self.view_height = output.inner_rect.height();
                if waiting_for_project {
                    ui.label(muted(NEEDS_PROJECT));
                }
                if searched {
                    request = status_line(ui, &search);
                }
            });
        if request.is_some() {
            self.request = request;
        }
        self.settle_query();
        if self.query != query_before {
            self.selected = 0;
            self.scroll_reset = true;
        } else if keys.enter && outcome.is_none() {
            outcome = rows.get(self.selected).cloned().map(Outcome::Open);
        }
        if let Some(row) = clicked {
            outcome = Some(Outcome::Open(row));
        }
        if outcome.is_none() && modal.should_close() {
            outcome = Some(Outcome::Close);
        }
        if outcome.is_some() {
            self.close();
        }
        outcome
    }
}

/// What the core's search is doing, and the button that goes on when it paused or stopped.
fn status_line(ui: &mut egui::Ui, search: &SearchView<'_>) -> Option<Request> {
    let mut request = None;
    if let Some(index) = search.index {
        if index.enabled == Some(false) {
            ui.label(muted(INDEX_OFF));
        } else if index.unindexed > 0 || index.backfill_in_progress {
            ui.label(muted(format!(
                "{} runs are not searchable yet; their text may match later",
                index.unindexed
            )));
        }
    }
    if search.title_scan_limited {
        ui.label(muted(TITLE_SCAN_LIMITED));
    }
    match search.state {
        SearchState::Ready | SearchState::Searching => {
            ui.label(muted(SEARCHING));
        }
        SearchState::Paused => {
            if ui.button("Search more").clicked() {
                request = Some(Request::Continue);
            }
        }
        SearchState::Stopped(stop) => {
            ui.label(muted(match stop {
                SearchStop::Conflict => "The thread text search was interrupted by a change",
                SearchStop::Failed(message) => message.as_str(),
            }));
            if ui.button("Search again").clicked() {
                request = Some(Request::Research);
            }
        }
        SearchState::Idle | SearchState::Done => {}
    }
    request
}

/// Whether this frame's Enter, Esc and arrows belong to an IME conversion, and whether one
/// is still open after the frame. They do while a conversion was open or is being edited,
/// and in the frame that commits it. An empty preedit alone is no conversion: a conversion
/// ends with one, and Fcitx5 repeats it after every commit until the field loses focus, so
/// it must not hold the keys back.
pub(super) fn ime_keys(events: &[egui::Event], mut composing: bool) -> (bool, bool) {
    let mut for_ime = composing;
    for event in events {
        if let egui::Event::Ime(ime) = event {
            match ime {
                egui::ImeEvent::Preedit { text, .. } if !text.is_empty() => {
                    composing = true;
                    for_ime = true;
                }
                egui::ImeEvent::Commit(_) => {
                    composing = false;
                    for_ime = true;
                }
                egui::ImeEvent::Preedit { .. } => composing = false,
                _ => {}
            }
        }
    }
    (for_ime, composing)
}

/// The selection after Up or Down, kept within `rows` rows.
fn step(selected: usize, rows: usize, up: bool, down: bool) -> usize {
    let last = rows.saturating_sub(1);
    let selected = selected.min(last);
    match (up, down) {
        (true, false) => selected.saturating_sub(1),
        (false, true) => (selected + 1).min(last),
        _ => selected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cache_of(threads: &[(&str, &str, &str, u64)]) -> Cache {
        let mut cache = Cache::default();
        for (id, project, title, updated) in threads {
            let summary: ThreadSummary = serde_json::from_value(json!({
                "id": id, "project": project, "title": title, "state": "idle",
                "revision": "1", "updated_at": updated.to_string(),
            }))
            .unwrap();
            cache.threads.insert((*id).into(), summary);
        }
        cache
    }

    fn titles(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|row| row.title.as_str()).collect()
    }

    // Given: threads in two projects with different titles and ages
    // When: the query holds words, in another case or order, or is blank
    // Then: only threads whose title holds every word match, newest first
    #[test]
    fn titles_are_narrowed_by_every_word_ignoring_case_newest_first() {
        let cache = cache_of(&[
            ("a", "p1", "Fix login redirect", 10),
            ("b", "p1", "Refactor storage writer", 30),
            ("c", "p2", "Login page copy", 20),
        ]);
        assert_eq!(
            titles(&search_titles(&cache, None, "  ")),
            [
                "Refactor storage writer",
                "Login page copy",
                "Fix login redirect"
            ]
        );
        assert_eq!(
            titles(&search_titles(&cache, None, "LOGIN")),
            ["Login page copy", "Fix login redirect"]
        );
        assert_eq!(
            titles(&search_titles(&cache, None, "redirect fix")),
            ["Fix login redirect"]
        );
        assert!(search_titles(&cache, None, "login storage").is_empty());
    }

    // Given: the same threads
    // When: the search is scoped to one project
    // Then: other projects' threads are not offered, and each row names its own project
    #[test]
    fn a_project_scope_leaves_out_the_other_projects() {
        let cache = cache_of(&[
            ("a", "p1", "Fix login redirect", 10),
            ("c", "p2", "Login page copy", 20),
        ]);
        let p2 = ProjectId::new("p2").unwrap();
        let rows = search_titles(&cache, Some(&p2), "login");
        assert_eq!(titles(&rows), ["Login page copy"]);
        assert_eq!(rows[0].project, p2);
        assert_eq!(rows[0].thread.as_str(), "c");
    }

    #[test]
    fn an_archived_thread_needs_only_its_summary_to_be_found_and_marked() {
        let mut cache = cache_of(&[("a", "p1", "Renamed spike", 10)]);
        cache.threads.get_mut("a").unwrap().archived = true;
        let rows = search_titles(&cache, None, "spike");
        assert_eq!(titles(&rows), ["Renamed spike"]);
        assert!(rows[0].archived);
    }

    fn title_search_view<'a>(
        scope: &'a SearchScope,
        hits: &'a [crate::core_client::features::workspace::BodyHit],
    ) -> SearchView<'a> {
        SearchView {
            scope: Some(scope),
            hits,
            state: &SearchState::Done,
            index: None,
            title_scan_limited: false,
        }
    }

    fn core_title_hit() -> crate::core_client::features::workspace::BodyHit {
        workbench_protocol::namespaces::workspace::ThreadSearchHit {
            thread: ThreadId::new("a").unwrap(),
            title: Some("Payment gateway rewrite".into()),
            snippet: None,
            snippet_kind: Some("title".into()),
            archived: false,
        }
        .into()
    }

    #[test]
    fn a_late_title_reply_cannot_list_a_thread_under_its_old_name() {
        let cache = cache_of(&[("a", "p1", "Refactor tests", 10)]);
        let scope = SearchScope {
            project: ProjectId::new("p1").unwrap(),
            query: "PMGW".into(),
        };
        let hits = [core_title_hit()];
        assert!(
            merge_rows(
                vec![],
                &title_search_view(&scope, &hits),
                &cache,
                Some(&scope),
            )
            .is_empty()
        );
    }

    #[test]
    fn fuzzy_rows_use_the_current_title_for_each_word_and_never_need_a_second_reply() {
        let hits = [core_title_hit()];
        let mut cache = Cache::default();
        let mut scope = SearchScope {
            project: ProjectId::new("p1").unwrap(),
            query: "PMGW".into(),
        };
        let rows = |cache: &Cache, scope: &SearchScope| {
            merge_rows(
                search_titles(cache, Some(&scope.project), &scope.query),
                &title_search_view(scope, &hits),
                cache,
                Some(scope),
            )
        };
        assert!(rows(&cache, &scope).is_empty());
        cache = cache_of(&[("a", "p1", "Payment gateway rewrite", 10)]);
        for query in ["PMGW", "pg", "pg rwt"] {
            scope.query = query.into();
            let found = rows(&cache, &scope);
            assert_eq!(titles(&found), ["Payment gateway rewrite"]);
            assert_eq!(found[0].snippet, None);
        }
        scope.query = "pg xyz".into();
        assert!(rows(&cache, &scope).is_empty());

        scope.query = "PMGW".into();
        cache.threads.get_mut("a").unwrap().title = "Payment gateway rewrite v2".into();
        assert_eq!(
            titles(&rows(&cache, &scope)),
            ["Payment gateway rewrite v2"]
        );
        cache.threads.get_mut("a").unwrap().title = "Refactor tests".into();
        assert!(rows(&cache, &scope).is_empty());

        let mut search = ThreadSearch::default();
        search.open(Some(scope.project.clone()));
        search.query.clone_from(&scope.query);
        search.settle_query();
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            search.keys.enter = true;
            assert!(!matches!(
                search.show(ui.ctx(), &cache, title_search_view(&scope, &hits)),
                Some(Outcome::Open(_))
            ));
        })
        .drop_without_applying_deltas();
        assert!(search.is_open());
    }

    // Given: sixty title matches and a thread only the core's text search found
    // When: the rows are merged
    // Then: none is dropped, and the core's thread is the last row
    #[test]
    fn merged_rows_are_not_capped_and_the_core_row_follows_the_titles() {
        let threads: Vec<(String, String, u64)> = (0..60)
            .map(|n| (format!("t{n}"), format!("bulk {n}"), n))
            .collect();
        let mut specs: Vec<(&str, &str, &str, u64)> = threads
            .iter()
            .map(|(id, title, updated)| (id.as_str(), "p1", title.as_str(), *updated))
            .collect();
        specs.push(("body", "p1", "unrelated title", 0));
        let cache = cache_of(&specs);
        let scope = SearchScope {
            project: ProjectId::new("p1").unwrap(),
            query: "bulk".into(),
        };
        let hit = crate::core_client::features::workspace::BodyHit {
            thread: ThreadId::new("body").unwrap(),
            snippet: Some("the text".into()),
            title_only: false,
        };
        let hits = [hit];
        let state = SearchState::Done;
        let view = SearchView {
            scope: Some(&scope),
            hits: &hits,
            state: &state,
            index: None,
            title_scan_limited: false,
        };
        let titles = search_titles(&cache, Some(&scope.project), "bulk");
        assert_eq!(titles.len(), 60);
        let rows = merge_rows(titles, &view, &cache, Some(&scope));
        assert_eq!(rows.len(), 61);
        assert_eq!(rows[60].thread.as_str(), "body");
        assert_eq!(rows[60].snippet.as_deref(), Some("the text"));
    }

    // Given: an IME conversion open with text still being converted in the field
    // When: the scope is read, and then the conversion is committed
    // Then: the core is asked about the last committed text, and about the new one after
    #[test]
    fn the_core_is_asked_about_committed_text_not_a_conversion() {
        let mut search = ThreadSearch::default();
        search.open(Some(ProjectId::new("p1").unwrap()));
        search.query = "cook".into();
        search.settle_query();
        assert_eq!(search.scope().unwrap().query, "cook");
        search.composing = true;
        search.query = "cookに".into();
        search.settle_query();
        assert_eq!(search.scope().unwrap().query, "cook");
        search.composing = false;
        search.settle_query();
        assert_eq!(search.scope().unwrap().query, "cookに");
    }

    fn preedit(text: &str) -> egui::Event {
        egui::Event::Ime(egui::ImeEvent::Preedit {
            text: text.into(),
            active_range_chars: None,
        })
    }

    // Given: no conversion open, or one open
    // When: a frame carries an empty preedit alone, a non-empty one, or a commit
    // Then: the keys are held back only for an open conversion, an edited one and the
    //       committing frame; the empty preedit Fcitx5 repeats after a commit holds nothing
    #[test]
    fn only_a_conversion_holds_the_keys_back_not_an_empty_preedit() {
        let commit = egui::Event::Ime(egui::ImeEvent::Commit("x".into()));
        assert_eq!(ime_keys(&[], false), (false, false));
        assert_eq!(ime_keys(&[preedit("")], false), (false, false));
        assert_eq!(ime_keys(&[preedit("")], true), (true, false));
        assert_eq!(ime_keys(&[preedit("に")], false), (true, true));
        assert_eq!(ime_keys(&[], true), (true, true));
        assert_eq!(
            ime_keys(&[preedit(""), commit.clone()], true),
            (true, false)
        );
        assert_eq!(ime_keys(&[commit], false), (true, false));
    }

    /// What `begin_frame` takes from one frame holding `events`, with the search open.
    fn keys_of_frame(events: Vec<egui::Event>) -> Keys {
        let ctx = egui::Context::default();
        let mut search = ThreadSearch::default();
        search.open(None);
        let raw = egui::RawInput {
            events,
            ..egui::RawInput::default()
        };
        ctx.run_ui(raw, |ui| search.begin_frame(ui.ctx(), None))
            .drop_without_applying_deltas();
        search.keys
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    // Given: the search open, and a frame in which Esc comes with the empty preedit that
    //        Fcitx5 repeats after a commit
    // When: the frame is taken
    // Then: Esc acts on the search; with a non-empty preedit or a commit in the frame it
    //       belongs to the conversion instead
    #[test]
    fn esc_acts_on_the_search_beside_an_empty_preedit_but_not_beside_a_conversion() {
        let commit = egui::Event::Ime(egui::ImeEvent::Commit("に".into()));
        assert!(keys_of_frame(vec![preedit(""), key(egui::Key::Escape)]).escape);
        assert!(keys_of_frame(vec![key(egui::Key::Escape)]).escape);
        assert!(!keys_of_frame(vec![preedit("に"), key(egui::Key::Escape)]).escape);
        assert!(!keys_of_frame(vec![commit, key(egui::Key::Enter)]).enter);
    }

    // Given: three rows
    // When: Up and Down move the selection past either end, or a stale index is given
    // Then: it stays on the first or last row
    #[test]
    fn the_selection_moves_within_the_rows() {
        assert_eq!(step(0, 3, false, true), 1);
        assert_eq!(step(2, 3, false, true), 2);
        assert_eq!(step(0, 3, true, false), 0);
        assert_eq!(step(1, 3, true, false), 0);
        assert_eq!(step(7, 3, false, false), 2);
        assert_eq!(step(0, 0, false, true), 0);
    }
}
