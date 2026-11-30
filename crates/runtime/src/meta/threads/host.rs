//! Host-side thread search (GUI search modal).
//!
//! The model tool `thread_search` authorizes every thread against the calling
//! run. The host is not a run: it acts for the user on the project they have
//! open, so it searches as a caller whose only visibility grant is that
//! project's canonical root (ADR 0041 rule 2). Body matching, redaction and the
//! bounded scan are the tool's own, so a host query can never see more than a
//! run working in that project could. Only the first page additionally ranks
//! thread titles with a fuzzy (subsequence) match; the model-facing tool keeps
//! its literal meaning.

use std::collections::HashSet;
use std::path::Path;

use secret_guard::SecretRedactor;
use serde_json::{Value, json};

use storage::threads::ThreadRow;

use super::visibility::Caller;
use super::{Scope, search};
use crate::{AgentRuntime, RunId};

/// Project threads whose titles the fuzzy pass reads, newest first.
const FUZZY_MAX_THREADS: usize = 2000;
const FUZZY_PAGE: usize = 100;
/// Continuation point meaning "titles are done, start the body search": returned
/// when the title matches end exactly on a full page.
const BODY_START: &str = "host:body-start";
/// Continuation point inside the ranked title matches:
/// `host:titles:<score>:<updated_at_ns>:<thread id>`, the ranking key of the
/// last title returned. The next page starts at the first title ranked strictly
/// after that key.
const TITLES_PREFIX: &str = "host:titles:";

/// Most results one host search returns (the tool's page limit).
pub const HOST_SEARCH_MAX_LIMIT: usize = 20;

/// One thread that matched a host search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostThreadHit {
    pub thread_id: String,
    pub title: Option<String>,
    /// Where the first matching text was found: `title`, `user`,
    /// `working_note`, `final_report` or `conversation`. `None` for a listing
    /// without a query.
    pub snippet_kind: Option<String>,
    /// Redacted text around the first match, on one line.
    pub snippet: Option<String>,
    pub archived: bool,
    pub updated_at_ns: i64,
}

/// What the conversation index covered for the searched threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HostSearchIndex {
    /// Whether body indexing is switched on. `None` when it could not be read.
    pub enabled: Option<bool>,
    /// Runs whose bodies are not searchable yet (pending, evicted or missing).
    pub unindexed: u64,
    pub backfill_in_progress: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HostThreadSearch {
    pub hits: Vec<HostThreadHit>,
    /// Pass back as `cursor` to continue after the threads already examined.
    /// `Some` means unexamined threads remain, so an empty `hits` is not
    /// "no match" yet.
    pub next_cursor: Option<String>,
    pub index: HostSearchIndex,
    /// Fuzzy title matching read only the newest threads of a larger project,
    /// so older titles matched exact words only.
    pub title_scan_limited: bool,
}

