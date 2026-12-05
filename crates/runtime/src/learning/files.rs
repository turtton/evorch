//! Instruction files a learning job may propose paragraph edits to: the frozen snapshot of
//! them, the paragraph model an edit is stated in, and the rules that keep a malformed edit
//! from reaching a reviewer.
//!
//! Only a boundary or manual job carries a file snapshot. Whether an edit is *right* is the
//! independent reviewer's judgement (see [`reviewer_instructions`]); a person confirms what the
//! reviewer approved before the host writes anything. The agent never sees a path it could
//! write: it names a file by the handle `inspect_file_snapshot` returned and a paragraph by
//! its index, and the host turns that into byte ranges of the exact bytes it read.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use storage::file_proposals::{
    FileEditRange, FileKind, FileProposalDraft, FileScope, FileTarget, MAX_EDIT_TEXT_BYTES,
    apply_edits, content_hash,
};

use super::operations::history_line;
use crate::rules::ProjectTrust;
use crate::skill::{SkillScope, SkillSource};
use crate::{AgentRuntime, RunConfig, RunId};

pub(crate) const FILE_REF_PREFIX: &str = "file:";
const MAX_FILES: usize = 12;
const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_TOTAL_BYTES: usize = 192 * 1024;
const MAX_PARAGRAPH_VIEW: usize = 6 * 1024;
const MAX_FILE_PAGE: usize = 4;
const MAX_EDITS_PER_FILE: usize = 16;

/// The files a job may propose edits to, frozen when the job is admitted.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct FileScopeSnapshot {
    /// A manual review has no conversation: it may only compare the files with each other and
    /// with the lessons.
    pub manual: bool,
    pub files: Vec<SnapshotFile>,
    /// Files that were not offered, with the reason, so the extractor never reasons from a
    /// file it could not read whole.
    pub skipped: Vec<SkippedFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SkippedFile {
    pub label: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SnapshotFile {
    /// The short name of this file in the job, `f<index>`.
    pub handle: String,
    pub target: FileTarget,
    /// Digest of every byte read.
    pub digest: String,
    pub content: String,
    /// Where the editable text starts: after a skill's frontmatter, 0 for `AGENTS.md`.
    pub body_start: usize,
}

impl SnapshotFile {
    /// `file:f<index>@<first 12 hex of the digest>`: names the bytes read, so a verdict is
    /// bound to them. Meaningful only inside the job.
    pub(crate) fn reference(&self) -> String {
        format!("{FILE_REF_PREFIX}{}@{}", self.handle, &self.digest[..12])
    }

    /// What is stored: the same bytes named by the file instead of the job's handle.
    fn stored_reference(&self) -> String {
        format!(
            "{FILE_REF_PREFIX}{}/{}@{}",
            self.target.scope.as_str(),
            self.target.key,
            &self.digest[..12]
        )
    }

    pub(crate) fn paragraphs(&self) -> Vec<(usize, usize)> {
        paragraphs(&self.content, self.body_start)
    }
}

/// The paragraphs of `content[from..]` as byte ranges `[start, end)` that exclude the line
/// break after the last line. Paragraphs are separated by blank lines; blank lines inside a
/// fenced code block do not separate.
pub(crate) fn paragraphs(content: &str, from: usize) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    let mut open: Option<(usize, usize)> = None;
    let mut fenced = false;
    let mut offset = from;
    for line in content[from..].split_inclusive('\n') {
        let text = line.trim_end_matches(['\n', '\r']);
        let blank = text.trim().is_empty();
        if blank && !fenced {
            found.extend(open.take());
        } else {
            let end = offset + text.len();
            open = Some(open.map_or((offset, end), |(start, _)| (start, end)));
            let trimmed = text.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                fenced = !fenced;
            }
        }
        offset += line.len();
    }
    found.extend(open);
    found
}

/// One edit as an agent states it: the paragraphs `start..end` become `text`. `start == end`
/// inserts before paragraph `start` (`start == count` appends); an empty `text` deletes. A
/// merge is a replacement of several paragraphs by one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParagraphEdit {
    pub start: usize,
    pub end: usize,
    #[serde(default)]
    pub text: String,
}

