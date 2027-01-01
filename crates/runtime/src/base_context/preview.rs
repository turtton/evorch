//! Preview of the base context a new run would receive, computed without calling a model.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agents::Role;
use providers::ToolSpec;

use super::{
    ContextExclusion, ContextSection, ContextSectionKind, ContextSource, ContextTool, SystemInputs,
    compose_system_sections, resolve_preset_origins, workspace_note,
};
use crate::agent_loop::{LoopShared, shared_active_root, standard_tool_specs, tool_catalog};
use crate::allowed_directories;
use crate::compaction::estimator::estimate_tool_tokens;
use crate::memory::MemoryBoundary;
use crate::prompt::{AvailableSkill, classify};
use crate::rules::{StartupRuleExclusion, startup_rule_files};
use crate::{AgentRuntime, ExecutionPolicy, RunConfig, RuntimeError};

/// The run shape to preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseContextRequest {
    pub role: Role,
    pub category: Option<String>,
    pub load_skills: Vec<String>,
    /// Root conversation worker, as started by the composer's conversation mode.
    pub conversation: bool,
    /// Delegated by a parent run; child runs never see `handoff_to_lane`.
    pub child: bool,
    /// Lessons captured for the project, appended to the first user message.
    pub memory: Option<MemoryBoundary>,
    /// Project the previewed run would work in; `None` uses the active project.
    pub project_root: Option<std::path::PathBuf>,
    /// Thread whose scratch the run would use; `None` shows a placeholder directory.
    pub thread_id: Option<String>,
}

impl BaseContextRequest {
    /// A root run of `role` in the shared workspace with no category or skills.
    pub fn new(role: Role) -> Self {
        Self {
            role,
            category: None,
            load_skills: Vec::new(),
            conversation: false,
            child: false,
            memory: None,
            project_root: None,
            thread_id: None,
        }
    }
}

/// The base context a run would start with, by section, with provenance.
#[derive(Debug, Clone, PartialEq)]
pub struct BaseContextReport {
    pub role: Role,
    pub category: Option<String>,
    /// `profile/model`, or `unresolved:<name>` when routing cannot resolve it.
    pub selected_model: String,
    pub context_window: u64,
    pub window_source: event_bus::WindowSource,
    /// Whether `context_window` is the model's own window. A read-only preview does not load
    /// the model catalog, so before it was loaded the window is the default and not known.
    pub window_known: bool,
    /// Effort of the routing candidate behind `selected_model`; `None` is the provider default.
    pub reasoning_effort: Option<String>,
    /// Logical model and generation overrides; `None` for fixed models.
    pub binding: Option<config::types::agents::ResolvedAgentBinding>,
    pub sections: Vec<ContextSection>,
    pub tools: Vec<ContextTool>,
    pub excluded_tools: Vec<ContextExclusion>,
    pub exclusions: Vec<ContextExclusion>,
    pub available_skills: Vec<AvailableSkill>,
}

impl BaseContextReport {
    pub fn section_tokens(&self) -> u64 {
        self.sections
            .iter()
            .map(|section| section.estimated_tokens)
            .sum()
    }

    pub fn tool_tokens(&self) -> u64 {
        self.tools.iter().map(|tool| tool.estimated_tokens).sum()
    }

    /// Estimated input tokens before the task prompt and conversation.
    pub fn total_tokens(&self) -> u64 {
        self.section_tokens().saturating_add(self.tool_tokens())
    }
}

/// Why a read-only preview of a project whose models the host has not composed yet is refused.
pub const MODEL_UNRESOLVED: &str =
    "the models of this project are not resolved yet; open a conversation in the project first";

/// What a preview may do that starting a run does: load the model catalog and create the
/// thread scratch. A read-only preview does neither.
#[derive(Clone, Copy)]
enum Reach {
    Resolve,
    ReadOnly {
        /// Whether the lookups that finish the compaction settings were already made.
        resolved: bool,
    },
}

impl AgentRuntime {
    /// Compose the base context a new run of `request` would receive, without starting it.
    ///
    /// Uses the same composition as the agent loop, so the sections join into the exact
    /// initial system message. Token counts are bytes / 4 estimates.
    ///
    /// # Errors
    /// Returns [`RuntimeError::Model`] when the system prompt cannot be composed
    /// (unknown category, missing skill), mirroring the run's fail-closed start.
    pub async fn preview_base_context(
        &self,
        request: BaseContextRequest,
    ) -> Result<BaseContextReport, RuntimeError> {
        let (project_root, mut shared) = self.preview_shared(&request, false)?;
        shared.resolve_compaction().await;
        self.compose_preview(request, project_root, &shared, Reach::Resolve)
    }

