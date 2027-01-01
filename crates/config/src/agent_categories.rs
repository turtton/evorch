//! Agent category metadata shared by config validation, prompts and delegation tools.

/// A worker category that may be selected through the public delegation tool.
///
/// This compatibility view is limited to workers; use [`public_categories`] for
/// tool enums and selection guidance spanning all public roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicWorkerCategory {
    pub id: CategoryId,
    pub guidance: &'static str,
}

/// A public delegation category with its owning role and selection criteria.
///
/// Use [`public_categories`] for model-facing schemas and guidance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublicCategory {
    pub id: CategoryId,
    pub role: &'static str,
    pub guidance: &'static str,
}

/// A category whose model and generation settings can be edited in the GUI.
///
/// Settings visibility is independent of public delegation: shell execution
/// audits have a configurable reviewer binding without being delegatable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsCategory {
    pub id: CategoryId,
    pub role: &'static str,
}

#[derive(Debug, Clone, Copy)]
enum Delegation {
    Public { guidance: &'static str },
    Internal,
}

pub(crate) struct CategoryDefinition {
    pub id: CategoryId,
    pub role: &'static str,
    delegation: Delegation,
    settings_visible: bool,
    pub overlay_preset: &'static str,
    pub overlay_body: &'static str,
}

// One declaration generates both typed IDs and their ordered metadata registry.
macro_rules! define_categories {
    ($($variant:ident { name: $name:literal, role: $role:literal,
        settings_visible: $visible:literal, delegation: $delegation:expr,
        overlay_preset: $preset:literal, overlay_body: $body:expr,
    })*) => {
        /// A registered category shared by config, the GUI, and runtime code.
        /// Convert to its canonical string only at external storage/tool boundaries.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum CategoryId { $($variant),* }

        impl CategoryId {
            /// Registry order is part of the model-facing schema contract.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name),* }
            }

            /// Parse an exact canonical name, including internal categories.
            pub fn parse(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$variant),)* _ => None }
            }

            const fn definition(self) -> &'static CategoryDefinition {
                &CATEGORIES[self as usize]
            }

            pub const fn role(self) -> &'static str { self.definition().role }
            pub const fn settings_visible(self) -> bool { self.definition().settings_visible }
            pub const fn public_guidance(self) -> Option<&'static str> {
                match self.definition().delegation {
                    Delegation::Public { guidance } => Some(guidance),
                    Delegation::Internal => None,
                }
            }
            pub const fn overlay_preset(self) -> &'static str {
                self.definition().overlay_preset
            }
        }

        impl std::fmt::Display for CategoryId {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        pub(crate) const CATEGORIES: &[CategoryDefinition] = &[$(
            CategoryDefinition {
                id: CategoryId::$variant, role: $role,
                settings_visible: $visible, delegation: $delegation,
                overlay_preset: $preset, overlay_body: $body,
            }
        ),*];
    };
}

/// The guidance of [`CategoryId::Visual`] for a tool catalog that does not offer
/// `multimodal_looker`.
pub const VISUAL_GUIDANCE_WITHOUT_LOOKER: &str = "UI layout, styling, design, mockups to show the user (returns artifact_id values for present), or screenshot-driven visual work.";