/// What a candidate that changes a file carries once the host turned it into byte ranges.
pub(crate) struct ValidatedFile {
    pub draft: FileProposalDraft,
    pub scope: FileScope,
}

/// The byte ranges of `edits` against `file`, or why they cannot be applied.
fn byte_ranges(file: &SnapshotFile, edits: &[ParagraphEdit]) -> Result<Vec<FileEditRange>, String> {
    if edits.is_empty() || edits.len() > MAX_EDITS_PER_FILE {
        return Err(format!("a file edit has 1..={MAX_EDITS_PER_FILE} edits"));
    }
    let paragraphs = file.paragraphs();
    let count = paragraphs.len();
    let content = &file.content;
    let mut ranges = Vec::new();
    let mut previous: Option<&ParagraphEdit> = None;
    for edit in edits {
        if edit.start > edit.end || edit.end > count {
            return Err(format!(
                "paragraphs {}..{} are outside the file's {count} paragraphs",
                edit.start, edit.end
            ));
        }
        if previous.is_some_and(|before| edit.start < before.end || edit.start == before.start) {
            return Err("edits must be in order and name different paragraphs".into());
        }
        previous = Some(edit);
        if edit.text.len() > MAX_EDIT_TEXT_BYTES {
            return Err(format!("text is at most {MAX_EDIT_TEXT_BYTES} bytes"));
        }
        if let Some((line, text)) = history_line(&edit.text) {
            return Err(format!(
                "line {line} (\"{text}\") records what was removed instead of what holds now; write only the current guidance and put the explanation in reason"
            ));
        }
        if paragraphs[edit.start..edit.end]
            .iter()
            .any(|(start, end)| end - start > MAX_PARAGRAPH_VIEW)
        {
            return Err("a paragraph over 6 KiB was not shown whole and cannot be edited".into());
        }
        let text = edit.text.trim_matches(['\n', '\r']);
        let (start, end, replacement) = if edit.start == edit.end {
            if text.trim().is_empty() {
                return Err("an insertion needs text".into());
            }
            match paragraphs.get(edit.start) {
                Some((start, _)) => (*start, *start, format!("{text}\n\n")),
                None => match paragraphs.last() {
                    Some((_, end)) => (*end, *end, format!("\n\n{text}")),
                    None => {
                        let lead = if content.is_empty() || content.ends_with('\n') {
                            ""
                        } else {
                            "\n"
                        };
                        (content.len(), content.len(), format!("{lead}{text}\n"))
                    }
                },
            }
        } else if text.trim().is_empty() {
            let (first, last) = (edit.start, edit.end);
            if last < count {
                (paragraphs[first].0, paragraphs[last].0, String::new())
            } else if first > 0 {
                (
                    paragraphs[first - 1].1,
                    paragraphs[last - 1].1,
                    String::new(),
                )
            } else {
                (paragraphs[0].0, paragraphs[count - 1].1, String::new())
            }
        } else {
            (
                paragraphs[edit.start].0,
                paragraphs[edit.end - 1].1,
                text.to_owned(),
            )
        };
        let original = content
            .get(start..end)
            .ok_or("paragraph range is not on a character boundary")?
            .to_owned();
        if original == replacement {
            return Err("an edit must change something".into());
        }
        ranges.push(FileEditRange {
            start,
            end,
            original,
            text: replacement,
        });
    }
    Ok(ranges)
}