impl AgentRuntime {
    /// Searches the threads of `project` by title and body. A blank `query`
    /// lists the most recent threads. Titles are matched fuzzily and listed
    /// first, best match first, page by page; bodies match literally, newest
    /// first, once the titles are used up. One call
    /// examines a bounded number of threads: while `next_cursor` is set, call
    /// again with it (same `project` and `query`) to continue. Blocking storage
    /// I/O: call it off the UI thread.
    ///
    /// # Errors
    /// Returns a message when the run store is unavailable, the query is
    /// rejected, or the saved records cannot be read.
    pub fn search_threads_for_host(
        &self,
        project: &Path,
        query: &str,
        limit: usize,
        cursor: Option<&str>,
    ) -> Result<HostThreadSearch, String> {
        let Some(store) = self.shared.run_store.get() else {
            return Err("thread search needs the persistent run store".into());
        };
        // A sentinel ID: the host names no run, and a project-root grant needs none.
        let caller = Caller::new(RunId::new(0), None, Some(project));
        if caller.project_root.is_none() {
            return Err("the project folder is not available".into());
        }
        let scope = Scope::new(store, self, caller, SecretRedactor::from_env());
        let limit = limit.clamp(1, HOST_SEARCH_MAX_LIMIT);
        let query = query.trim();
        let enabled = store
            .handle
            .thread_index_job_status()
            .ok()
            .map(|status| status.settings.enabled);
        let mut args = json!({"limit": limit});
        if !query.is_empty() {
            args["query"] = json!(query);
        }
        // Titles are ranked first: their pages come before any body page, and
        // the cursor says where in the ranking the next page starts.
        let title_start = match cursor {
            None if !query.is_empty() => Some(None),
            Some(cursor) if !query.is_empty() => cursor
                .strip_prefix(TITLES_PREFIX)
                .map(|key| {
                    RankKey::parse(key).map(Some).ok_or_else(|| {
                        "thread_cursor_invalid: repeat the search without cursor".to_owned()
                    })
                })
                .transpose()?,
            _ => None,
        };
        // Lowercased and split once; every title of every scan is scored against it.
        let title_query = TitleQuery::new(query);
        let mut titles = None;
        if let Some(after) = title_start {
            let scan = scan_titles(&scope, &title_query, after.as_ref(), limit)?;
            tracing::debug!(stats = ?scan.stats, "thread search title scan");
            if scan.remaining > 0 || scan.page.len() >= limit {
                // More titles are left, or they filled the page; bodies follow them.
                let next = match scan.page.last() {
                    Some((score, last)) if scan.remaining > 0 => {
                        format!("{TITLES_PREFIX}{}", RankKey::of(*score, last).encode())
                    }
                    _ => BODY_START.to_owned(),
                };
                return Ok(HostThreadSearch {
                    hits: scan.page.iter().map(|(_, hit)| hit.clone()).collect(),
                    next_cursor: Some(next),
                    index: HostSearchIndex {
                        enabled,
                        ..HostSearchIndex::default()
                    },
                    title_scan_limited: scan.limited,
                });
            }
            args["limit"] = json!(limit - scan.page.len());
            titles = Some(scan);
        } else if let Some(cursor) = cursor.filter(|cursor| *cursor != BODY_START) {
            args["cursor"] = json!(cursor);
        }
        let output = search::run(
            &scope,
            serde_json::from_value(args).map_err(|error| error.to_string())?,
        )?;
        let mut search = parse(&output, enabled);
        if let Some(titles) = titles {
            rank_titles(&mut search, titles, &title_query);
        } else if !query.is_empty() {
            // A body page after the title pages: threads already listed as
            // title matches are not listed again. Only which threads match
            // is needed, so no hit is built and nothing is ranked.
            //
            // The exclusion is the title matches *now*, not a record of what
            // earlier pages returned: the server keeps no state between pages
            // and a cursor (1024 bytes at most) cannot carry the returned IDs.
            // A thread listed on a title page and renamed so that its title no
            // longer matches, while its body still does, is therefore listed
            // again here. Like the title pages' own staleness (see
            // `scan_titles`), this is accepted (#1032).
            let titles = title_match_ids(&scope, &title_query)?;
            tracing::debug!(stats = ?titles.stats, "thread search title dedup scan");
            search
                .hits
                .retain(|hit| !titles.ids.contains(&hit.thread_id));
            search.title_scan_limited = titles.limited;
        }
        Ok(search)
    }
}

/// The ranked title matches of a project and one page of them.
pub(super) struct TitleScan {
    /// This page, best first.
    pub(super) page: Vec<(u32, HostThreadHit)>,
    /// Thread IDs of every title match, on this page or not.
    pub(super) all: HashSet<String>,
    /// Title matches ranked after this page.
    pub(super) remaining: usize,
    /// The project has threads the scan did not read.
    pub(super) limited: bool,
    pub(super) stats: TitleScanStats,
}

/// The threads whose titles match, without the hits or their ranking: what a
/// body page needs to skip threads already listed as title matches.
pub(super) struct TitleMatchIds {
    pub(super) ids: HashSet<String>,
    pub(super) limited: bool,
    pub(super) stats: TitleScanStats,
}

/// What one title scan did, for tests and debug logs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct TitleScanStats {
    /// Store pages read.
    pub(super) pages_read: usize,
    /// Visible threads read, whether their title matched or not.
    pub(super) threads_read: usize,
    /// Titles that matched.
    pub(super) matched: usize,
    /// `HostThreadHit`s built.
    pub(super) hits_built: usize,
    /// Matches put through the ranking sort.
    pub(super) ranked: usize,
}

/// The words of a title query, lowercased once for a whole scan.
pub(super) struct TitleQuery {
    words: Vec<String>,
}

impl TitleQuery {
    pub(super) fn new(query: &str) -> Self {
        Self {
            words: query.split_whitespace().map(str::to_lowercase).collect(),
        }
    }

