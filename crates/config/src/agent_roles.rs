//! Ordered registry of agent roles: settings addresses, first-run routes and the
//! exact spellings `delegate` accepts. Order is part of model-facing schemas (delegate
//! target anyOf, setup proposal enum) and of the settings view; keep it stable.

use crate::agent_categories::{PublicCategory, public_categories};

/// One agent role as the lists derived from this registry see it. Tool permissions
/// are not recorded here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentRole {
    /// Name as a route, a category owner and an `agents` config key.
    pub key: &'static str,
    /// Settings address below `[agents]` (`worker`, `roles.planner`).
    pub address: &'static str,
    /// Listed by first-run routing and setup diagnostics.
    pub initial_route: bool,
    /// Exact, case-sensitive spellings `delegate` accepts: the key first, then legacy
    /// aliases. Empty: not a delegation target (root-only or internal role).
    pub delegate_spellings: &'static [&'static str],
}

const fn role(
    key: &'static str,
    address: &'static str,
    initial_route: bool,
    delegate_spellings: &'static [&'static str],
) -> AgentRole {
    AgentRole {
        key,
        address,
        initial_route,
        delegate_spellings,
    }
}

pub const ROLES: &[AgentRole] = &[
    // Root-only, never a delegate target (ADR 0044 §2).
    role("orchestrator", "orchestrator", true, &[]),
    role("explorer", "explorer", true, &["explorer"]),
    role("worker", "worker", true, &["worker"]),
    role("reviewer", "reviewer", true, &["reviewer"]),
    role(
        "web_researcher",
        "roles.web_researcher",
        true,
        &["web_researcher"],
    ),
    role("planner", "roles.planner", true, &["planner"]),
    role("advisor", "roles.advisor", true, &["advisor", "oracle"]),
    role(
        "multimodal_looker",
        "roles.multimodal_looker",
        true,
        &["multimodal_looker", "multimodallooker"],
    ),
    role("evaluator", "roles.evaluator", true, &["evaluator"]),
    role("compactor", "roles.compactor", false, &[]),
    role("image_generator", "roles.image_generator", false, &[]),
];

/// A spelling `delegate` accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelegateSpelling {
    pub name: &'static str,
    /// Canonical key of the role it names.
    pub role: &'static str,
}

impl DelegateSpelling {
    /// Public categories this spelling selects (those owned by its canonical role).
    pub fn public_categories(self) -> impl Iterator<Item = PublicCategory> {
        public_categories().filter(move |category| category.role == self.role)
    }
}

/// Roles that can be delegated to, in registry order.
pub fn delegable_roles() -> impl Iterator<Item = &'static AgentRole> {
    ROLES
        .iter()
        .filter(|entry| !entry.delegate_spellings.is_empty())
}

/// Every accepted delegate spelling, in schema order.
pub fn delegate_spellings() -> impl Iterator<Item = DelegateSpelling> {
    delegable_roles().flat_map(|entry| {
        entry
            .delegate_spellings
            .iter()
            .map(|&name| DelegateSpelling {
                name,
                role: entry.key,
            })
    })
}

/// The delegate spelling that is exactly `name`.
pub fn delegate_spelling(name: &str) -> Option<DelegateSpelling> {
    delegate_spellings().find(|spelling| spelling.name == name)
}

/// The role at the settings address `address`.
pub fn role_by_address(address: &str) -> Option<&'static AgentRole> {
    ROLES.iter().find(|entry| entry.address == address)
}

pub const INITIAL_ROLE_COUNT: usize = {
    let mut count = 0;
    let mut index = 0;
    while index < ROLES.len() {
        if ROLES[index].initial_route {
            count += 1;
        }
        index += 1;
    }
    count
};