// Order is part of the model-facing tool schema and must remain stable.
define_categories! {
    Quick {
        name: "quick",
        role: "worker",
        settings_visible: true,
        delegation: Delegation::Public {
            guidance: "bounded, well-specified work with nothing to investigate, such as a typo, a routine localized fix with settled behavior, repeated test runs or measurements under a fixed procedure, or routine commit of reviewed changes with an exact staging scope; give explicit checks and forbidden actions.",
        },
        overlay_preset: "category-quick",
        overlay_body: include_str!("../assets/presets/category-quick.md"),
    }
    Wide {
        name: "wide",
        role: "worker",
        settings_visible: true,
        delegation: Delegation::Public {
            guidance: "wide exploration where breadth is the challenge: find candidates, usages, entry points and affected surfaces across the codebase, make dependent edits, or verify broadly; use focused when one unsettled invariant, failure, race or cause hypothesis is the core.",
        },
        overlay_preset: "category-wide",
        overlay_body: include_str!("../assets/presets/category-wide.md"),
    }
    Focused {
        name: "focused",
        role: "worker",
        settings_visible: true,
        delegation: Delegation::Public {
            guidance: "focused exploration that digs into one invariant, failure, race, or cause hypothesis that is not yet settled (concurrency, state shared across processes, hard debugging, competing designs), not for carrying out a settled fix or an approved plan or decision; use wide when breadth of candidates or affected surfaces is the main challenge.",
        },
        overlay_preset: "category-focused",
        overlay_body: include_str!("../assets/presets/category-focused.md"),
    }
    ModuleFix {
        name: "module-fix",
        role: "worker",
        settings_visible: true,
        delegation: Delegation::Public {
            guidance: "a settled fix inside one responsibility: the expected behavior, what must not break and the owning module with its direct tests are known from a spec, failure example or approved plan, while the entry points in that module, other paths with the same cause and where the regression test belongs are left to find. Use quick when the change site and checks are already fixed, focused while a cause is unsettled, wide when affected surfaces cross ownership boundaries. Not for newly deciding a public API, persisted format, permission boundary or concurrency semantics.",
        },
        overlay_preset: "category-module-fix",
        overlay_body: include_str!("../assets/presets/category-module-fix.md"),
    }
    Visual {
        name: "visual",
        role: "worker",
        settings_visible: true,
        delegation: Delegation::Public {
            guidance: "UI layout, styling, design, mockups to show the user (returns artifact_id values for present), or screenshot-driven visual work; use multimodal_looker for image interpretation alone.",
        },
        overlay_preset: "category-visual",
        overlay_body: include_str!("../assets/presets/category-visual.md"),
    }
    Writing {
        name: "writing",
        role: "worker",
        settings_visible: true,
        delegation: Delegation::Public {
            guidance: "documentation, prose, or copy where audience and wording dominate.",
        },
        overlay_preset: "category-writing",
        overlay_body: include_str!("../assets/presets/category-writing.md"),
    }
    Research {
        name: "research",
        role: "worker",
        settings_visible: true,
        delegation: Delegation::Public {
            guidance: "multi-source evidence synthesis with a worker deliverable; use explorer for read-only local code investigation and web_researcher for external source collection alone.",
        },
        overlay_preset: "category-research",
        overlay_body: include_str!("../assets/presets/category-research.md"),
    }
    PlanReview {
        name: "plan-review",
        role: "reviewer",
        settings_visible: true,
        delegation: Delegation::Public {
            guidance: "review a plan before implementation, including design boundaries, performance premises and acceptance criteria; returns approve, conditional approval or send back, with the final design constraints unless sent back.",
        },
        overlay_preset: "category-plan-review",
        overlay_body: include_str!("../assets/presets/category-plan-review.md"),
    }
    Requirements {
        name: "requirements",
        role: "advisor",
        settings_visible: true,
        delegation: Delegation::Public {
            guidance: "clarify tensions between requirements, ways to scope the work, how an acceptance criterion should be read, missing acceptance criteria, or several ways to extend the request; an extension is not a requirement until the user adopts it, and what the user wants is for the user to say.",
        },
        overlay_preset: "category-requirements",
        overlay_body: include_str!("../assets/presets/category-requirements.md"),
    }
    Optimization {
        name: "optimization",
        role: "advisor",
        settings_visible: true,
        delegation: Delegation::Public {
            guidance: "lower cost, latency or complexity while keeping the constraints, tell cause hypotheses apart by the next check to run, or compare technical reasons a fix does not converge or a review finding and the fix disagree; the working role runs the checks, not the Advisor.",
        },
        overlay_preset: "category-optimization",
        overlay_body: include_str!("../assets/presets/category-optimization.md"),
    }
    ToolExecution {
        name: "tool-execution",
        role: "reviewer",
        settings_visible: true,
        delegation: Delegation::Internal,
        overlay_preset: "category-tool-execution",
        overlay_body: include_str!("../assets/presets/category-tool-execution.md"),
    }
    Conversation {
        name: "conversation",
        role: "worker",
        settings_visible: false,
        delegation: Delegation::Internal,
        overlay_preset: "category-conversation",
        overlay_body: include_str!("../assets/presets/category-conversation.md"),
    }
    Lesson {
        name: "lesson",
        role: "worker",
        settings_visible: true,
        delegation: Delegation::Internal,
        overlay_preset: "category-lesson",
        overlay_body: include_str!("../assets/presets/category-lesson.md"),
    }
    LessonReview {
        name: "lesson_review",
        role: "reviewer",
        settings_visible: true,
        delegation: Delegation::Internal,
        overlay_preset: "category-lesson-review",
        overlay_body: include_str!("../assets/presets/category-lesson-review.md"),
    }
    Intake {
        name: "intake",
        role: "orchestrator",
        settings_visible: false,
        delegation: Delegation::Internal,
        overlay_preset: "category-intake",
        overlay_body: include_str!("../assets/presets/category-intake.md"),
    }
}

