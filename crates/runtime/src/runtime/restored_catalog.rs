//! The tool catalog a Claude Agent SDK session was last sent, kept next to the session's record
//! (#1907), and what a run restored without an activation proves from it.
//!
//! A run that is restored by a plain continuation (no planned handoff and no cold seal consumed
//! for it) has no transaction evidence for the build it was last served by. The live session that
//! sent its last request records a body here instead (see [`record_catalog_evidence`]): the
//! effective and compiled catalogs of that request, the build that sent it and what else the
//! comparison holds equal. The restored loop compares that body with the catalog it is about to
//! send, with the same comparison a restart's transaction evidence goes through, and declares a
//! `Restored` boundary fact when the difference is one such a comparison explains. The SDK client
//! holds the fact against the very record it was derived from (its token) before it lets the
//! session resume with the changed catalog.
//!
//! Nothing here widens what a restart may carry: an unverified change stays refused by the SDK
//! client, and a run whose record holds no evidence keeps being refused as before.

use super::restart_handoff::{
    policy_fingerprint, predecessor_wire_snapshot_of, request_tools_preview, wire_tool_snapshot_of,
};
use super::*;
use providers::provider::claude_agent_sdk as sdk;
use providers::sdk_boundary::{BoundaryFact, RestartFact, RestoredFact};
use serde::{Deserialize, Serialize};
use storage::recovery::restart::{
    restart_digest,
    tools::{RestartToolsEvidence, ToolSnapshot},
};

/// The format of [`EvidenceBody`].
const BODY_FORMAT: u32 = 1;

/// What a run's record keeps of the request the session was last sent (opaque to the provider).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvidenceBody {
    format: u32,
    /// The build that sent the request.
    build: String,
    protocol: model::ApiProtocol,
    /// The tools the request carried (as sent), the compiled catalog of that build and the digest
    /// of everything else a comparison holds equal.
    snapshot: ToolSnapshot,
}

/// Why a restored run's catalog is not declared changed. Only the log reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decline {
    /// The body is of another format or does not parse.
    Body,
    /// This process's build is not known.
    BuildUnknown,
    /// The request was sent by this very build: a difference is nothing a build change explains.
    SameBuild,
    /// The catalog to send is the one the record names.
    Unchanged,
    /// The old tools the body keeps are not the catalog the record names.
    OldCatalog,
    /// The comparison did not explain the difference (the reason is the comparison's).
    Unexplained(String),
}

/// What the stable context of an evidence body or of a derivation is made of: the protocol the
/// tools are shown under and the non-tool authority of the run.
fn stable_context(
    protocol: model::ApiProtocol,
    policy: &crate::ExecutionPolicy,
) -> Result<String, RuntimeError> {
    restart_digest(&(
        "sdk-catalog-evidence-v1",
        protocol,
        policy_fingerprint(policy)?,
    ))
    .map_err(error)
}

fn error(e: impl ToString) -> RuntimeError {
    crate::quiesce::runtime::error(e)
}

fn raw(tools: &[providers::ToolSpec]) -> Result<Vec<serde_json::Value>, RuntimeError> {
    tools
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()
        .map_err(error)
}

/// The body that records a request the build `build` sent: its `tools`, the compiled `builtins`
/// of that build and the stable context of the run under `protocol` and `policy`.
fn evidence_body(
    build: &str,
    protocol: model::ApiProtocol,
    policy: &crate::ExecutionPolicy,
    tools: &[providers::ToolSpec],
    builtins: &[providers::ToolSpec],
) -> Result<EvidenceBody, RuntimeError> {
    Ok(EvidenceBody {
        format: BODY_FORMAT,
        build: build.to_owned(),
        protocol,
        snapshot: ToolSnapshot {
            effective: raw(tools)?,
            builtins: raw(builtins)?,
            stable_context: stable_context(protocol, policy)?,
        },
    })
}

/// The build that sent the catalog a saved record names, as the evidence body says: only when
/// the body is readable and the old tools it keeps are the very catalog the record names, so that
/// no other evidence is mistaken for this record's. Pure.
pub(crate) fn sent_build(saved: &sdk::SavedCatalogEvidence) -> Option<String> {
    let body = serde_json::from_value::<EvidenceBody>(saved.body.clone())
        .ok()
        .filter(|body| body.format == BODY_FORMAT)?;
    let old_tools: Vec<providers::ToolSpec> = body
        .snapshot
        .effective
        .iter()
        .cloned()
        .map(serde_json::from_value)
        .collect::<Result<_, _>>()
        .ok()?;
    (sdk::effective_catalog_digest(&old_tools) == saved.catalog_digest
        && !body.build.trim().is_empty())
    .then_some(body.build)
}

