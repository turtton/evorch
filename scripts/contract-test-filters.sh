#!/usr/bin/env bash
# Keep the offline gates and the workspace remainder disjoint. nextest isolates
# each test process, including providers' process-global cache tests.
# cache_preservation_e2e includes approval_cache::approved_tool_preserves_next_provider_prefix
# (Chat Completions, Responses and Codex; approval is not a cache boundary).
# The entire cache_preservation_e2e binary also registers plan_cache,
# plan_boundary_cache and recovery_activation_cache::plan_schema (including
# planned catalog switch and non-handoff restart). Do not select just their
# names: the other scenarios in that binary remain cache contracts too.
# core_settings_cache is the baseline the integration PR S0 registered; PR 10 adds
# scenarios to it. nextest rejects a binary name that matches nothing, so the
# integration PR that precedes a feature PR registers its new cache binary (for
# PR 15: core_pr_cache, registered by I-14; for PR 17c: core_eval_cache, registered
# by the CLI core-client integration PR (which also registers core_cli_run_cache, the
# cache contract of `evorch run` as a core client); for PR 16a-2: core_renderer_cache,
# registered by integration-16a2; for the F4 product proof and the agent observation
# validation: f4_product_cache and agent_observation_cache, registered by I0) together
# with a placeholder test file. Those two are independent cache binaries: they are
# never merged into an existing one, and their I0 placeholders only check the sealed
# product artifact (crates/test-support/src/product_artifact.rs), they prove no cache
# behaviour. public_restart_cache (5a-R/CW) and cli_continuity_cache (5a-CN) are the
# independent cache binaries of the public restart management, registered by the 5a-I
# integration PR (a placeholder file each, with the normal-turn prefix scenario that
# the integration PR's own foundation can already assert); they are never merged into
# an existing binary and no leaf renames them.
# The public_restart_cache binary also registers the command-resolved product handoff.
# It also covers the archived Waiting root through consecutive execs and a subsequent turn.
# planned_exec_cache also covers Workspace unarchive of a categorized Worker
# with a pending child delivery, using the planned recovery fixture for that case.
# Its cache scenarios include explicit retained delivery, retired history and
# real exec with a still-undelivered child completion.
# The same binary covers the restored host follow-up cut: successor withdrawal,
# ordered delivery of the remaining inputs and reuse of the exact sent prefix.
# Q2 recovery_disposal is an independent registration-only runtime/core leaf target.
# Existing quiesce recovery_cache_tests and startup_recovery stay the input-derived
# wire-prefix proof until the leaf adds its own scenarios.
# core-client-e2e's update_restart is the cache contract of the window's Update (the core it
# replaces is stopped by the window and the product that starts adopts its seal; the wire,
# prefix, affinity and ToolResult checks are public_cold_cache's). It is its own binary.
# The embedded GUI's cache and I/O registrations (gui::artifact_pages_cache,
# pull_requests_cache, pull_request_phase2_gui_cache, harness_notice_recovery, the
# lane_delivery_host attention scenario, the evorch-gui bin tests and
# ownership_close_headless) were replaced before they were deleted: the cache
# contracts by core_renderer_cache and core-client-e2e's default_gui_cache,
# gui_pull_request_cache (pull request operations and notice through the window) and
# execution_teams_lanes' pending-attention test, the writer-drain contracts by recorder's
# storage_bridge and the host's flush test. gui::diagnostic_ledger (diagnostics surviving a
# storage replay with their run and thread, then shown by the embedded transcript) was replaced
# by recorder's storage_bridge scenario diagnostics_survive_storage_replay_with_run_and_thread_attribution;
# the transcript view it also drove went with the embedded GUI, and the core client shows
# diagnostics through gui's features::diagnostics tests. The gui group has no I/O contract
# left, so it lists io in allow_empty_suites.
# (No comments inside the filter itself: nextest does not parse them.)
# scripts/tests/test_check_central_files.sh checks that every binary named in
# CACHE_CONTRACT_FILTER has a test target.
# shellcheck disable=SC2034 # Consumed by scripts that source this file.
CACHE_CONTRACT_FILTER='
  package(=mock-openai)
  | (package(=providers) & (
      (kind(lib) & test(observe::cache))
      | (kind(lib) & test(wire::responses::))
      | (kind(lib) & test(responses_replay::))
      | binary(=responses_encrypted_replay)
      | (kind(lib) & test(provider::cursor::tests))
      | (kind(lib) & test(provider::claude::))
      | binary(=cache_prefix_contract)
      | binary(=cache_regression_contract)
      | binary(=codex_cache_regression)
      | binary(=codex_unauthorized_recovery)
      | binary(=codex_responses_lite)
      | binary(=claude_contract)
      | binary(=claude_transport)
      | binary(=claude_attempt_metadata)
      | binary(=claude_account_binding)
      | binary(=request_turn_context)
      | binary(=anthropic_signed_replay)
      | (binary(=anthropic_web_search) & test(search_isolated_from_chat_cache_and_claude_response_correlation))
      | (binary(=image_generation_contract) & test(ac4_image_generation_preserves_chat_cache_baseline))
      | (binary(=codex_web_search) & test(hosted_search_does_not_replace_the_chat_cache_baseline))
      | (binary(=openai_suite) & test(video_read::a_native_video_conversation_round_trips_and_keeps_its_prefix))))
  | (package(=eval) & binary(=structured_retry_cache))
  | (package(=providers) & binary(=claude_agent_sdk_profile))
  | (package(=providers) & binary(=claude_agent_sdk_stage2))
  | (package(=providers) & binary(=claude_agent_sdk_diagnostics))
  | (package(=providers) & kind(lib) & (test(provider::claude_agent_sdk::measure::) | test(provider::claude_agent_sdk::signals::) | test(provider::claude_agent_sdk::billing::)))
  | (package(=routing) & binary(=claude_identity))
  | (package(=runtime) & (
      binary(=cache_preservation_e2e)
      | (binary(=delegation) & test(=held_reports::restored_subagent_does_not_wait_for_its_presented_completion_again))
      | (kind(lib) & test(agent_loop::tools_waiting))
      | (kind(lib) & test(quiesce::recovery_cache_tests))
      | (kind(lib) & test(quiesce::recovery_06b_tests::prepared_adoption::models))
      | binary(=recovery_disposal)
      | binary(=claude_cache_e2e)
      | binary(=claude_agent_sdk_cache)
      | binary(=claude_agent_sdk_federation_cache)
      | binary(=claude_agent_sdk_boundary)
      | binary(=claude_agent_sdk_capacity)
      | binary(=claude_agent_sdk_restore)
      | binary(=claude_agent_sdk_restart)
      | binary(=claude_agent_sdk_summary)
      | binary(=claude_agent_sdk_unsent)
      | binary(=claude_agent_sdk_live_default)
      | binary(=claude_agent_sdk_mixed)
      | binary(=claude_agent_sdk_rejection)
      | binary(=claude_agent_sdk_auxiliary)
      | binary(=claude_agent_sdk_search)
      | binary(=claude_agent_sdk_btw)
      | binary(=mcp_cache_e2e)
      | binary(=claude_compaction_cache)
      | binary(=idle_compaction_cache)
      | binary(=request_turn_context)
      | binary(=benchmark_wire)
      | binary(=structured_escalation)
      | binary(=tool_output_history)
      | binary(=system_prompt_seam)
      | binary(=gpt6_orchestrator_cache)
      | binary(=compaction_triggers)
      | binary(=model_switch_cache)
      | binary(=builtin_git_skill)
      | binary(=skill_hot_reload_cache)
      | (binary(=provider_streaming) & test(explicit_worker_model_carries_two_chat_turns_without_routes))
      | binary(=thread_tools_cache)
      | binary(=pull_request_observer_cache)
      | binary(=pull_request_review_cache) | binary(=pull_request_auto_fix_cache)
      | binary(=harness_notice_delivery_cache)
      | binary(=discord_notice_cache)
      | binary(=discord_candidate_cache)
      | binary(=pull_request_e2e)))
  | (package(=workbench-host) & kind(lib) & (test(discord::host_cache_tests::) | test(areas::improvement::files::tests::cache::)))
  | (package(=evorch-core) & (binary(=core_cache) | binary(=core_scratch_cache) | binary(=planned_exec_cache) | binary(=core_mcp_cache) | binary(=core_workspace_cache) | binary(=startup_recovery) | binary(=core_settings_cache) | binary(=core_pr_cache) | binary(=core_federation_cache) | binary(=core_eval_cache) | binary(=core_cli_run_cache) | binary(=core_renderer_cache) | binary(=f4_product_cache) | binary(=agent_observation_cache) | binary(=public_restart_cache) | binary(=cli_continuity_cache) | binary(=recovery_disposal)))
  | (package(=evorch-core) & binary(=public_retained_restart_cache))
  | (package(=workbench-host) & kind(lib) & test(setup_conversation_routes_without_writing_until_approved))
  | (package(=tools) & binary(=bounded_output))
  | (package(=core-client-e2e) & (binary(=default_gui_cache) | binary(=gui_pull_request_cache) | binary(=update_restart)
      | (binary(=execution_teams_lanes) & test(pending_lane_attention_read_and_shown))))