    /// Fuzzy score of `title`, or `None` when some word of the query is not
    /// even a subsequence of the title, or the query has no word. Case-insensitive.
    /// A literal occurrence (best at the start, then at a word start) always
    /// outranks a scattered subsequence, which scores higher the fewer
    /// characters it skips.
    pub(super) fn score(&self, title: &str) -> Option<u32> {
        if self.words.is_empty() {
            return None;
        }
        let title = title.to_lowercase();
        let mut total = 0;
        for word in &self.words {
            total += word_score(&title, word)?;
        }
        Some(total)
    }
}

/// Reads the project's visible threads, newest first, up to the scan limit,
/// and calls `matched` with each row, its redacted title and its score when
/// the title matches. Both scans below walk the threads here, so they share
/// the visibility, the redaction, the matcher and the limit. Returns whether
/// the project has threads the walk did not read.
fn walk_titles(
    scope: &Scope<'_>,
    query: &TitleQuery,
    stats: &mut TitleScanStats,
    mut matched: impl FnMut(&ThreadRow, Option<String>, u32),
) -> Result<bool, String> {
    let Some(root) = scope.caller.project_root.as_deref() else {
        return Ok(false);
    };
    let mut cursor = None;
    loop {
        let page = scope
            .store
            .threads_in_project_visible(root, cursor.as_ref(), FUZZY_PAGE)
            .map_err(|_| super::STORE_ERROR.to_owned())?;
        stats.pages_read += 1;
        stats.threads_read += page.threads.len();
        for row in &page.threads {
            let title = row.title.as_deref().map(|title| scope.redact(title));
            if let Some(score) = title.as_deref().and_then(|title| query.score(title)) {
                stats.matched += 1;
                matched(row, title, score);
            }
        }
        match page.next_cursor {
            Some(next) if stats.threads_read < FUZZY_MAX_THREADS => cursor = Some(next),
            Some(_) => return Ok(true),
            None => return Ok(false),
        }
    }
}

/// The ranking key of a title match: best score first, newest first among
/// equals, then by ID so the order, and with it a cursor into it, is the same
/// on every call. A better rank compares as less.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RankKey {
    score: u32,
    updated_at_ns: i64,
    thread_id: String,
}

impl RankKey {
    fn of(score: u32, hit: &HostThreadHit) -> Self {
        Self {
            score,
            updated_at_ns: hit.updated_at_ns,
            thread_id: hit.thread_id.clone(),
        }
    }

    fn encode(&self) -> String {
        format!("{}:{}:{}", self.score, self.updated_at_ns, self.thread_id)
    }

    /// The thread ID comes last, so it may itself hold `:`.
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.splitn(3, ':');
        let score = parts.next()?.parse().ok()?;
        let updated_at_ns = parts.next()?.parse().ok()?;
        let thread_id = parts.next().filter(|id| !id.is_empty())?.to_owned();
        Some(Self {
            score,
            updated_at_ns,
            thread_id,
        })
    }
}

impl Ord for RankKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .score
            .cmp(&self.score)
            .then_with(|| other.updated_at_ns.cmp(&self.updated_at_ns))
            .then_with(|| self.thread_id.cmp(&other.thread_id))
    }
}

impl PartialOrd for RankKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Scans the title matches and returns up to `limit` of them, best first,
/// starting strictly after the `after` key (the first page when `None`).
///
/// The cursor is a position in the ranking, not a count of threads already
/// returned, so a thread that moved in the ranking between two pages cannot
/// shift the next page onto threads already returned. The ranking is recomputed
/// on every page and the server keeps no state, so a thread that rose above the
/// cursor key after an earlier page is not returned by the later pages (it was
/// not on a page yet), and a thread already returned that fell below it is
/// returned again. Both are accepted.
pub(super) fn scan_titles(
    scope: &Scope<'_>,
    query: &TitleQuery,
    after: Option<&RankKey>,
    limit: usize,
) -> Result<TitleScan, String> {
    let mut stats = TitleScanStats::default();
    let mut matches: Vec<(u32, HostThreadHit)> = Vec::new();
    let limited = walk_titles(scope, query, &mut stats, |row, title, score| {
        matches.push((score, title_hit(row, title)));
    })?;
    stats.hits_built = matches.len();
    stats.ranked = matches.len();
    let all = matches
        .iter()
        .map(|(_, hit)| hit.thread_id.clone())
        .collect();
    if let Some(after) = after {
        matches.retain(|(score, hit)| RankKey::of(*score, hit) > *after);
    }
    sort_ranked(&mut matches);
    let remaining = matches.len().saturating_sub(limit);
    let page = matches.into_iter().take(limit).collect();
    Ok(TitleScan {
        page,
        all,
        remaining,
        limited,
        stats,
    })
}