/// The change of catalog a run restored without an activation proves, from the evidence its
/// record holds. Pure: every input is given.
///
/// `new_tools` is the catalog the run's next request carries and `new_builtins` the compiled
/// catalog of the build that sends it, which the caller reads from the runtime's base executor,
/// never from the run's own (an external tool registered there is no built-in).
#[allow(clippy::too_many_arguments)]
pub(crate) fn derive(
    run: RunId,
    saved: &sdk::SavedCatalogEvidence,
    running_build: Option<&str>,
    protocol: model::ApiProtocol,
    policy: &crate::ExecutionPolicy,
    role: Role,
    new_tools: &[providers::ToolSpec],
    new_builtins: &[providers::ToolSpec],
) -> Result<RestoredFact, Decline> {
    let body = serde_json::from_value::<EvidenceBody>(saved.body.clone())
        .ok()
        .filter(|body| body.format == BODY_FORMAT)
        .ok_or(Decline::Body)?;
    let new_build = running_build.ok_or(Decline::BuildUnknown)?;
    if body.build == new_build {
        return Err(Decline::SameBuild);
    }
    let new_digest = sdk::effective_catalog_digest(new_tools);
    if new_digest == saved.catalog_digest {
        return Err(Decline::Unchanged);
    }
    let old_tools: Vec<providers::ToolSpec> = body
        .snapshot
        .effective
        .iter()
        .cloned()
        .map(serde_json::from_value)
        .collect::<Result<_, _>>()
        .map_err(|_| Decline::Body)?;
    if sdk::effective_catalog_digest(&old_tools) != saved.catalog_digest {
        return Err(Decline::OldCatalog);
    }
    let unexplained = |reason: &dyn ToString| Decline::Unexplained(reason.to_string());
    let stable = stable_context(protocol, policy).map_err(|e| unexplained(&e))?;
    let old_wire = predecessor_wire_snapshot_of(body.snapshot.clone(), body.protocol, &old_tools)
        .map_err(|e| unexplained(&e))?;
    let new = wire_tool_snapshot_of(protocol, new_tools, new_builtins, stable)
        .map_err(|e| unexplained(&e))?;
    let evidence = RestartToolsEvidence::compare_with_role_grants(
        run.to_string(),
        "restored".into(),
        body.build.clone(),
        new_build.to_owned(),
        body.snapshot,
        old_wire,
        new,
        &role.withheld_common_tools(),
        &crate::policy::reminder_grants(role),
    )
    .map_err(|e| unexplained(&e))?;
    if !evidence.boundary {
        return Err(Decline::Unchanged);
    }
    Ok(RestoredFact {
        restart: RestartFact {
            old_build: Some(evidence.old_build),
            new_build: Some(evidence.new_build),
            old_catalog: Some(evidence.old_catalog_fingerprint),
            new_catalog: Some(evidence.new_catalog_fingerprint),
            old_effective: Some(saved.catalog_digest.clone()),
            new_effective: Some(new_digest),
        },
        evidence: saved.token.clone(),
    })
}

impl AgentRuntime {
    /// The compiled catalog of this build for `effective`, from the runtime's own executor.
    fn base_builtin_catalog(
        &self,
        effective: &[providers::ToolSpec],
    ) -> Result<Vec<providers::ToolSpec>, RuntimeError> {
        let executor = self
            .shared
            .executor
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.validated_restart_builtin_catalog(&executor, effective)
    }