'
IO_CONTRACT_FILTER='
  (package(=storage) & (binary(=lane_delivery) | binary(=conversation_plan) | binary(=pull_request_auto_fix) | binary(=io_contracts) | binary(=retention_io_contracts) | binary(=archive_index_io_contracts) | binary(=content_blob_io_contracts) | binary(=run_messages_io_contracts) | binary(=event_body_io_contracts) | (kind(lib) & (test(maintenance::convert_bodies::tests::one_run_writes_a_log) | test(maintenance::convert_bodies::tests::one_map_writes_a_log)))))
  | package(=core-instance)
  | (package(=evorch-core) & (binary(=ownerless_stop) | binary(=ownerless_exclusion) | binary(=abandoned_ownership)))
  | (package(=runtime) & kind(lib) & (test(scratch::) | test(lanes::tests::)))
  | (package(=workbench-host) & kind(lib) & test(bootstrap::retention::tests::))
  | (package(=runtime) & kind(lib) & test(conversation_plan::tests))
  | (package(=workbench-host) & (binary(=conversation_plan_reads) | (kind(lib) & test(areas::execution::plan::tests))))
  | (package(=runtime) & kind(lib) & test(lane_delivery::tests::harness::))
  | (package(=runtime) & binary(=pull_request_log_source_io))
  | (package(=recorder) & binary(=storage_bridge))
  | (package(=workbench-host) & kind(lib) & test(bootstrap::tests::core_catalog_prices_usage_and_diagnostics_are_flushed_once))
