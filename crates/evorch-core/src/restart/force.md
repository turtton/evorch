Amended 2027-01-02 (todo 43 BI-6): the planned preparation and its forced interruption are removed from the code; this note is historical.

# Runtime safe points and explicit restart interruption (Linux)

The default is to wait for a natural safe point. At the preparation deadline,
reopen the old core, resume producers and retain the bounded blocker diagnostic.
Do not interrupt or retry the in-flight operation. The internal explicit policy
can instead request a single extra 30 seconds, measured from the natural deadline.
This does not override an approval, authorization check, unsupported recipe, or
storage fault. The public shell-specific interrupt operation is unchanged.

Only calls proven not to have been dispatched receive a lifecycle interruption
result, under their original call ID. The force request does not queue a stop
for a running task, so it cannot stop one after expiry/cancel or mislabel an
already completed tool. It does not automatically replay the skipped work.

Already dispatched tools are not force targets: direct pipe and PTY shells
(including bwrap PID namespaces), tool-managed subprocesses, MCP, run_js and
blocking work must finish at their original boundary. The shell owner can
confirm root reap and process-group signal submission, not all descendant
reap. Full descendant containment/observation is tracked in #916. The normal
shell result and the identity-bound terminal notification for an already
answered background call keep their existing owner. Provider streaming,
compaction, model switch preparation and mixed delegate batches that cannot be
parked also wait at their existing boundaries.

Expiry reopens the old core without undoing any completed results. The planned
finalization that captured the sealed run, and its post-capture failed-closed
branch, were removed (todo 43 B-expiry).
Checkpoint and capture still use the existing acknowledged storage/Barrier path.
A non-dispatch receipt is tied to the complete tool batch in the snapshot; the
result text alone is not proof. An already dispatched interruption without
whole-tree teardown proof remains subject to the normal recovery guard. Planned restart targets must support snapshot
format 3. RESTART_FORMAT_VERSION is unchanged; cold starts do not gain any
adoption authority. To update from an incompatible build, finish or explicitly
save work first, stop the old core, and then start the new build normally.

Restart interruption does not create a cache boundary. The response and tools
already sent to the provider remain unchanged. Only new definitive results are
appended. The existing explicit compaction and model-switch boundaries retain
sole ownership of any history replacement.