/// Enumerate all public categories with their owning roles in stable order.
pub fn public_categories() -> impl Iterator<Item = PublicCategory> {
    CATEGORIES.iter().filter_map(|category| {
        if let Delegation::Public { guidance } = category.delegation {
            Some(PublicCategory {
                id: category.id,
                role: category.role,
                guidance,
            })
        } else {
            None
        }
    })
}

/// Return the owning role only for publicly delegatable categories.
pub fn public_category_role(name: &str) -> Option<&'static str> {
    CategoryId::parse(name)
        .filter(|category| category.public_guidance().is_some())
        .map(CategoryId::role)
}

/// Enumerate categories exposed in role settings, including internal shell audits.
pub fn settings_categories() -> impl Iterator<Item = SettingsCategory> {
    CATEGORIES
        .iter()
        .filter(|category| category.settings_visible)
        .map(|category| SettingsCategory {
            id: category.id,
            role: category.role,
        })
}

/// Enumerate public worker categories and their selection criteria in stable order.
///
/// This compatibility view excludes reviewer and internal categories.
pub fn public_worker_categories() -> impl Iterator<Item = PublicWorkerCategory> {
    public_categories()
        .filter(|category| category.role == "worker")
        .map(|category| PublicWorkerCategory {
            id: category.id,
            guidance: category.guidance,
        })
}

/// Whether a category may be selected for a worker through public delegation.
pub fn is_public_worker_category(name: &str) -> bool {
    public_category_role(name) == Some("worker")
}

/// Overlay preset name for any registered category, including internal ones.
pub fn overlay_preset_for(name: &str) -> Option<&'static str> {
    CategoryId::parse(name).map(CategoryId::overlay_preset)
}

pub(crate) fn categories_for_role(
    role: &str,
) -> impl Iterator<Item = &'static CategoryDefinition> + '_ {
    CATEGORIES
        .iter()
        .filter(move |category| category.role == role)
}