    /// Records the catalog `input` (a request of the run's live SDK session that was just
    /// answered) carried, when the session wants it: it is the one the session was sent and no
    /// evidence made under the same build and context is held yet. Nothing here can fail the run.
    pub(crate) fn record_catalog_evidence(
        &self,
        run: RunId,
        input: &crate::quiesce::ProviderInput,
        policy: &crate::ExecutionPolicy,
    ) {
        let Some(build) = self.running_build() else {
            return;
        };
        let attach = || -> Result<Option<sdk::EvidenceAttached>, RuntimeError> {
            let digest = sdk::effective_catalog_digest(&input.request.tools);
            let stable = stable_context(input.protocol, policy)?;
            let key = restart_digest(&(&build, &stable)).map_err(error)?;
            if !sdk::catalog_evidence_wanted(&run.to_string(), &digest, &key) {
                return Ok(None);
            }
            let builtins = self.base_builtin_catalog(&input.request.tools)?;
            let body = evidence_body(
                &build,
                input.protocol,
                policy,
                &input.request.tools,
                &builtins,
            )?;
            let body = serde_json::to_value(&body).map_err(error)?;
            Ok(Some(sdk::attach_catalog_evidence(
                &run.to_string(),
                sdk::CatalogEvidenceInput {
                    catalog_digest: digest,
                    key,
                    body,
                },
            )))
        };
        match attach() {
            Ok(Some(sdk::EvidenceAttached::Saved) | None) => {}
            Ok(Some(outcome)) => {
                tracing::debug!(%run, ?outcome, "the catalog evidence of the SDK session was not recorded");
            }
            Err(reason) => {
                tracing::warn!(%run, %reason, "the catalog evidence of the SDK session could not be made");
            }
        }
    }
}

impl crate::agent_loop::LoopState {
    /// The fact a restored run with no restart activation and no proof of its catalog change is
    /// summarized under: this build, and the build that sent the saved session its catalog when
    /// the record's own evidence names it (with the token of that very record). Reads the record,
    /// changes nothing, and proves nothing about the catalog.
    pub(crate) fn unactivated_restore_fact(&self) -> BoundaryFact {
        let saved = sdk::saved_catalog_evidence(&self.task.run_id.to_string())
            .ok()
            .flatten();
        let sent = saved
            .as_ref()
            .and_then(|saved| sent_build(saved).map(|build| (build, saved.token.clone())));
        let (old_build, evidence) = sent.unzip();
        BoundaryFact::Unactivated {
            restart: RestartFact {
                old_build,
                new_build: self.runtime().and_then(|runtime| runtime.running_build()),
                ..RestartFact::default()
            },
            evidence,
        }
    }