/// Keys of the roles first-run routing and setup diagnostics list.
pub const INITIAL_ROLES: [&str; INITIAL_ROLE_COUNT] = {
    let mut keys = [""; INITIAL_ROLE_COUNT];
    let mut next = 0;
    let mut index = 0;
    while index < ROLES.len() {
        if ROLES[index].initial_route {
            keys[next] = ROLES[index].key;
            next += 1;
        }
        index += 1;
    }
    keys
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_categories::settings_categories;
    use std::collections::BTreeSet;

    #[test]
    fn settings_addresses_and_keys_keep_their_order() {
        let listed: Vec<_> = ROLES
            .iter()
            .map(|entry| (entry.address, entry.key))
            .collect();
        assert_eq!(
            listed,
            [
                ("orchestrator", "orchestrator"),
                ("explorer", "explorer"),
                ("worker", "worker"),
                ("reviewer", "reviewer"),
                ("roles.web_researcher", "web_researcher"),
                ("roles.planner", "planner"),
                ("roles.advisor", "advisor"),
                ("roles.multimodal_looker", "multimodal_looker"),
                ("roles.evaluator", "evaluator"),
                ("roles.compactor", "compactor"),
                ("roles.image_generator", "image_generator"),
            ]
        );
        for entry in ROLES {
            assert_eq!(role_by_address(entry.address), Some(entry));
        }
        assert_eq!(role_by_address("roles.unknown"), None);
    }

    #[test]
    fn initial_roles_keep_their_order() {
        assert_eq!(
            INITIAL_ROLES,
            [
                "orchestrator",
                "explorer",
                "worker",
                "reviewer",
                "web_researcher",
                "planner",
                "advisor",
                "multimodal_looker",
                "evaluator",
            ]
        );
    }

    #[test]
    fn delegate_spellings_keep_their_order_and_canonical_role() {
        let listed: Vec<_> = delegate_spellings()
            .map(|spelling| (spelling.name, spelling.role))
            .collect();
        assert_eq!(
            listed,
            [
                ("explorer", "explorer"),
                ("worker", "worker"),
                ("reviewer", "reviewer"),
                ("web_researcher", "web_researcher"),
                ("planner", "planner"),
                ("advisor", "advisor"),
                ("oracle", "advisor"),
                ("multimodal_looker", "multimodal_looker"),
                ("multimodallooker", "multimodal_looker"),
                ("evaluator", "evaluator"),
            ]
        );
    }

    #[test]
    fn delegate_spelling_matches_exactly() {
        for spelling in delegate_spellings() {
            assert_eq!(delegate_spelling(spelling.name), Some(spelling));
        }
        for name in [
            "Worker",
            "PLANNER",
            "webresearcher",
            "WebResearcher",
            "Oracle",
            "MultimodalLooker",
            "orchestrator",
            "Orchestrator",
            "compactor",
            "image_generator",
            "unknown",
            "",
        ] {
            assert_eq!(delegate_spelling(name), None, "{name}");
        }
    }

    #[test]
    fn registry_is_consistent_with_the_category_registry() {
        fn unique<'a>(values: impl Iterator<Item = &'a str>) -> bool {
            let mut seen = BTreeSet::new();
            values.into_iter().all(|value| seen.insert(value))
        }
        assert!(unique(ROLES.iter().map(|entry| entry.key)));
        assert!(unique(ROLES.iter().map(|entry| entry.address)));
        assert!(unique(delegate_spellings().map(|spelling| spelling.name)));
        for entry in delegable_roles() {
            assert_eq!(entry.delegate_spellings[0], entry.key);
        }
        let is_key = |role: &str| ROLES.iter().any(|entry| entry.key == role);
        assert!(public_categories().all(|category| is_key(category.role)));
        assert!(settings_categories().all(|category| is_key(category.role)));
        assert!(
            public_categories()
                .all(|category| delegable_roles().any(|entry| entry.key == category.role))
        );
        for internal in ["orchestrator", "compactor", "image_generator"] {
            assert!(delegable_roles().all(|entry| entry.key != internal));
        }
        for spelling in delegate_spellings() {
            let categories: Vec<_> = spelling
                .public_categories()
                .map(|category| category.id.as_str())
                .collect();
            let expected: &[&str] = match spelling.name {
                "worker" => &[
                    "quick",
                    "wide",
                    "focused",
                    "module-fix",
                    "visual",
                    "writing",
                    "research",
                ],
                "reviewer" => &["plan-review"],
                "advisor" | "oracle" => &["requirements", "optimization"],
                _ => &[],
            };
            assert_eq!(categories, expected, "{}", spelling.name);
        }
    }
}