/// Whether `text` still tells a reader something to do: content outside Markdown or raw HTML
/// headings, comments, rules or fence markers that has a letter or digit. The blocks are read as
/// Markdown reads them, so a line over `=====` and a `# Notes` line are two headings whatever
/// lies between them.
fn has_guidance(text: &str) -> bool {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let has_text = |text: &str| text.chars().any(char::is_alphanumeric);
    let mut heading = 0usize;
    let mut html: Option<String> = None;
    for event in Parser::new(text) {
        match event {
            Event::Start(Tag::Heading { .. }) => heading += 1,
            Event::End(TagEnd::Heading(_)) => heading = heading.saturating_sub(1),
            Event::Start(Tag::HtmlBlock) => html = Some(String::new()),
            Event::End(TagEnd::HtmlBlock) => {
                if html
                    .take()
                    .is_some_and(|block| has_text(&without_markup(&block)))
                {
                    return true;
                }
            }
            Event::Html(block) => {
                if let Some(collected) = &mut html {
                    collected.push_str(&block);
                }
            }
            Event::Text(content) | Event::Code(content) if heading == 0 && has_text(&content) => {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// `html` without its comments and tags.
fn without_markup(html: &str) -> String {
    let mut kept = String::new();
    let mut rest = html;
    let mut heading_depth = 0usize;
    while let Some(open) = rest.find('<') {
        if heading_depth == 0 {
            kept.push_str(&rest[..open]);
        }
        let tail = &rest[open..];
        let close = if tail.starts_with("<!--") { "-->" } else { ">" };
        let Some(end) = tail.find(close) else {
            rest = "";
            break;
        };
        if close == ">" {
            let tag = tail[1..end].trim();
            if let Some(closing) = html_heading_tag(tag) {
                if closing {
                    heading_depth = heading_depth.saturating_sub(1);
                } else if !tag.ends_with('/') {
                    heading_depth += 1;
                }
            }
        }
        rest = &tail[end + close.len()..];
    }
    if heading_depth == 0 {
        kept.push_str(rest);
    }
    kept
}

fn html_heading_tag(tag: &str) -> Option<bool> {
    let (closing, name) = tag
        .strip_prefix('/')
        .map_or((false, tag), |name| (true, name.trim_start()));
    let mut chars = name.chars();
    let h = chars.next()?;
    let level = chars.next()?;
    if !h.eq_ignore_ascii_case(&'h') || !matches!(level, '1'..='6') {
        return None;
    }
    if chars
        .next()
        .is_some_and(|c| !c.is_ascii_whitespace() && c != '/')
    {
        return None;
    }
    Some(closing)
}

/// Turns the edits of a `file_edit` candidate into the draft a proposal stores.
pub(crate) fn validate_edit(
    file: &SnapshotFile,
    edits: &[ParagraphEdit],
    evidence: Vec<String>,
) -> Result<ValidatedFile, String> {
    let ranges = byte_ranges(file, edits)?;
    let after = apply_edits(&file.content, &ranges).ok_or("edits do not fit the file")?;
    if after == file.content {
        return Err("the edits leave the file unchanged".into());
    }
    if file.target.kind == FileKind::Skill && !after.starts_with(&file.content[..file.body_start]) {
        return Err("a skill's frontmatter cannot change".into());
    }
    if !has_guidance(&after[file.body_start..]) {
        return Err(
            "the edits would leave no guidance in the file; removing a whole file is not an edit, so submit an advisory naming why the whole file looks unneeded".into(),
        );
    }
    Ok(ValidatedFile {
        draft: FileProposalDraft {
            target: file.target.clone(),
            base_hash: file.digest.clone(),
            after_hash: Some(content_hash(after.as_bytes())),
            edits: ranges,
            evidence,
        },
        scope: file.target.scope,
    })
}

/// The draft of an observation: it names the file and the bytes it was made from, nothing else.
pub(crate) fn validate_advisory(file: &SnapshotFile, evidence: Vec<String>) -> ValidatedFile {
    ValidatedFile {
        draft: FileProposalDraft {
            target: file.target.clone(),
            base_hash: file.digest.clone(),
            after_hash: None,
            edits: Vec::new(),
            evidence,
        },
        scope: file.target.scope,
    }
}

impl FileScopeSnapshot {
    pub(crate) fn file(&self, handle: &str) -> Option<&SnapshotFile> {
        self.files.iter().find(|file| file.handle == handle)
    }

    /// The reference to store for a job-local `file:` reference, `None` when this snapshot
    /// never returned it.
    pub(crate) fn stored_ref(&self, reference: &str) -> Option<String> {
        self.files
            .iter()
            .find(|file| file.reference() == reference)
            .map(SnapshotFile::stored_reference)
    }
}

/// What a person (or an automatic pass) asks to be looked at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileSelection {
    pub project_instructions: bool,
    pub project_skills: bool,
    /// User-scope files by `(scope, key)`; only a person's explicit choice puts one here.
    pub user_files: Vec<(FileScope, String)>,
}

impl FileSelection {
    /// What an automatic pass reviews: this project's own instruction files and skills.
    pub fn automatic() -> Self {
        Self {
            project_instructions: true,
            project_skills: true,
            user_files: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        !self.project_instructions && !self.project_skills && self.user_files.is_empty()
    }

    fn admits(&self, target: &FileTarget) -> bool {
        match (target.scope, target.kind) {
            (FileScope::Project, FileKind::AgentsMd) => self.project_instructions,
            (FileScope::Project, FileKind::Skill) => self.project_skills,
            (FileScope::User, _) => self
                .user_files
                .iter()
                .any(|(scope, key)| *scope == FileScope::User && key == &target.key),
        }
    }
}

/// A file a review could look at, with the path it was resolved to.
#[derive(Debug, Clone)]
pub struct ReviewTarget {
    pub target: FileTarget,
    pub path: PathBuf,
    /// The directory every write to this file is reached from: the canonical root for a
    /// project file, the file's own directory for a user file.
    pub anchor: PathBuf,
}

impl AgentRuntime {
    /// Every file `root`'s project could have reviewed, resolved as a run of the project
    /// would see it. The project's files are the canonical root's own: a copy under a run's
    /// sandbox or worktree is never a target, however a skill is found there.
    pub fn review_targets(&self, root: &Path) -> Vec<ReviewTarget> {
        let Ok(canonical_root) = root.canonicalize() else {
            return Vec::new();
        };
        let declared = self.shared.declared_trust(&canonical_root);
        let trusted = ProjectTrust::admits_repo_skills(declared);
        let mut found = Vec::new();
        if trusted {
            push_regular(
                &mut found,
                &canonical_root,
                canonical_root.join("AGENTS.md"),
                FileScope::Project,
                FileKind::AgentsMd,
                "AGENTS.md".into(),
                "AGENTS.md".into(),
            );
        }
        if let Some(source) = self.shared.skill_source.get() {
            let registry = source.registry_for(Some(&canonical_root), trusted);
            for entry in registry.entries() {
                let SkillSource::Filesystem { dir } = &entry.source else {
                    continue;
                };
                let scope = match entry.scope {
                    SkillScope::Repo | SkillScope::RepoAgents => FileScope::Project,
                    SkillScope::User | SkillScope::UserAgents => FileScope::User,
                    SkillScope::Builtin => continue,
                };
                push_regular(
                    &mut found,
                    &canonical_root,
                    dir.join("SKILL.md"),
                    scope,
                    FileKind::Skill,
                    format!("skill:{}", entry.name),
                    format!("skill {}", entry.name),
                );
            }
        }
        if let Some(path) = self
            .shared
            .rules()
            .and_then(|rules| rules.user_agents_md.clone())
        {
            push_regular(
                &mut found,
                &canonical_root,
                path,
                FileScope::User,
                FileKind::AgentsMd,
                "AGENTS.md".into(),
                "user AGENTS.md".into(),
            );
        }
        found
    }

    /// The files of a job, frozen now. `None` when there is nothing to offer. An automatic
    /// pass (`manual == false`) leaves out the files that have an open proposal and the ones
    /// a person closed while their bytes are still the ones that proposal was made from; a
    /// manual one does not.
    pub(crate) fn capture_file_scope(
        &self,
        root: &Path,
        project: &str,
        selection: &FileSelection,
        manual: bool,
    ) -> Option<FileScopeSnapshot> {
        if selection.is_empty() {
            return None;
        }
        let holds = if manual {
            Vec::new()
        } else {
            match self.with_storage_reader(|db| db.file_target_holds(project)) {
                Ok(Some(holds)) => holds,
                Ok(None) => Vec::new(),
                Err(error) => {
                    tracing::warn!(%error, "file proposals unreadable; no file is reviewed");
                    return None;
                }
            }
        };
        let mut scope = FileScopeSnapshot {
            manual,
            ..FileScopeSnapshot::default()
        };
        let mut total = 0;
        for candidate in self.review_targets(root) {
            if !selection.admits(&candidate.target) {
                continue;
            }
            let label = candidate.target.label.clone();
            let skip = |scope: &mut FileScopeSnapshot, reason: &str| {
                scope.skipped.push(SkippedFile {
                    label: label.clone(),
                    reason: reason.into(),
                });
            };
            let bytes = match std::fs::read(&candidate.path) {
                Ok(bytes) => bytes,
                Err(_) => {
                    skip(&mut scope, "unreadable");
                    continue;
                }
            };
            if bytes.len() > MAX_FILE_BYTES {
                skip(&mut scope, "larger than 64 KiB");
                continue;
            }
            let Ok(content) = String::from_utf8(bytes) else {
                skip(&mut scope, "not UTF-8");
                continue;
            };
            if secret_guard::SecretRedactor::from_env()
                .detect(&content)
                .is_some()
            {
                skip(&mut scope, "contains a credential-like string");
                continue;
            }
            let digest = content_hash(content.as_bytes());
            let held = holds.iter().any(|hold| {
                hold.scope == candidate.target.scope
                    && hold.target_key == candidate.target.key
                    && (hold.state != storage::file_proposals::FileProposalState::Dismissed
                        || hold.base_hash == digest)
            });
            if held {
                continue;
            }
            let body_start = match candidate.target.kind {
                FileKind::AgentsMd => 0,
                FileKind::Skill => match crate::skill::split_frontmatter(&content) {
                    Ok((_, body)) => content.len() - body.len(),
                    Err(_) => {
                        skip(&mut scope, "frontmatter is not readable");
                        continue;
                    }
                },
            };
            if scope.files.len() >= MAX_FILES || total + content.len() > MAX_TOTAL_BYTES {
                skip(&mut scope, "over the job's file budget");
                continue;
            }
            total += content.len();
            scope.files.push(SnapshotFile {
                handle: format!("f{}", scope.files.len()),
                target: candidate.target,
                digest,
                content,
                body_start,
            });
        }
        (!scope.files.is_empty() || !scope.skipped.is_empty()).then_some(scope)
    }

    pub(crate) fn inspect_file_snapshot(
        &self,
        caller: RunId,
        config: &RunConfig,
        args: InspectFilesArgs,
    ) -> Result<Value, String> {
        let snapshot = self.learning_snapshot(caller, config)?;
        let scope = snapshot
            .files
            .as_ref()
            .ok_or("this learning job has no file snapshot")?;
        let Some(handle) = &args.file else {
            let output = json!({
                "files": scope.files.iter().map(|file| json!({
                    "file": file.handle, "reference": file.reference(),
                    "scope": file.target.scope, "kind": file.target.kind,
                    "label": file.target.label, "bytes": file.content.len(),
                    "paragraphs": file.paragraphs().len(),
                })).collect::<Vec<_>>(),
                "skipped": scope.skipped, "manual": scope.manual,
            });
            super::bound_output(&output)?;
            return Ok(output);
        };
        let file = scope
            .file(handle)
            .ok_or_else(|| format!("{handle} is not a file of this job"))?;
        if !(1..=MAX_FILE_PAGE).contains(&args.limit) {
            return Err("limit must be between 1 and 4".into());
        }
        let paragraphs = file.paragraphs();
        if args.offset > paragraphs.len() {
            return Err("offset exceeds paragraph count".into());
        }
        let page: Vec<_> = paragraphs
            .iter()
            .enumerate()
            .skip(args.offset)
            .take(args.limit)
            .collect();
        let next = args.offset + page.len();
        let output = json!({
            "file": file.handle, "reference": file.reference(), "label": file.target.label,
            "paragraphs": page.iter().map(|(index, (start, end))| {
                let text = &file.content[*start..*end];
                let shown = &text[..super::floor_boundary(text, MAX_PARAGRAPH_VIEW)];
                json!({"index": index, "text": shown, "truncated": shown.len() < text.len()})
            }).collect::<Vec<_>>(),
            "next_offset": (next < paragraphs.len()).then_some(next),
            "total": paragraphs.len(),
        });
        super::bound_output(&output)?;
        self.record_file_pages(caller, config, file, args.offset..next, paragraphs.len())?;
        Ok(output)
    }
}

fn push_regular(
    found: &mut Vec<ReviewTarget>,
    canonical_root: &Path,
    path: PathBuf,
    scope: FileScope,
    kind: FileKind,
    key: String,
    label: String,
) {
    let Ok(metadata) = std::fs::symlink_metadata(&path) else {
        return;
    };
    if !metadata.file_type().is_file() {
        return;
    }
    let Ok(canonical) = path.canonicalize() else {
        return;
    };
    // A project's file is the canonical root's own, reached without a link anywhere on the way.
    if scope == FileScope::Project && (canonical != path || !canonical.starts_with(canonical_root))
    {
        return;
    }
    let Some(text) = canonical.to_str() else {
        return;
    };
    found.push(ReviewTarget {
        target: FileTarget {
            scope,
            kind,
            key,
            label,
            path: text.to_owned(),
        },
        anchor: if scope == FileScope::Project {
            canonical_root.to_path_buf()
        } else {
            canonical
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default()
        },
        path: canonical,
    });
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InspectFilesArgs {
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_file_limit")]
    pub limit: usize,
}

fn default_file_limit() -> usize {
    2
}

/// Which paragraphs of each file a run has read, so a file counts as inspected only once all
/// of it was seen.
#[derive(Default)]
pub(crate) struct FilePages {
    read: std::collections::BTreeMap<String, BTreeSet<usize>>,
}

impl FilePages {
    /// Records `pages` of `file`; `true` once every paragraph of the file has been read.
    pub(crate) fn record(
        &mut self,
        file: &str,
        pages: std::ops::Range<usize>,
        total: usize,
    ) -> bool {
        let read = self.read.entry(file.to_owned()).or_default();
        read.extend(pages);
        read.len() >= total
    }
}

/// What the extractor of a job that has files is told, after the common instruction.
pub(crate) fn extractor_instructions(scope: &FileScopeSnapshot) -> String {
    let source = if scope.manual {
        "There is no conversation to cite: compare the files with each other and with the lessons, and cite only what inspect_file_snapshot and inspect_lesson_snapshot returned."
    } else {
        "You may also propose changes to the instruction files listed by inspect_file_snapshot when this conversation's evidence shows a paragraph is wrong, duplicated or contradicted."
    };
    format!(
        "{source} Read a whole file page by page with inspect_file_snapshot (file, offset, limit); its `reference` must appear in evidence_refs of every candidate about it. Submit stack_lesson_candidate with operation file_edit (target is the file handle; edits is a list of {{start, end, text}} where paragraphs start..end become text: start == end inserts before paragraph start, an empty text deletes, one text over several paragraphs merges them) or advisory (target and reason only: an observation about a file that no paragraph edit can express, such as a whole skill that looks unnecessary). Never retype a paragraph you keep. The text of an edit states only what a reader should do now: do not write lines that record what was removed or replaced, put why in reason. Keep every condition, exception, approver and safety rule of the paragraphs you change. One candidate per file. When the evidence does not clearly support a change, submit nothing."
    )
}

/// The criteria of the independent reviewer of a job that has files.
pub(crate) fn reviewer_instructions(_scope: &FileScopeSnapshot) -> String {
    "Some candidates edit an instruction file by paragraph (file_edit) or observe one (advisory). For each, read the whole file with inspect_file_snapshot and cite its reference. Approve a file_edit only if you can show that no condition, exception, approver or safety rule of the changed paragraphs is lost, or that what is removed is provably duplicated or contradicted by text you read in the same file or in evidence. Reject an edit whose text contains a line recording what was removed or replaced ('removed: ...', 'was deleted'); that belongs in the reason. Reject an edit that removes nearly all of a file, even when each paragraph looks duplicated: that is an advisory, not an edit. Reject an advisory that is not supported by what the file says. Reject any change to a file outside the job's list. A user-scope file reaches every project: approve a change to one only when you can state in cross_project_basis why it holds in all of them.".into()
}

#[cfg(test)]
mod tests;
