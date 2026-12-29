# Learning from completed goals and conversation boundaries

Learning is admitted when a goal reaches `Complete` after self-check or independent
review, when a root finishes successfully in `Done`, after a lane's `Closed` state
is committed, or after an interactive root has waited for input with no busy
descendants for 10 minutes. The idle trigger fires once per idle period; an ordinary
turn completion does not start learning immediately.

## Evidence window

Goal learning reads its root and related roots; Done and Boundary learning read one
root and its descendants in a SQLite snapshot. When the lineage fits within 128 runs
and 16 MiB, the full window is available. If it exceeds either limit, runs are
selected by metadata and up to 64 messages are allocated to each selected run first,
newest messages first; remaining space can extend the window toward older messages.
The snapshot reports omitted runs and messages.

The extractor and independent Reviewer share an immutable, redacted snapshot with
stable source references (`run@revision-time:message:block`). The extractor must
successfully inspect the source; an inspected source with no candidates is valid.
Only runtime-issued internal learning runs have this evidence authority. Learning
does not modify the source conversation.

## Boundary progress and admission

A Boundary compares the root's recorded progress with current per-run message hashes
and ordinals, and offers only new or changed messages. When a root has no usable
recorded progress, its first Boundary can include the existing history, subject to
the evidence-window limits; admission requires an available slot in the shared daily
quota.

Boundary admissions use the shared daily learning quota but claim no root, so they
do not take a root claim that blocks Goal or Done. A Done claim makes the root
ineligible for later Boundary learning. The quota is shared by Goal, Done, and
Boundary admissions, so Boundary learning can use it up first.

Admission atomically records the job, its evidence, and progress. Goal and Done
claims remain durable; pending jobs can resume after core recovery. A Reviewer
approval automatically promotes the lesson. Automatic learning does not send
external issues.

## Enablement and diagnostics

Set `enabled = true`, `collect_lessons = true`, and `auto_on_boundaries = true`
under `[self_improvement]`, configure a learning route, and restart the core.
`auto_on_boundaries` defaults to `false`.

## Models

Lesson extraction and lesson review can each use their own route, set in
Settings > Agent roles > Self-improvement or in the config file:

```toml
[agents.worker.categories.lesson]      # extraction; unset: the worker's `quick` binding
models = [{ route = "cheap", reasoning_effort = "low" }]

[agents.reviewer.categories.lesson_review]  # review; unset: the reviewer binding
models = [{ route = "cheap" }]
```

Extraction uses only the first entry's first route candidate, with no fallback,
and reads it at startup, so restart the core after changing it. An extraction
route that does not exist disables learning.

Snapshot, admission, and pipeline failures emit `LearningPipelineFailed` without
changing the conversation result. Quota and duplicate skips are normal and silent.