pub(crate) fn category_for_role(role: &str, name: &str) -> Option<&'static CategoryDefinition> {
    CategoryId::parse(name)
        .filter(|category| category.role() == role)
        .map(CategoryId::definition)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_worker_categories_preserve_order_and_have_selection_guidance() {
        let categories: Vec<_> = public_worker_categories().collect();
        assert_eq!(
            categories
                .iter()
                .map(|category| category.id.as_str())
                .collect::<Vec<_>>(),
            [
                "quick",
                "wide",
                "focused",
                "module-fix",
                "visual",
                "writing",
                "research"
            ]
        );
        for category in categories {
            assert!(
                !category.guidance.is_empty(),
                "{} needs guidance",
                category.id.as_str()
            );
            assert!(category_for_role("worker", category.id.as_str()).is_some());
        }
    }

    #[test]
    fn internal_categories_are_resolvable_but_never_publicly_delegatable() {
        for (name, role) in [
            ("conversation", "worker"),
            ("lesson", "worker"),
            ("lesson_review", "reviewer"),
            ("tool-execution", "reviewer"),
            ("intake", "orchestrator"),
        ] {
            let definition = category_for_role(role, name).expect("internal category exists");
            assert!(matches!(definition.delegation, Delegation::Internal));
            assert!(!is_public_worker_category(name));
            assert_eq!(public_category_role(name), None);
        }
        for name in ["", "unknown", "Quick", "lesson-review"] {
            assert!(!is_public_worker_category(name));
            assert_eq!(public_category_role(name), None);
        }
        assert!(category_for_role("worker", "lesson_review").is_none());
        assert!(category_for_role("reviewer", "lesson").is_none());
    }

    #[test]
    fn public_reviewer_categories_have_roles_and_do_not_enter_worker_projection() {
        let categories: Vec<_> = public_categories().collect();
        assert_eq!(categories.len(), 10);
        assert_eq!(
            categories[7..]
                .iter()
                .map(|category| (category.role, category.id.as_str()))
                .collect::<Vec<_>>(),
            [
                ("reviewer", "plan-review"),
                ("advisor", "requirements"),
                ("advisor", "optimization")
            ]
        );
        assert_eq!(public_category_role("plan-review"), Some("reviewer"));
        assert_eq!(public_category_role("requirements"), Some("advisor"));
        assert_eq!(public_category_role("optimization"), Some("advisor"));
        for category in categories {
            assert_eq!(
                public_category_role(category.id.as_str()),
                Some(category.role)
            );
            assert!(!category.guidance.is_empty());
            assert!(category_for_role(category.role, category.id.as_str()).is_some());
            if category.role == "reviewer" {
                assert!(!is_public_worker_category(category.id.as_str()));
            }
        }
    }

    #[test]
    fn settings_categories_include_shell_audits_and_learning_without_the_conversation() {
        let categories: Vec<_> = settings_categories().collect();
        assert_eq!(
            categories
                .iter()
                .filter(|category| category.role == "reviewer")
                .map(|category| category.id.as_str())
                .collect::<Vec<_>>(),
            ["plan-review", "tool-execution", "lesson_review"]
        );
        assert!(categories.iter().any(|c| c.id.as_str() == "lesson"));
        for category in categories {
            assert!(category_for_role(category.role, category.id.as_str()).is_some());
            assert_ne!(category.id.as_str(), "conversation");
        }
    }

    #[test]
    fn intake_not_public_not_settings_visible() {
        let intake = CategoryId::parse("intake").expect("registered");
        assert_eq!(intake.role(), "orchestrator");
        assert!(!intake.settings_visible());
        assert_eq!(intake.public_guidance(), None);
        assert!(public_categories().all(|category| category.id != intake));
        assert!(settings_categories().all(|category| category.id != intake));
    }

    #[test]
    fn canonical_ids_round_trip_and_overlay_presets_are_unique() {
        let mut names = std::collections::BTreeSet::new();
        let mut presets = std::collections::BTreeSet::new();
        for &id in CategoryId::ALL {
            assert_eq!(CategoryId::parse(id.as_str()), Some(id));
            assert_eq!(id.to_string(), id.as_str());
            let category = id.definition();
            assert!(
                names.insert(category.id.as_str()),
                "duplicate category {}",
                category.id.as_str()
            );
            assert!(
                presets.insert(category.overlay_preset),
                "duplicate category preset"
            );
            assert!(!category.overlay_body.is_empty());
            if matches!(category.delegation, Delegation::Public { .. }) {
                assert!(matches!(category.role, "worker" | "reviewer" | "advisor"));
            }
        }
        assert_eq!(CategoryId::LessonReview.as_str(), "lesson_review");
        assert_eq!(CategoryId::parse("lesson-review"), None);
        assert_eq!(CategoryId::parse("Quick"), None);
        assert_eq!(CategoryId::parse("unknown"), None);
    }
}