    /// [`Self::preview_base_context`] for a screen that only reads: it creates no run, calls no
    /// model, and starts no lookup. A project whose models the host has not composed yet is
    /// refused with [`MODEL_UNRESOLVED`], because naming its model would build providers and
    /// read credentials. The model catalog and the providers' own limits are used
    /// only if they were already loaded (otherwise the report says its window is not known),
    /// no credential is read, the thread scratch is not created, and nothing is written.
    ///
    /// # Errors
    /// As [`Self::preview_base_context`].
    pub fn preview_base_context_read_only(
        &self,
        request: BaseContextRequest,
    ) -> Result<BaseContextReport, RuntimeError> {
        let (project_root, mut shared) = self.preview_shared(&request, true)?;
        let resolved = shared
            .model_resolution
            .take()
            .is_none_or(|resolution| resolution.apply_if_resolved(&mut shared.compaction));
        self.compose_preview(request, project_root, &shared, Reach::ReadOnly { resolved })
    }

    /// The loop inputs of a run in the previewed project, and that project's root. A `read_only`
    /// preview takes a project only if its model is already composed, and builds its skill
    /// snapshot without touching the shared one.
    fn preview_shared(
        &self,
        request: &BaseContextRequest,
        read_only: bool,
    ) -> Result<(Option<PathBuf>, LoopShared), RuntimeError> {
        let root = request
            .project_root
            .clone()
            .or_else(|| self.shared.active_project_root());
        let project = match root {
            None => None,
            Some(root) if read_only => Some(self.shared.project_if_resolved(&root).ok_or_else(
                || RuntimeError::Model {
                    reason: MODEL_UNRESOLVED.into(),
                },
            )?),
            Some(root) => Some(self.shared.project(&root)),
        };
        let weak = Arc::downgrade(&self.shared);
        let shared = if read_only {
            crate::runtime::loop_shared_read_only(&weak, project.as_deref())
        } else {
            crate::runtime::loop_shared(&weak, project.as_deref())
        }
        .ok_or_else(|| RuntimeError::Model {
            reason: "runtime is shutting down".into(),
        })?;
        Ok((project.map(|project| project.root.clone()), shared))
    }