    /// Declares what a run restored without an activation proves of its tool catalog: when its
    /// saved SDK session was last sent a catalog by another build, and the catalog this loop is
    /// about to send differs from it only as a restart's comparison explains. Called once, when
    /// the loop's catalog is composed. A run that was activated by a restart, a new run, and a
    /// run whose record holds no usable evidence declare nothing, and each of them is judged as
    /// it was before.
    pub(crate) fn declare_restored_catalog(&mut self) {
        if !self.resumed || self.sdk_boundary.has_restart() {
            return;
        }
        let Some(runtime) = self.runtime() else {
            return;
        };
        let run = self.task.run_id;
        let saved = match sdk::saved_catalog_evidence(&run.to_string()) {
            Ok(Some(saved)) => saved,
            Ok(None) => return,
            Err(reason) => {
                tracing::debug!(%run, %reason, "no SDK session record to read catalog evidence from");
                return;
            }
        };
        let Some(sent) = self.last_provider_input.as_ref() else {
            tracing::debug!(%run, "the restored run has no request to take its protocol from");
            return;
        };
        let (protocol, request_model) = (sent.protocol, sent.request.model.clone());
        let preview = request_tools_preview(
            self.shared.model.as_ref(),
            run,
            self.task.role,
            self.task.config.category.as_deref(),
            self.task.config.purpose.setup_binding().is_some(),
            self.tool_specs.clone(),
            None,
            self.video.history(&self.context.messages),
            (protocol, &request_model),
        );
        let derived = preview
            .and_then(|tools| {
                let builtins = runtime.base_builtin_catalog(&tools)?;
                Ok((tools, builtins))
            })
            .map_err(|reason| Decline::Unexplained(reason.to_string()))
            .and_then(|(tools, builtins)| {
                derive(
                    run,
                    &saved,
                    runtime.running_build().as_deref(),
                    protocol,
                    &self.policy,
                    self.task.role,
                    &tools,
                    &builtins,
                )
            });
        match derived {
            Ok(fact) => self.sdk_boundary.declare(BoundaryFact::Restored(fact)),
            Err(Decline::Unchanged | Decline::SameBuild) => {}
            Err(reason) => {
                tracing::warn!(%run, ?reason, "the catalog change of the restored run is not proven");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PROTOCOL: model::ApiProtocol = model::ApiProtocol::AnthropicMessages;

    fn spec(name: &str, schema: serde_json::Value) -> providers::ToolSpec {
        providers::ToolSpec {
            description_overridden: false,
            codex_nullable_closed_v1: false,
            name: name.into(),
            description: format!("{name} tool"),
            input_schema: schema,
        }
    }

    fn schema(extra: &[&str]) -> serde_json::Value {
        let mut properties = serde_json::Map::new();
        for name in std::iter::once("path").chain(extra.iter().copied()) {
            properties.insert(name.into(), json!({"type": "string"}));
        }
        json!({"type": "object", "properties": properties})
    }

    /// `read`, `grep` and `write`, with the schema of `read` as the build ships it.
    fn catalog(read: &[&str]) -> Vec<providers::ToolSpec> {
        vec![
            spec("read", schema(read)),
            spec("grep", schema(&[])),
            spec("write", schema(&[])),
        ]
    }

    fn policy() -> crate::ExecutionPolicy {
        crate::ExecutionPolicy::for_role(Role::Worker)
    }

    /// What a live session of `build` that was sent `tools` saved, held against `token`.
    fn saved_by(
        build: &str,
        protocol: model::ApiProtocol,
        policy: &crate::ExecutionPolicy,
        tools: &[providers::ToolSpec],
        builtins: &[providers::ToolSpec],
    ) -> sdk::SavedCatalogEvidence {
        let body = evidence_body(build, protocol, policy, tools, builtins).unwrap();
        sdk::SavedCatalogEvidence {
            token: "token-of-the-record".into(),
            catalog_digest: sdk::effective_catalog_digest(tools),
            key: "key".into(),
            body: serde_json::to_value(body).unwrap(),
        }
    }

    fn derive_for(
        saved: &sdk::SavedCatalogEvidence,
        build: Option<&str>,
        protocol: model::ApiProtocol,
        policy: &crate::ExecutionPolicy,
        tools: &[providers::ToolSpec],
        builtins: &[providers::ToolSpec],
    ) -> Result<RestoredFact, Decline> {
        derive(
            RunId::new(1),
            saved,
            build,
            protocol,
            policy,
            Role::Worker,
            tools,
            builtins,
        )
    }

    fn old_session() -> sdk::SavedCatalogEvidence {
        let old = catalog(&[]);
        saved_by("build-a", PROTOCOL, &policy(), &old, &old)
    }

    // Given: the evidence of a session that build A sent a catalog, and build B whose `read` has
    //        another schema
    // When: the change is derived
    // Then: the fact names both builds, both compiled-catalog fingerprints and both effective
    //       digests (the saved one and the new request's), and the token of the record it came
    //       from
    #[test]
    fn a_catalog_another_build_changed_is_proven_from_the_saved_evidence() {
        let new = catalog(&["offset"]);
        let saved = old_session();
        let fact = derive_for(&saved, Some("build-b"), PROTOCOL, &policy(), &new, &new).unwrap();
        let restart = fact.restart;
        assert_eq!(restart.old_build.as_deref(), Some("build-a"));
        assert_eq!(restart.new_build.as_deref(), Some("build-b"));
        assert_ne!(restart.old_catalog, restart.new_catalog);
        assert!(restart.old_catalog.is_some() && restart.new_catalog.is_some());
        assert_eq!(
            restart.old_effective.as_deref(),
            Some(saved.catalog_digest.as_str())
        );
        assert_eq!(
            restart.new_effective,
            Some(sdk::effective_catalog_digest(&new))
        );
        assert_eq!(fact.evidence, saved.token);
        assert!(restart.effective_catalogs().is_some());
    }

    // Given: the same evidence, and each reason a change is not proven
    // When: the change is derived
    // Then: each is declined with its own reason, and a plain request that changes nothing
    //       declines as unchanged; the derivation is a pure function of its inputs
    #[test]
    fn a_change_the_comparison_does_not_explain_is_declined() {
        let (old, new) = (catalog(&[]), catalog(&["offset"]));
        let saved = old_session();
        let derive_with = |build: Option<&str>,
                           protocol: model::ApiProtocol,
                           policy: &crate::ExecutionPolicy,
                           tools: &[providers::ToolSpec],
                           builtins: &[providers::ToolSpec]| {
            derive_for(&saved, build, protocol, policy, tools, builtins)
        };
        let proven = derive_with(Some("build-b"), PROTOCOL, &policy(), &new, &new);
        assert_eq!(
            proven,
            derive_with(Some("build-b"), PROTOCOL, &policy(), &new, &new),
            "pure"
        );
        assert_eq!(
            derive_with(Some("build-a"), PROTOCOL, &policy(), &new, &new),
            Err(Decline::SameBuild)
        );
        assert_eq!(
            derive_with(None, PROTOCOL, &policy(), &new, &new),
            Err(Decline::BuildUnknown)
        );
        assert_eq!(
            derive_with(Some("build-b"), PROTOCOL, &policy(), &old, &old),
            Err(Decline::Unchanged)
        );
        let unexplained =
            |result: Result<RestoredFact, Decline>| matches!(result, Err(Decline::Unexplained(_)));
        // The authority the comparison holds equal differs: another policy, another protocol.
        let other_policy = crate::ExecutionPolicy::for_role(Role::Reviewer);
        assert!(unexplained(derive_with(
            Some("build-b"),
            PROTOCOL,
            &other_policy,
            &new,
            &new
        )));
        assert!(unexplained(derive_with(
            Some("build-b"),
            model::ApiProtocol::OpenAiResponses,
            &policy(),
            &new,
            &new
        )));
        // A built-in both builds compile is no longer offered: configuration, not a build change.
        let mut hidden = new.clone();
        hidden.retain(|tool| tool.name != "grep");
        assert!(unexplained(derive_with(
            Some("build-b"),
            PROTOCOL,
            &policy(),
            &hidden,
            &new
        )));
    }

    // Given: evidence of a session of build A whose `delegate` omitted image targets, and build B
    //        that composes `delegate` again
    // When: the change is derived
    // Then: composed from the same saved markers it is unchanged; offering them again is not
    #[test]
    fn a_delegate_rebuilt_from_its_saved_offer_is_unchanged() {
        let composed = |hidden: crate::compose::FrozenImageTargets| {
            let mut delegate = crate::meta::tool_spec("delegate");
            crate::meta::hide_image_targets(&mut delegate, &hidden);
            let mut tools = catalog(&[]);
            tools.push(delegate);
            tools
        };
        for (multimodal_looker, worker_visual) in [(true, true), (true, false), (false, true)] {
            let sent = composed(crate::compose::FrozenImageTargets {
                multimodal_looker,
                worker_visual,
            });
            let saved = saved_by("build-a", PROTOCOL, &policy(), &sent, &sent);
            let derived = |tools: &[providers::ToolSpec]| {
                derive_for(&saved, Some("build-b"), PROTOCOL, &policy(), tools, tools)
            };
            assert_eq!(derived(&sent), Err(Decline::Unchanged));
            assert_ne!(
                derived(&composed(Default::default())),
                Err(Decline::Unchanged)
            );
        }
    }

    // Given: evidence whose body does not hold what the record names, one of another format, and
    //        one that is not a body at all
    // When: the change is derived
    // Then: the first is declined as another catalog and the others as an unreadable body
    #[test]
    fn a_body_that_is_not_the_recorded_catalogs_is_declined() {
        let new = catalog(&["offset"]);
        let mut other_catalog = old_session();
        other_catalog.catalog_digest = "not-the-digest-of-the-saved-tools".into();
        assert_eq!(
            derive_for(
                &other_catalog,
                Some("build-b"),
                PROTOCOL,
                &policy(),
                &new,
                &new
            ),
            Err(Decline::OldCatalog)
        );
        let mut other_format = old_session();
        other_format.body["format"] = json!(2);
        let mut not_a_body = old_session();
        not_a_body.body = json!({"build": "build-a"});
        for saved in [other_format, not_a_body] {
            assert_eq!(
                derive_for(&saved, Some("build-b"), PROTOCOL, &policy(), &new, &new),
                Err(Decline::Body)
            );
        }
    }

    // Given: evidence of the build that sent a record's catalog, and evidence whose body is of
    //        another format, is not a body, holds the tools of another catalog, or names no build
    // When: the build that sent the record's catalog is read
    // Then: only the evidence that holds the recorded catalog and names a build gives one
    #[test]
    fn the_sent_build_is_the_one_whose_evidence_holds_the_recorded_catalog() {
        let saved = old_session();
        assert_eq!(sent_build(&saved).as_deref(), Some("build-a"));
        let mut other_format = old_session();
        other_format.body["format"] = json!(2);
        let mut not_a_body = old_session();
        not_a_body.body = json!({"build": "build-a"});
        let mut other_catalog = old_session();
        other_catalog.catalog_digest = "not-the-digest-of-the-saved-tools".into();
        let mut unnamed = old_session();
        unnamed.body["build"] = json!(" ");
        for saved in [other_format, not_a_body, other_catalog, unnamed] {
            assert_eq!(sent_build(&saved), None);
        }
    }

    // Given: an external (MCP) tool that is in the effective catalog of both builds and in no
    //        compiled catalog
    // When: only `read` changes, and when the external tool's own schema changes beside it
    // Then: the first is proven (the external tool keeps its exact definition and place) and the
    //       second is declined as an external change
    #[test]
    fn an_external_tool_must_keep_its_definition() {
        let builtins = |read: &[&str]| catalog(read);
        let with_lookup = |read: &[&str], lookup: &[&str]| {
            let mut tools = catalog(read);
            tools.push(spec("lookup", schema(lookup)));
            tools
        };
        let (old_tools, old_builtins) = (with_lookup(&[], &[]), builtins(&[]));
        let saved = saved_by("build-a", PROTOCOL, &policy(), &old_tools, &old_builtins);
        let kept = with_lookup(&["offset"], &[]);
        assert!(
            derive_for(
                &saved,
                Some("build-b"),
                PROTOCOL,
                &policy(),
                &kept,
                &builtins(&["offset"])
            )
            .is_ok()
        );
        let changed = with_lookup(&["offset"], &["limit"]);
        assert!(matches!(
            derive_for(
                &saved,
                Some("build-b"),
                PROTOCOL,
                &policy(),
                &changed,
                &builtins(&["offset"])
            ),
            Err(Decline::Unexplained(reason)) if reason.contains("external tool change")
        ));
    }

    struct Unused;
    #[async_trait::async_trait]
    impl crate::AgentModel for Unused {
        fn selected_model(&self, _: Role, _: Option<&str>) -> String {
            "unused".into()
        }
        async fn complete(
            &self,
            _: &crate::AgentInvocationContext,
            _: Role,
            _: &[providers::Message],
            _: &[providers::ToolSpec],
        ) -> Result<providers::ChatResponse, RuntimeError> {
            unreachable!("the catalog tests make no request")
        }
    }

    // Given: a runtime whose base executor holds the compiled tools, and an effective catalog that
    //        also holds an external tool registered only in a run's own executor
    // When: the compiled catalog is read for the evidence
    // Then: the external tool is not in it (it is in the effective catalog only), and the
    //       compiled tools carry the effective definitions
    #[test]
    fn the_compiled_catalog_is_read_from_the_base_executor_not_the_runs_own() {
        let bus = std::sync::Arc::new(event_bus::EventBus::new(8));
        let runtime = crate::AgentRuntime::new(
            bus.clone(),
            std::sync::Arc::new(crate::runtime::ToolExecutor::with_standard_tools(
                bus,
                std::sync::Arc::new(sandbox::DirectSandbox::new_unchecked()),
            )),
            std::sync::Arc::new(Unused),
        );
        let external = spec("lookup", schema(&[]));
        let effective = vec![external.clone()];
        let builtins = runtime.base_builtin_catalog(&effective).unwrap();
        assert!(builtins.iter().all(|tool| tool.name != "lookup"));
        assert!(builtins.iter().any(|tool| tool.name == "read"));
        let body = evidence_body("build-a", PROTOCOL, &policy(), &effective, &builtins).unwrap();
        assert_eq!(body.snapshot.effective.len(), 1);
        assert!(
            body.snapshot
                .builtins
                .iter()
                .all(|tool| tool["name"] != "lookup")
        );
        assert_eq!(runtime.running_build(), None, "no build is inferred");
        runtime.set_running_build_for_fixture("build-a").unwrap();
        assert_eq!(runtime.running_build().as_deref(), Some("build-a"));
    }
}