'

# Explicit D-3a2-A registration in the existing remaining inventory (not cache
# or I/O). The runtime inventory has bootstrap-test-support and I0's sealed
# product artifact. A removed target/feature or an accidental reclassification
# must fail the existing inventory step, without adding another test run.
check_planned_shutdown_watchdog_inventory() {
  local inventory=$1 binary
  for binary in evorch-core evorch-core::planned_shutdown_watchdog evorch-core::planned_shutdown_watchdog_composition; do
    if ! awk -F '\t' -v binary="$binary" '
      $1 == "evorch-core" && $2 == binary && $4 == "false" &&
      (binary != "evorch-core" || index($3, "restart::shutdown_watchdog_tests::") == 1) { found = 1 }
      END { exit !found }
    ' "$inventory/remaining.tsv"; then
      echo "missing non-ignored planned shutdown watchdog tests in remaining: $binary" >&2
      return 1
    fi
  done
  if ! awk -F '\t' '
    $1 == "evorch-core" &&
    ($2 == "evorch-core::planned_shutdown_watchdog" ||
     $2 == "evorch-core::planned_shutdown_watchdog_composition" ||
     ($2 == "evorch-core" && index($3, "restart::shutdown_watchdog_tests::") == 1)) { found = 1 }
    END { exit found }
  ' "$inventory/cache.tsv" "$inventory/io.tsv"; then
    echo 'planned shutdown watchdog tests must not enter cache or I/O suites' >&2
    return 1
  fi
}

# 5a-I's real-UDS authority/fast-lane contract stays in the runtime group's
# remaining suite (not cache, not I/O). Package/features are ci-test-groups owned.
check_public_restart_contracts_inventory() {
  local inventory=$1
  if ! awk -F '	' '$1 == "evorch-core" && $2 == "evorch-core::public_restart_contracts" && $4 == "false" { n++ } END { exit n < 8 }' "$inventory/remaining.tsv"; then
    echo 'missing public restart contracts in remaining (at least eight non-ignored tests required)' >&2
    return 1
  fi
  if ! awk -F '	' '$1 == "evorch-core" && $2 == "evorch-core::public_restart_contracts" { found = 1 } END { exit found }' "$inventory/cache.tsv" "$inventory/io.tsv"; then
    echo 'public restart authority contracts must not enter cache or I/O suites' >&2
    return 1
  fi
}
