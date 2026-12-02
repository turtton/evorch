//! Run-owned evidence of rule bodies actually appended to the current history.
use super::{
    render::{RenderCoverage, RenderItem, render_items},
    types::{ResolvedRule, RuleScope},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Coverage {
    Full,
    Truncated,
    /// This location was told that its body is the one of `Injection::reference_of`.
    Reference,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Injection {
    fingerprint: String,
    coverage: Coverage,
    scope: RuleScope,
    /// The heading under which the history shows this path, as rendered.
    rel_path: String,
    /// The canonical path whose Full body a `Reference` points to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reference_of: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct ProjectRuleInjections(BTreeMap<String, Injection>);

pub(crate) struct PreparedRuleInjection {
    pub text: String,
    records: Vec<(String, Injection)>,
}

impl ProjectRuleInjections {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn forget_history(&mut self) {
        self.0.clear();
    }
    /// Call only in the synchronous interval that appends the prepared text.
    pub fn commit(&mut self, prepared: PreparedRuleInjection) {
        self.0.extend(prepared.records);
    }
}

/// How a rule that still needs saying is rendered.
enum Plan {
    Body,
    /// Points to a Full body already in the history: (canonical path, heading).
    History(String, String),
    /// Points to the same body rendered in this very message, at that index.
    Batch(usize),
}

pub(super) fn prepare(
    rules: Vec<ResolvedRule>,
    markers: Vec<String>,
    budget: u64,
    injected: &ProjectRuleInjections,
) -> Option<PreparedRuleInjection> {
    // Fingerprints of every candidate of this batch, before anything is filtered.
    let fingerprints: BTreeMap<_, _> = rules
        .iter()
        .map(|r| {
            (
                r.source.canonical_path.clone(),
                format!("{:x}", Sha256::digest(r.body.as_bytes())),
            )
        })
        .collect();
    let own = |path: &Path| path.to_str().and_then(|p| injected.0.get(p));
    // A Full body of `fingerprint` at `path` still stands as the latest word for that
    // path only if this batch does not bring another version of it.
    let full_evidence = |path: &str, fingerprint: &str| {
        injected
            .0
            .get(path)
            .is_some_and(|i| i.coverage == Coverage::Full && i.fingerprint == fingerprint)
            && fingerprints
                .get(Path::new(path))
                .is_none_or(|current| current == fingerprint)
    };
    // A canonical path owns identity; traversal-dependent display aliases must
    // not turn the same body into alternating versions.
    let said = |rule: &ResolvedRule| {
        let fingerprint = &fingerprints[&rule.source.canonical_path];
        own(&rule.source.canonical_path).is_some_and(|i| {
            i.fingerprint == *fingerprint
                && match i.coverage {
                    Coverage::Full => true,
                    Coverage::Truncated => false,
                    Coverage::Reference => i
                        .reference_of
                        .as_deref()
                        .is_some_and(|target| full_evidence(target, fingerprint)),
                }
        })
    };
    let pending: Vec<_> = rules.into_iter().filter(|r| !said(r)).collect();
    // A path whose recorded body differs is a new version of that path: it is told
    // in full like any changed rule, even when another path holds the same body.
    let versioned: Vec<bool> = pending
        .iter()
        .map(|rule| {
            own(&rule.source.canonical_path)
                .is_some_and(|i| i.fingerprint != fingerprints[&rule.source.canonical_path])
        })
        .collect();
    let in_history: Vec<Option<(String, String)>> = pending
        .iter()
        .zip(&versioned)
        .map(|(rule, &versioned)| {
            if versioned {
                return None;
            }
            let fingerprint = &fingerprints[&rule.source.canonical_path];
            injected
                .0
                .iter()
                .find(|(path, i)| i.scope == rule.source.scope && full_evidence(path, fingerprint))
                .map(|(path, i)| (path.clone(), i.rel_path.clone()))
        })
        .collect();
    // Non-UTF-8 paths cannot be recorded, hence cannot be pointed to.
    let groupable =
        |i: usize| in_history[i].is_none() && pending[i].source.canonical_path.to_str().is_some();
    let plans: Vec<Plan> = (0..pending.len())
        .map(|i| {
            if let Some((path, heading)) = &in_history[i] {
                return Plan::History(path.clone(), heading.clone());
            }
            if versioned[i] || !groupable(i) {
                return Plan::Body;
            }
            let key = |j: usize| {
                (
                    &fingerprints[&pending[j].source.canonical_path],
                    pending[j].source.scope,
                )
            };
            // The last of equal bodies renders, like the deepest rule survives a
            // tight budget.
            match (i + 1..pending.len())
                .rev()
                .find(|&j| groupable(j) && key(j) == key(i))
            {
                Some(rep) => Plan::Batch(rep),
                None => Plan::Body,
            }
        })
        .collect();
    let mut identity = BTreeMap::new();
    let mut targets = BTreeMap::new();
    for (rule, plan) in pending.iter().zip(&plans) {
        let canonical = rule.source.canonical_path.clone();
        identity.insert(
            canonical.clone(),
            (rule.source.scope, rule.source.rel_path.clone()),
        );
        match plan {
            Plan::Body => {}
            Plan::History(path, _) => {
                targets.insert(canonical, path.clone());
            }
            Plan::Batch(rep) => {
                if let Some(path) = pending[*rep].source.canonical_path.to_str() {
                    targets.insert(canonical, path.to_owned());
                }
            }
        }
    }
    let batch_headings: Vec<String> = pending.iter().map(|r| r.source.rel_path.clone()).collect();
    let items: Vec<_> = pending
        .into_iter()
        .zip(plans)
        .map(|(rule, plan)| match plan {
            Plan::Body => RenderItem::Rule(rule),
            Plan::History(_, heading) => RenderItem::Reference {
                rule,
                target_rel_path: heading,
            },
            Plan::Batch(rep) => RenderItem::Reference {
                rule,
                target_rel_path: batch_headings[rep].clone(),
            },
        })
        .collect();
    let mut rendered = render_items("[project-rules]", items, budget);
    rendered.sections.retain(|s| {
        s.coverage != RenderCoverage::Truncated
            || !own(&s.canonical_path).is_some_and(|i| {
                i.coverage == Coverage::Truncated
                    && i.fingerprint == fingerprints[&s.canonical_path]
            })
    });
    let records = rendered
        .sections
        .iter()
        .filter_map(|s| {
            let (coverage, reference_of) = match s.coverage {
                RenderCoverage::Full => (Coverage::Full, None),
                RenderCoverage::Truncated => (Coverage::Truncated, None),
                RenderCoverage::Reference => (
                    Coverage::Reference,
                    Some(targets.get(&s.canonical_path)?.clone()),
                ),
                RenderCoverage::Omitted => return None,
            };
            // Path's serde representation requires UTF-8. Such rules still render,
            // but cannot make a later snapshot fail merely by being encountered.
            let path = s.canonical_path.to_str()?.to_owned();
            let (scope, rel_path) = identity[&s.canonical_path].clone();
            Some((
                path,
                Injection {
                    fingerprint: fingerprints[&s.canonical_path].clone(),
                    coverage,
                    scope,
                    rel_path,
                    reference_of,
                },
            ))
        })
        .collect();
    let mut text = rendered.text();
    let mut seen = HashSet::new();
    let markers = markers
        .into_iter()
        .filter(|m| seen.insert(m.clone()))
        .collect::<Vec<_>>();
    if !markers.is_empty() {
        if text.is_empty() {
            text.push_str("[project-rules]");
        }
        text.push('\n');
        text.push_str(&markers.join("\n"));
    }
    (!text.is_empty()).then_some(PreparedRuleInjection { text, records })
}

#[cfg(test)]
mod tests;
