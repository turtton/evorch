# Runtime safe points and explicit restart interruption (Linux)

The default is to wait for a natural safe point. At the preparation deadline,
reopen the old core, resume producers and retain the bounded blocker diagnostic.
Do not interrupt or retry the in-flight operation. The internal explicit policy
can instead request a single extra 30 seconds, measured from the natural deadline.
This does not override an approval, authorization check, unsupported recipe, or
storage fault. The public shell-specific interrupt operation is unchanged.

Only a top-level shell job owned by the active run incarnation can be interrupted.
Other dispatched tools (including MCP, composite tools such as run_js, blocking
tasks, and tool-managed subprocesses), provider streaming, compaction, and model
switch preparation must finish at their normal boundary. Some mixed wait batches
may also be blocked until the original observation resolves. The runtime never
asks the model to reissue an interrupted or skipped call. It appends one error
under the original call ID, distinguishing a joined shell interruption from a
call not dispatched. A confirmed process-group signal, root reap and output
reader/task joins are local lifecycle evidence, not proof of no external effects.
Already answered background shell calls retain their original result; their
terminal observation is appended with the original call and job identities.

The deadline and capture race under the existing coordinator latch. Expiry
before capture reopens the old core without undoing any completed results;
after capture it prohibits exec and the existing finalizer owns invalidation.
Checkpoint and capture still use the existing acknowledged storage/Barrier path.
The new lifecycle receipt is tied to the whole tool batch in the snapshot; the
result text alone is not proof. Planned restart targets must support snapshot
format 3. RESTART_FORMAT_VERSION is unchanged; cold starts do not gain any
adoption authority. To update from an incompatible build, finish or explicitly
save work first, stop the old core, and then start the new build normally.

Restart interruption does not create a cache boundary. The response and tools
already sent to the provider remain unchanged. Only new definitive results are
appended. The existing explicit compaction and model-switch boundaries retain
sole ownership of any history replacement.