    fn compose_preview(
        &self,
        request: BaseContextRequest,
        project_root: Option<PathBuf>,
        shared: &LoopShared,
        reach: Reach,
    ) -> Result<BaseContextReport, RuntimeError> {
        let scratch = || match reach {
            Reach::Resolve => self.thread_scratch().ok(),
            Reach::ReadOnly { .. } => self.existing_thread_scratch(),
        };
        let category = request.category.as_deref();
        let lane_scope = match (self.shared.run_store.get(), request.thread_id.as_deref()) {
            (Some(store), Some(thread)) => store
                .handle
                .lane_by_thread(thread)
                .map_err(|e| RuntimeError::Model {
                    reason: format!("Cannot resolve lane scope: {e}"),
                })?
                .map(|_| event_bus::LaneScope::Lane),
            _ => None,
        };
        let config = RunConfig {
            lane_scope,
            category: request.category.clone(),
            load_skills: request.load_skills.clone(),
            conversation: request.conversation || lane_scope.is_some(),
            planner_scratch: request.role == Role::Planner
                && request.child
                && self.planner_scratch_available(),
            ..RunConfig::default()
        };
        let policy = self
            .execution_policy(request.role)
            .for_run_config(&config, !request.child)
            .with_image_generation(shared.model.image_generation_enabled());
        // One judgment for the System prompt and the tools, from what is already loaded.
        let image_targets = if policy.authorize("delegate").is_ok() {
            shared.startup_model.hidden_image_targets(None)
        } else {
            None
        }
        .unwrap_or_default();
        let mut selected_model = shared.startup_model.selected_model(request.role, category);
        let (tools, excluded_tools, has_tools) =
            self.preview_tools(shared, &policy, &request, &selected_model, image_targets)?;
        let selected = shared.startup_model.initial_prompt_selection(
            &crate::AgentInvocationContext {
                run_id: "runtime-selected-model".into(),
                category: request.category.clone(),
                ..Default::default()
            },
            request.role,
            has_tools,
        )?;
        if let Some(actual) = &selected {
            selected_model = format!("{}/{}", actual.target.profile, actual.target.model_id);
        }
        let sandbox_root = self
            .shared
            .sandbox_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .map(|root| project_root.unwrap_or(root));
        let own_sandbox = sandbox_root.is_some();
        let thread_read_dirs = match (sandbox_root.as_deref(), request.thread_id.as_deref()) {
            (Some(root), Some(thread)) => {
                let scratch = scratch().map(|scratch| scratch.thread_dir(thread));
                match reach {
                    Reach::Resolve => self.mountable_thread_read_only_directories(
                        thread,
                        root,
                        scratch.as_deref(),
                    ),
                    Reach::ReadOnly { .. } => {
                        self.viewed_thread_read_only_directories(thread, root, scratch.as_deref())
                    }
                }
            }
            _ => Vec::new(),
        };
        let active_root = shared_active_root(shared.rules.as_deref(), sandbox_root);
        let allowed_directories = active_root.as_deref().map_or_else(Vec::new, |root| {
            allowed_directories::told_list(
                Some(&allowed_directories::regions(&self.shared, root, &policy)),
                &thread_read_dirs,
                &policy,
                &thread_read_dirs,
                None,
            )
        });
        let mut sections = compose_system_sections(
            shared,
            &SystemInputs {
                role: request.role,
                lane_scope: config.lane_scope.is_some(),
                category,
                load_skills: &request.load_skills,
                prompt_len: 0,
                active_root: active_root.as_deref(),
                allowed_directories: &allowed_directories,
                intake: config.purpose.intake_kind(),
                image_targets,
            },
            selected.as_ref(),
        )
        .map_err(|error| RuntimeError::Model {
            reason: error.to_string(),
        })?;
        resolve_preset_origins(
            &mut sections,
            self.shared
                .skill_source
                .get()
                .and_then(|source| source.user_config_dir()),
        );
        if let Some(root) = &active_root {
            sections.push(ContextSection::new(
                ContextSectionKind::Workspace,
                ContextSource::Generated,
                workspace_note(root),
            ));
        }
        let mut scratch_missing = false;
        if own_sandbox {
            if let Some(scratch) = scratch() {
                let note = if config.planner_scratch {
                    crate::scratch::dedicated_scratch_note(&scratch.parent().join("r.<run>"))
                } else {
                    let dir = request.thread_id.as_deref().map_or_else(
                        || scratch.parent().join("<thread>"),
                        |thread| scratch.thread_dir(thread),
                    );
                    crate::scratch::scratch_note(&dir)
                };
                sections.push(ContextSection::new(
                    ContextSectionKind::TemporaryFiles,
                    ContextSource::Generated,
                    note,
                ));
            } else {
                scratch_missing = matches!(reach, Reach::ReadOnly { .. });
            }
        }
        if let Some(memory) = request
            .memory
            .as_ref()
            .filter(|memory| !memory.entries().is_empty())
        {
            sections.push(ContextSection::new(
                ContextSectionKind::Memory,
                ContextSource::Generated,
                memory.augment(String::new()).trim_start().to_owned(),
            ));
        }
        let (context_window, window_source) = crate::compaction::policy::resolve_window(
            &shared.compaction,
            &selected_model,
            shared.model.catalog_context_window(&selected_model),
        );
        let window_known = match reach {
            Reach::Resolve => true,
            Reach::ReadOnly { resolved } => {
                resolved || window_source == event_bus::WindowSource::Override
            }
        };
        let binding = shared.startup_model.binding_preview(request.role, category);
        let reasoning_effort = match &selected {
            Some(selected) => selected
                .member
                .as_ref()
                .and_then(|member| member.reasoning_effort.clone()),
            None => shared
                .startup_model
                .selected_reasoning_effort(request.role, category),
        };
        let available_skills = shared
            .skills
            .as_ref()
            .map(|registry| registry.available_skills())
            .unwrap_or_default();
        let mut exclusions = exclusions(&ExclusionInputs {
            shared,
            request: &request,
            active_root: active_root.as_deref(),
            available_skills: available_skills.len(),
        });
        if scratch_missing {
            exclusions.push(ContextExclusion {
                item: "Temporary files".into(),
                reason: "The thread scratch directory is not created yet, and a preview does not create it.".into(),
            });
        }
        Ok(BaseContextReport {
            role: request.role,
            category: request.category,
            selected_model,
            context_window,
            window_source,
            window_known,
            reasoning_effort,
            binding,
            sections,
            tools,
            excluded_tools,
            exclusions,
            available_skills,
        })
    }

