//! `[federation]` section (ADR 0050): whether this core serves federation peers, and the
//! clusters a local core may start lanes in.
//!
//! A trusted section: only the default and user layers set it, so a project file or an
//! environment variable cannot make a core accept a peer or register a cluster.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ConfigError;

/// A registered cluster: the unit the user approves is `(kube_context, namespace)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FederationCluster {
    pub name: String,
    pub kind: FederationClusterKind,
    /// Required for `kubectl`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kube_context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// A workload locator such as `statefulset/evorch-core`; never part of the registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// Where the remote core's config lives, passed as `--config-dir`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_config_dir: Option<String>,
    /// For `local` (tests): the config dir of the core to relay to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_config_dir: Option<String>,
    #[serde(default)]
    pub projects: Vec<FederationProject>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FederationClusterKind {
    Kubectl,
    /// A core on this machine; for tests. It proves nothing about kubectl or a pod's isolation.
    Local,
}

/// A local project mapped to a project registered on the cluster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FederationProject {
    pub local: String,
    /// The project id on the cluster core.
    pub remote: String,
    /// New lanes of this local project start in this cluster unless a thread overrides it.
    #[serde(default)]
    pub default: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FederationConfig {
    /// Serve `federation.v1` to a relay. Off by default; every handler checks it again.
    pub accept_peers: bool,
    pub clusters: Vec<FederationCluster>,
}

impl FederationConfig {
    /// A registration names one `(kube_context, namespace)` for one cluster, and a local
    /// project has at most one default cluster.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |reason: &str| crate::save::invalid_field("federation.clusters", reason);
        let mut names = BTreeSet::new();
        let mut registrations = BTreeSet::new();
        let mut defaults = BTreeSet::new();
        for cluster in &self.clusters {
            if cluster.name.trim().is_empty() || !names.insert(cluster.name.as_str()) {
                return Err(invalid("cluster names must be unique and non-empty"));
            }
            if cluster.kind == FederationClusterKind::Kubectl {
                let (Some(context), Some(namespace), Some(_)) = (
                    cluster.kube_context.as_deref().filter(|v| !v.is_empty()),
                    cluster.namespace.as_deref().filter(|v| !v.is_empty()),
                    cluster.target.as_deref().filter(|v| !v.is_empty()),
                ) else {
                    return Err(invalid(
                        "a kubectl cluster needs kube_context, namespace and target",
                    ));
                };
                if !registrations.insert((context, namespace)) {
                    return Err(invalid(
                        "one (kube_context, namespace) cannot be registered twice",
                    ));
                }
            } else if cluster.local_config_dir.is_none() {
                return Err(invalid("a local cluster needs local_config_dir"));
            }
            for project in &cluster.projects {
                if project.default && !defaults.insert(project.local.as_str()) {
                    return Err(invalid("a local project has at most one default cluster"));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kubectl(
        name: &str,
        context: &str,
        target: &str,
        projects: Vec<FederationProject>,
    ) -> FederationCluster {
        FederationCluster {
            name: name.into(),
            kind: FederationClusterKind::Kubectl,
            kube_context: Some(context.into()),
            namespace: Some("evorch".into()),
            target: Some(target.into()),
            container: None,
            remote_config_dir: None,
            local_config_dir: None,
            projects,
        }
    }

    fn project(local: &str, default: bool) -> FederationProject {
        FederationProject {
            local: local.into(),
            remote: "p".into(),
            default,
        }
    }

    // Given: clusters in a federation config
    // When: it is validated
    // Then: a federation accepts no peer by default, and a registration that would reach two
    //       different cores, an incomplete kubectl cluster or two default clusters for one
    //       project is refused before anything runs
    #[test]
    fn a_registration_names_one_core_and_one_default_per_project() {
        assert!(!FederationConfig::default().accept_peers);
        let ok = FederationConfig {
            accept_peers: false,
            clusters: vec![
                kubectl("a", "ctx-a", "statefulset/core", vec![project("/p", true)]),
                kubectl("b", "ctx-b", "statefulset/core", vec![project("/p", false)]),
            ],
        };
        ok.validate().unwrap();

        let same_registration = FederationConfig {
            accept_peers: false,
            clusters: vec![
                kubectl("a", "ctx", "statefulset/one", vec![]),
                kubectl("b", "ctx", "statefulset/two", vec![]),
            ],
        };
        assert!(same_registration.validate().is_err());

        let two_defaults = FederationConfig {
            accept_peers: false,
            clusters: vec![
                kubectl("a", "ctx-a", "statefulset/core", vec![project("/p", true)]),
                kubectl("b", "ctx-b", "statefulset/core", vec![project("/p", true)]),
            ],
        };
        assert!(two_defaults.validate().is_err());

        let mut incomplete = kubectl("a", "ctx", "x", vec![]);
        incomplete.target = None;
        let config = FederationConfig {
            accept_peers: false,
            clusters: vec![incomplete],
        };
        assert!(config.validate().is_err());
    }
}