/// The IDs of every title match and whether the scan stopped at its limit:
/// what [`scan_titles`] reports in `all` and `limited`, without building or
/// sorting a hit.
pub(super) fn title_match_ids(
    scope: &Scope<'_>,
    query: &TitleQuery,
) -> Result<TitleMatchIds, String> {
    let mut stats = TitleScanStats::default();
    let mut ids = HashSet::new();
    let limited = walk_titles(scope, query, &mut stats, |row, _, _| {
        ids.insert(row.thread_id.clone());
    })?;
    Ok(TitleMatchIds {
        ids,
        limited,
        stats,
    })
}

/// Sorts by [`RankKey`]: best score first, newest first among equals, then by ID.
fn sort_ranked(hits: &mut [(u32, HostThreadHit)]) {
    hits.sort_by_cached_key(|(score, hit)| RankKey::of(*score, hit));
}

/// Puts every thread whose title matches ahead of body-only hits, best title
/// first. The result never exceeds the page the literal search was sized for,
/// and a thread already listed on another title page is not listed again.
fn rank_titles(search: &mut HostThreadSearch, titles: TitleScan, query: &TitleQuery) {
    search.title_scan_limited = titles.limited;
    let mut ranked = titles.page;
    let mut body_only = Vec::new();
    for hit in std::mem::take(&mut search.hits) {
        // The literal hit knows where the text matched, so it replaces the bare title hit.
        if let Some(entry) = ranked
            .iter_mut()
            .find(|(_, seen)| seen.thread_id == hit.thread_id)
        {
            entry.1 = hit;
            continue;
        }
        if titles.all.contains(&hit.thread_id) {
            continue;
        }
        match hit.title.as_deref().and_then(|title| query.score(title)) {
            Some(score) => ranked.push((score, hit)),
            None => body_only.push(hit),
        }
    }
    sort_ranked(&mut ranked);
    search.hits = ranked
        .into_iter()
        .map(|(_, hit)| hit)
        .chain(body_only)
        .collect();
}

fn title_hit(row: &ThreadRow, title: Option<String>) -> HostThreadHit {
    HostThreadHit {
        thread_id: row.thread_id.clone(),
        title,
        snippet_kind: Some("title".into()),
        snippet: None,
        archived: row.archived,
        updated_at_ns: row.updated_at_ns,
    }
}

fn word_score(title: &str, word: &str) -> Option<u32> {
    if let Some(at) = title.find(word) {
        let word_start = title[..at]
            .chars()
            .next_back()
            .is_none_or(|before| !before.is_alphanumeric());
        return Some(match (at, word_start) {
            (0, _) => 1000,
            (_, true) => 800,
            _ => 600,
        });
    }
    let mut wanted = word.chars().peekable();
    let (mut skipped, mut last) = (0u32, None::<usize>);
    for (index, found) in title.chars().enumerate() {
        if wanted.peek() == Some(&found) {
            if let Some(last) = last {
                skipped =
                    skipped.saturating_add(u32::try_from(index - last - 1).unwrap_or(u32::MAX));
            }
            last = Some(index);
            wanted.next();
        }
    }
    wanted.peek().is_none().then(|| 400 - skipped.min(300))
}

fn parse(output: &Value, enabled: Option<bool>) -> HostThreadSearch {
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let hits = output["threads"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|thread| {
            let first = thread["snippets"].get(0);
            Some(HostThreadHit {
                thread_id: text(&thread["thread_id"])?,
                title: text(&thread["title"]),
                snippet_kind: first.and_then(|snippet| text(&snippet["kind"])),
                snippet: first.and_then(|snippet| text(&snippet["text"])),
                archived: thread["status"]["archived"].as_bool().unwrap_or(false),
                updated_at_ns: thread["updated_at_ns"].as_i64().unwrap_or_default(),
            })
        })
        .collect();
    let index = &output["index"];
    HostThreadSearch {
        hits,
        next_cursor: output["next_cursor"].as_str().map(str::to_owned),
        index: HostSearchIndex {
            enabled,
            unindexed: index["unindexed"].as_u64().unwrap_or_default(),
            backfill_in_progress: index["backfill_in_progress"].as_bool().unwrap_or(false),
        },
        title_scan_limited: false,
    }
}