    fn preview_tools(
        &self,
        shared: &LoopShared,
        policy: &ExecutionPolicy,
        request: &BaseContextRequest,
        selected_model: &str,
        image_targets: crate::compose::FrozenImageTargets,
    ) -> Result<(Vec<ContextTool>, Vec<ContextExclusion>, bool), RuntimeError> {
        let all = standard_tool_specs(&shared.executor);
        let web_tools_enabled = self.web_tools_enabled();
        let registry = tool_catalog::description_registry(&shared.executor);
        let snapshot = crate::tool_descriptions::FrozenToolDescriptions::select(
            &shared.tool_description_settings,
            shared.startup_model.as_ref(),
            &crate::AgentInvocationContext {
                run_id: "runtime-selected-model".into(),
                category: request.category.clone(),
                ..Default::default()
            },
            request.role,
            classify(selected_model),
            &registry,
        )?;
        let (descriptions, _) = snapshot.project(&registry);
        let mut visible = tool_catalog::compose(
            all.clone(),
            policy,
            tool_catalog::CatalogOptions {
                descriptions: Some(&descriptions),
                skills: shared.skills.is_some(),
                child: request.child,
                web: web_tools_enabled,
                artifacts: self.artifact_pages().is_some(),
                run_js: self.run_js_offered_to(request.role, request.category.as_deref()),
                run_js_settings: &self.run_js_settings(),
                family: snapshot.family,
                candidate_send: tool_catalog::candidate_send_class(
                    request.role,
                    !request.child,
                    None,
                ),
                image_targets,
            },
        );
        let choice = shared
            .model
            .edit_tool_for_run(
                "runtime-selected-model",
                request.role,
                request.category.as_deref(),
            )
            .unwrap_or(config::EditToolConfig::Edit);
        let has_tools = !visible.is_empty();
        let narrowed = crate::edit_tools::narrow(&visible, choice);
        let model_excluded = visible
            .iter()
            .filter(|spec| !narrowed.iter().any(|shown| shown.name == spec.name))
            .map(|spec| spec.name.clone())
            .collect::<Vec<_>>();
        visible = narrowed;
        let excluded = all
            .iter()
            .filter(|spec| !visible.iter().any(|shown| shown.name == spec.name))
            .map(|spec| ContextExclusion {
                item: spec.name.clone(),
                reason: if model_excluded.contains(&spec.name) {
                    match choice {
                        config::EditToolConfig::ApplyPatch => {
                            "Replaced by apply_patch for this model"
                        }
                        config::EditToolConfig::Edit => {
                            "This model uses edit and write instead of apply_patch"
                        }
                    }
                } else {
                    tool_exclusion_reason(spec, policy, shared.skills.is_some(), web_tools_enabled)
                }
                .into(),
            })
            .collect();
        let tools = visible
            .into_iter()
            .map(|spec| ContextTool {
                estimated_tokens: estimate_tool_tokens(std::slice::from_ref(&spec)),
                name: spec.name,
                description: spec.description,
                input_schema: spec.input_schema,
            })
            .collect();
        Ok((tools, excluded, has_tools))
    }
}

fn tool_exclusion_reason(
    spec: &ToolSpec,
    policy: &ExecutionPolicy,
    skills_configured: bool,
    web_tools_enabled: bool,
) -> &'static str {
    if policy.authorize(&spec.name).is_err() {
        "Not allowed for this role"
    } else if spec.name == "skill_load" && !skills_configured {
        "No skill registry is connected"
    } else if spec.name == "handoff_to_lane" {
        "Only root Workers can hand off to a lane"
    } else if spec.name == tools::tools::run_js::NAME {
        "run_js is off, or not scoped to this role and category, in the tools settings"
    } else if !web_tools_enabled {
        "Web tools are disabled in sandbox settings"
    } else {
        "Hidden by the runtime"
    }
}

struct ExclusionInputs<'a> {
    shared: &'a LoopShared,
    request: &'a BaseContextRequest,
    active_root: Option<&'a Path>,
    available_skills: usize,
}

fn exclusions(inputs: &ExclusionInputs<'_>) -> Vec<ContextExclusion> {
    let mut out = vec![ContextExclusion {
        item: "Task prompt".into(),
        reason: "The user input or delegate instruction is sent as the first user message; it differs per run.".into(),
    }];
    let mut push = |item: &str, reason: String| {
        out.push(ContextExclusion {
            item: item.into(),
            reason,
        });
    };
    if let Some(source) = inputs.shared.rules.as_deref() {
        for file in startup_rule_files(source, inputs.active_root) {
            if file.excluded == Some(StartupRuleExclusion::ProjectUntrusted) {
                push(
                    &file.path.display().to_string(),
                    "The project is not trusted, so project AGENTS.md and path-scoped rules are not injected.".into(),
                );
            }
        }
    }
    if inputs.request.load_skills.is_empty() && inputs.available_skills > 0 {
        push(
            "Skill bodies",
            format!(
                "Bodies are injected only for delegate load_skills; otherwise the model loads them with skill_load ({} available).",
                inputs.available_skills
            ),
        );
    }
    if !inputs.shared.compaction_configured {
        push(
            "Compaction policy",
            "Compaction guidance is not configured on this runtime.".into(),
        );
    }
    push(
        "Mid-run messages",
        "Path-scoped rules, agent messages, answers and runtime notices arrive later as user messages.".into(),
    );
    out
}

#[cfg(test)]
mod tests;
