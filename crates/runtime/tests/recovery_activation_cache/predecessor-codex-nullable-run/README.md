# A Codex run saved by the build before the strict-compatible schemas

## Origin

- Producer: **8b5ddf5f3301c3c6adeb7226576b675a48cfa5d9** (`origin/main`, the commit this change branched from), in a detached worktree that was removed afterwards. Neither this change nor any current code ran when the files were written.
- Scenario: the old build's own `recover_case(changed_settings=false, tools_case=true, different_build=true, changed_tool=false, Wire::Codex, SchemaCase::None)` of `recovery_activation_cache/mod.rs`: a Worker run on the Codex wire reads through the scripted `read` tool (a tool call and its ToolResult `result-0`), answers, and a planned restart is quiesced, fenced, captured and committed (`persist_restart_capture_expected`, then `persist_restart_tool_snapshots` — the production permissions fingerprint — and `commit_restart_capture`) and `Arm`ed. The capture stops there, before adoption.
- `activation.sqlite`: `VACUUM INTO` of the live database at that point (a consistent copy; `activation.db` of the scenario). Its restart id is `routed-wire`, its metadata names a successor build different from the running one (`different-fixture-build`). Rows read by the test: `resume_intents.payload` (→ `provider_input`), `restart_run_tools.old_snapshot_json`, the restart transaction.
- `requests.json`: the two HTTP bodies the old build sent to the mock Codex endpoint during the scenario (`h.mock.recorded_requests()` filtered to the wire path, in order: the tool call request and the final-answer request). They are the independent record of what the previous build sent.
- Nothing was edited, re-serialised or re-identified afterwards. No credentials are involved (a scripted mock model and a mock endpoint).

## Capture patch

The only change to the old build was this test-only patch to `crates/runtime/tests/recovery_activation_cache/mod.rs` (it adds a `rusqlite`-based dump after `Arm`, uses the plural, production-fingerprint snapshot capture, and an `#[ignore]`d entry test); run with
`OLD_FIXTURE_OUT=<dir> cargo test -p runtime --features recovery-test-support --test cache_preservation_e2e dump_old_codex_record -- --ignored`.

```diff
diff --git a/crates/runtime/tests/recovery_activation_cache/mod.rs b/crates/runtime/tests/recovery_activation_cache/mod.rs
index dd7e25ae..c8833ccb 100644
--- a/crates/runtime/tests/recovery_activation_cache/mod.rs
+++ b/crates/runtime/tests/recovery_activation_cache/mod.rs
@@ -645,6 +645,9 @@ async fn recover_case(
             .iter()
             .map(|t| t.name.clone())
             .collect();
+        if std::env::var_os("OLD_FIXTURE_OUT").is_some() {
+            metadata.old_builtin_tool_names = old.restart_builtin_tool_names();
+        }
         if different_build {
             metadata.planned_target_mut().unwrap().successor_build =
                 "different-fixture-build".into();
@@ -661,7 +664,10 @@ async fn recover_case(
     let mut session = sealed.begin_capture(&old, &tx, recipes).unwrap();
     old.persist_restart_capture_expected(&mut session).unwrap();
     if tools_case {
-        old.persist_restart_tool_snapshot(
+        if std::env::var_os("OLD_FIXTURE_OUT").is_some() {
+            old.persist_restart_tool_snapshots(&mut session).unwrap();
+        } else {
+            old.persist_restart_tool_snapshot(
             &mut session,
             run,
             &old_input.request.tools,
@@ -669,6 +675,7 @@ async fn recover_case(
         )
         .unwrap();
     }
+    }
     let committed = old.commit_restart_capture(&mut session).unwrap();
     if apply_patch_description {
         let member = committed
@@ -744,6 +751,20 @@ async fn recover_case(
         }
     );
     let after_index = before.len();
+    if let Ok(out) = std::env::var("OLD_FIXTURE_OUT") {
+        let out = std::path::PathBuf::from(out);
+        std::fs::create_dir_all(&out).unwrap();
+        let src = rusqlite::Connection::open(&config.db_path).unwrap();
+        src.execute("VACUUM INTO ?1", [out.join("activation.sqlite").to_str().unwrap()]).unwrap();
+        let bodies: Vec<_> = before.iter().map(|r| r.body.clone()).collect();
+        std::fs::write(out.join("requests.json"), serde_json::to_vec_pretty(&bodies).unwrap()).unwrap();
+        std::fs::write(
+            out.join("context.txt"),
+            format!("run={run}\ndir={}\nattachment={}\ndb={}\n", h._directory.path().display(), attachment.path.display(), config.db_path.display()),
+        )
+        .unwrap();
+        return;
+    }
     let original = before.last().unwrap().body.clone();
     for models in current.model_tool_descriptions.values_mut() {
         for tools in models.values_mut() {
@@ -1546,3 +1567,9 @@ pub(super) fn assert_system_kept(requests: &[Value]) {
         );
     }
 }
+
+#[tokio::test]
+#[ignore]
+async fn dump_old_codex_record() {
+    recover_case(false, true, true, false, Wire::Codex, SchemaCase::None).await;
+}
```

## Reading it

`codex_nullable_record.rs` copies `activation.sqlite` to a fresh path, opens it, and reads the saved rows before any current code touches the run. A fresh runtime then adopts the armed restart, restores the run, prepares the planned tool evidence the way startup does, and activates it; the follow-up requests are the boundary request and the one after it.

The saved Responses scope names the endpoint of the old mock (a dynamic port), which the test's mock cannot reproduce, so the classifier reports `ResponsesScopeChanged` for the boundary request. The test asserts exactly that, not `Expected`.
