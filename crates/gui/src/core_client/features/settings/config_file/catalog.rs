//! What the Config file editor may offer: the tables and keys of the settings file and the
//! finite values some of them take.
//!
//! The catalog is generated from the settings schema (`cargo run -p config --example
//! dump_editor_catalog`, checked by the `config` tests) and shipped with the GUI, which does
//! not depend on `config`. It is read once, when the first completion asks for it.
use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::Deserialize;

const BUNDLED: &str = include_str!("../../../../../assets/config-editor-catalog.json");

/// Arrays inside arrays are followed only this far.
const MAX_ARRAY_DEPTH: usize = 8;

#[derive(Deserialize)]
struct Raw {
    root: usize,
    nodes: Vec<Node>,
}

#[derive(Default, Deserialize)]
struct Node {
    /// Children with a fixed name.
    #[serde(default)]
    keys: BTreeMap<String, usize>,
    /// The child of any other name (`providers.<name>`); never offered as a name.
    any: Option<usize>,
    /// The element of an array.
    item: Option<usize>,
    /// The strings the value may be.
    #[serde(default)]
    strings: Vec<String>,
    #[serde(default, rename = "bool")]
    boolean: bool,
}

/// A place in the catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NodeId(usize);

pub(super) struct Catalog {
    root: usize,
    nodes: Vec<Node>,
}

/// The finite values a setting takes.
pub(super) struct Values<'a> {
    pub strings: &'a [String],
    pub boolean: bool,
}

impl Catalog {
    /// The catalog shipped with the GUI. A broken one (a build mistake the tests catch)
    /// offers nothing instead of failing the editor.
    pub(super) fn bundled() -> &'static Self {
        static CATALOG: OnceLock<Catalog> = OnceLock::new();
        CATALOG.get_or_init(|| Self::parse(BUNDLED).unwrap_or_else(Self::empty))
    }

    pub(super) fn parse(json: &str) -> Option<Self> {
        let raw: Raw = serde_json::from_str(json).ok()?;
        (raw.root < raw.nodes.len()).then_some(Self {
            root: raw.root,
            nodes: raw.nodes,
        })
    }

    fn empty() -> Self {
        Self {
            root: 0,
            nodes: vec![Node::default()],
        }
    }

    pub(super) fn root(&self) -> NodeId {
        NodeId(self.root)
    }

    fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id.0)
    }

    /// The element type when `id` is an array, so a table path goes through `[[array]]`
    /// headers as through `[table]` ones.
    fn element(&self, mut id: NodeId) -> NodeId {
        for _ in 0..MAX_ARRAY_DEPTH {
            match self.node(id).and_then(|node| node.item) {
                Some(item) if item < self.nodes.len() => id = NodeId(item),
                _ => break,
            }
        }
        id
    }

    /// The child called `name` (or the one for any name), looking into array elements.
    pub(super) fn child(&self, id: NodeId, name: &str) -> Option<NodeId> {
        let node = self.node(self.element(id))?;
        node.keys
            .get(name)
            .copied()
            .or(node.any)
            .filter(|child| *child < self.nodes.len())
            .map(NodeId)
    }

    /// Follows `path` from `id`.
    pub(super) fn descend<S: AsRef<str>>(&self, id: NodeId, path: &[S]) -> Option<NodeId> {
        path.iter()
            .try_fold(id, |at, name| self.child(at, name.as_ref()))
    }

    /// The names the table at `id` is known to have, as `(name, is it a table)`.
    pub(super) fn names(&self, id: NodeId) -> Vec<(&str, bool)> {
        let Some(node) = self.node(self.element(id)) else {
            return Vec::new();
        };
        node.keys
            .iter()
            .map(|(name, child)| (name.as_str(), self.is_table(NodeId(*child))))
            .collect()
    }

    /// Whether `id` holds named or arbitrary-named children, which `[header]`s can open.
    pub(super) fn is_table(&self, id: NodeId) -> bool {
        self.node(self.element(id))
            .is_some_and(|node| !node.keys.is_empty() || node.any.is_some())
    }

    /// The finite values at `id`; none for an array, whose elements are the values.
    pub(super) fn values(&self, id: NodeId) -> Option<Values<'_>> {
        let node = self.node(id)?;
        if node.item.is_some() || (node.strings.is_empty() && !node.boolean) {
            return None;
        }
        Some(Values {
            strings: &node.strings,
            boolean: node.boolean,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(catalog: &Catalog, path: &[&str]) -> Vec<String> {
        let node = catalog.descend(catalog.root(), path).expect("path");
        catalog
            .names(node)
            .into_iter()
            .map(|(name, _)| name.to_owned())
            .collect()
    }

    #[test]
    fn the_bundled_catalog_loads_and_knows_the_settings_file() {
        let catalog = Catalog::bundled();
        let root = names(catalog, &[]);
        assert!(root.contains(&"diagnostics".to_owned()), "{root:?}");
        assert_eq!(
            names(catalog, &["diagnostics"]),
            [
                "log_dir",
                "log_level",
                "persistence",
                "retain_terminal_task_progress"
            ]
        );
    }

    #[test]
    fn arbitrary_names_and_arrays_are_walked_but_not_offered() {
        let catalog = Catalog::bundled();
        assert!(names(catalog, &["providers"]).is_empty());
        assert!(names(catalog, &["providers", "lab.one"]).contains(&"api_protocol".to_owned()));
        assert_eq!(
            names(catalog, &["routing", "routes", "fast"]),
            ["auto", "daybreak", "model", "profile", "speed"]
        );
    }

    #[test]
    fn restart_targets_are_not_offered_but_the_timeouts_are() {
        let catalog = Catalog::bundled();
        assert_eq!(
            names(catalog, &["core", "restart"]),
            ["timeout_secs", "update_hold_secs"]
        );
        assert!(
            catalog
                .descend(catalog.root(), &["core", "restart", "targets"])
                .is_none()
        );
    }

    #[test]
    fn only_booleans_and_enumerated_strings_are_values() {
        let catalog = Catalog::bundled();
        let at = |path: &[&str]| catalog.descend(catalog.root(), path).unwrap();
        let persistence = catalog.values(at(&["diagnostics", "persistence"])).unwrap();
        assert_eq!(persistence.strings, ["off", "warnings", "all"]);
        assert!(!persistence.boolean);
        assert!(catalog.values(at(&["metrics", "enabled"])).unwrap().boolean);
        assert!(catalog.values(at(&["diagnostics", "log_level"])).is_none());
        assert!(
            catalog
                .values(at(&["routing", "routes", "fast", "model"]))
                .is_none()
        );
        assert!(
            catalog
                .values(at(&["providers", "x", "excluded_models"]))
                .is_none()
        );
    }

    #[test]
    fn a_broken_catalog_offers_nothing() {
        assert!(Catalog::parse("not json").is_none());
        assert!(Catalog::parse("{\"root\":3,\"nodes\":[{}]}").is_none());
        let catalog = Catalog::empty();
        assert!(catalog.names(catalog.root()).is_empty());
    }
}
