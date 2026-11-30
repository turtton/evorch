use std::collections::{BTreeSet, HashMap};

use secret_guard::{SecretRedactor, quote_redacted};
use serde_json::Value;

mod diff;

pub use diff::diff;

pub const MAX_SNAPSHOT_LINES: usize = 800;

const TRANSPARENT_ROLES: &[&str] = &[
    "none",
    "generic",
    "InlineTextBox",
    "LineBreak",
    "presentation",
    "LabelText",
];
const STATES: &[&str] = &[
    "checked", "selected", "expanded", "disabled", "focused", "modal", "required", "readonly",
];

/// An outline of the accessibility tree. `refs` holds the backend DOM node
/// ids that the text exposes as `ref=e<id>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub text: String,
    pub refs: BTreeSet<i64>,
    /// What the secret guard changed in the lines `text` shows.
    pub redaction: Redaction,
}

/// What the secret guard did to the page text an outline shows. Names and
/// values are redacted while they are still decoded, before they are quoted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Redaction {
    /// Something was replaced, or left out altogether.
    pub changed: bool,
    /// A value could not be made safe and was left out.
    pub omitted: bool,
}

impl Redaction {
    pub(crate) fn merge(&mut self, other: Self) {
        self.changed |= other.changed;
        self.omitted |= other.omitted;
    }
}

/// One line of an outline.
#[derive(Clone, PartialEq, Eq)]
pub struct Line {
    pub depth: usize,
    /// The line without its indentation, as it is shown.
    pub text: String,
    /// The backend DOM node, which names the line across outlines.
    pub node: Option<i64>,
    /// The line before redaction. Outlines are compared by it, so a changed
    /// credential still counts as a change; it is never shown.
    source: String,
    redaction: Redaction,
}

impl Line {
    pub fn new(depth: usize, text: impl Into<String>, node: Option<i64>) -> Self {
        let text = text.into();
        Self {
            depth,
            source: text.clone(),
            text,
            node,
            redaction: Redaction::default(),
        }
    }
}

impl std::fmt::Debug for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Line")
            .field("depth", &self.depth)
            .field("text", &self.text)
            .field("node", &self.node)
            .finish_non_exhaustive()
    }
}

/// Every line of an outline, before any is cut, and every ref in it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tree {
    pub lines: Vec<Line>,
    pub refs: BTreeSet<i64>,
}

/// Reads `Accessibility.getFullAXTree` nodes into outline lines. One redactor
/// serves the whole tree.
pub fn tree(nodes: &[Value]) -> Tree {
    tree_with(nodes, &SecretRedactor::from_env())
}

/// [`tree`] with the given redactor.
pub fn tree_with(nodes: &[Value], redactor: &SecretRedactor) -> Tree {
    read(nodes, Some(redactor))
}

/// The refs of the outline of `nodes`, which need no redaction.
pub fn refs(nodes: &[Value]) -> BTreeSet<i64> {
    read(nodes, None).refs
}

fn read(nodes: &[Value], redactor: Option<&SecretRedactor>) -> Tree {
    let by_id: HashMap<&str, &Value> = nodes
        .iter()
        .filter_map(|node| Some((node.get("nodeId")?.as_str()?, node)))
        .collect();
    let mut out = Tree::default();
    for root in nodes.iter().filter(|node| node.get("parentId").is_none()) {
        walk(root, &by_id, 0, "", redactor, &mut out);
    }
    out
}

/// Renders `Accessibility.getFullAXTree` nodes.
pub fn render(nodes: &[Value]) -> Snapshot {
    let tree = tree(nodes);
    Snapshot {
        text: text(&tree.lines),
        redaction: redaction(&tree.lines),
        refs: tree.refs,
    }
}

/// What redaction changed in the lines [`text`] shows of `lines`.
pub fn redaction(lines: &[Line]) -> Redaction {
    let mut total = Redaction::default();
    for line in lines.iter().take(MAX_SNAPSHOT_LINES) {
        total.merge(line.redaction);
    }
    total
}

/// Indents `lines` into outline text, cut at [`MAX_SNAPSHOT_LINES`].
pub fn text(lines: &[Line]) -> String {
    let mut text = lines
        .iter()
        .take(MAX_SNAPSHOT_LINES)
        .fold(String::new(), |mut text, line| {
            text.push_str(&"  ".repeat(line.depth));
            text.push_str(&line.text);
            text.push('\n');
            text
        });
    if lines.len() > MAX_SNAPSHOT_LINES {
        text.push_str(&format!(
            "[snapshot truncated: {} more lines; scroll, or pass a ref and depth to browser_snapshot]\n",
            lines.len() - MAX_SNAPSHOT_LINES
        ));
    }
    text
}

/// The lines under the element `root` (the whole outline with `None`), at
/// most `depth` levels below it. Cut levels are summed up in one line, so
/// the reader knows to look closer. `None` when `root` is not in the outline.
pub fn scope(lines: &[Line], root: Option<i64>, depth: Option<usize>) -> Option<Vec<Line>> {
    let (subtree, base) = match root {
        Some(root) => {
            let start = lines.iter().position(|line| line.node == Some(root))?;
            let base = lines[start].depth;
            let end = lines[start + 1..]
                .iter()
                .position(|line| line.depth <= base)
                .map_or(lines.len(), |offset| start + 1 + offset);
            (&lines[start..end], base)
        }
        None => (lines, 0),
    };
    let limit = depth.unwrap_or(usize::MAX);
    let mut scoped = Vec::new();
    let mut hidden = 0;
    for line in subtree {
        let level = line.depth - base;
        if level > limit {
            hidden += 1;
            continue;
        }
        push_hidden(&mut scoped, &mut hidden, limit);
        scoped.push(Line {
            depth: level,
            ..line.clone()
        });
    }
    push_hidden(&mut scoped, &mut hidden, limit);
    Some(scoped)
}

fn push_hidden(scoped: &mut Vec<Line>, hidden: &mut usize, limit: usize) {
    if *hidden > 0 {
        scoped.push(Line::new(
            limit + 1,
            format!("- … {hidden} more lines deeper; pass the ref above to browser_snapshot"),
            None,
        ));
        *hidden = 0;
    }
}

fn walk(
    node: &Value,
    by_id: &HashMap<&str, &Value>,
    depth: usize,
    parent_name: &str,
    redactor: Option<&SecretRedactor>,
    out: &mut Tree,
) {
    let role = ax_string(node.get("role"));
    let name = ax_string(node.get("name"));
    let ignored = node.get("ignored").and_then(Value::as_bool) == Some(true);
    let transparent = ignored || TRANSPARENT_ROLES.contains(&role.as_str());
    let redundant_text = role == "StaticText" && (name.trim().is_empty() || parent_name == name);
    let emitted = !transparent && !redundant_text;
    if emitted {
        let backend = node.get("backendDOMNodeId").and_then(Value::as_i64);
        let source = describe(node, &role, &name, backend, &mut |text| format!("{text:?}"));
        let (text, redaction) = match redactor {
            Some(redactor) => {
                let mut redaction = Redaction::default();
                let text = describe(node, &role, &name, backend, &mut |text| {
                    let safe = quote_redacted(redactor, text);
                    redaction.merge(Redaction {
                        changed: safe.replacements > 0 || safe.omitted,
                        omitted: safe.omitted,
                    });
                    safe.text
                });
                (text, redaction)
            }
            None => (source.clone(), Redaction::default()),
        };
        out.lines.push(Line {
            depth,
            text,
            node: backend,
            source,
            redaction,
        });
        if role != "StaticText"
            && let Some(backend) = backend
        {
            out.refs.insert(backend);
        }
    }
    let (depth, parent_name) = if emitted {
        (depth + 1, name.as_str())
    } else {
        (depth, parent_name)
    };
    for child in node
        .get("childIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if let Some(child) = by_id.get(child) {
            walk(child, by_id, depth, parent_name, redactor, out);
        }
    }
}

/// One outline line. `quote` turns the page's decoded names and values into
/// the quoted text the line holds.
fn describe(
    node: &Value,
    role: &str,
    name: &str,
    backend: Option<i64>,
    quote: &mut dyn FnMut(&str) -> String,
) -> String {
    let mut line = match (role, name.is_empty()) {
        ("StaticText", _) => format!("- text {}", quote(name)),
        (_, true) => format!("- {role}"),
        (_, false) => format!("- {role} {}", quote(name)),
    };
    let value = ax_string(node.get("value"));
    if !value.is_empty() {
        line.push_str(&format!(" value={}", quote(&value)));
    }
    for property in node
        .get("properties")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(label) = property
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| STATES.contains(name))
        else {
            continue;
        };
        let state = ax_string(property.get("value"));
        if !state.is_empty() && state != "false" {
            line.push_str(&format!(" [{label}={state}]"));
        }
    }
    if role != "StaticText"
        && let Some(backend) = backend
    {
        line.push_str(&format!(" [ref=e{backend}]"));
    }
    line
}

/// Whether an element the outline can show has `text` in its name or value.
pub fn mentions(nodes: &[Value], text: &str) -> bool {
    nodes
        .iter()
        .filter(|node| node.get("ignored").and_then(Value::as_bool) != Some(true))
        .any(|node| {
            ax_string(node.get("name")).contains(text)
                || ax_string(node.get("value")).contains(text)
        })
}

fn ax_string(value: Option<&Value>) -> String {
    match value.and_then(|value| value.get("value")) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn node(id: &str, parent: Option<&str>, role: &str, name: &str, children: &[&str]) -> Value {
        let mut node = json!({
            "nodeId": id,
            "ignored": false,
            "role": {"type": "role", "value": role},
            "name": {"type": "computedString", "value": name},
            "childIds": children,
            "backendDOMNodeId": id.parse::<i64>().unwrap() + 100,
        });
        if let Some(parent) = parent {
            node["parentId"] = json!(parent);
        }
        node
    }

    #[test]
    fn outline_collapses_wrappers_and_exposes_refs_with_state() {
        let mut nodes = vec![
            node("1", None, "RootWebArea", "Shop", &["2", "6"]),
            node("2", Some("1"), "generic", "", &["3", "4"]),
            node("3", Some("2"), "button", "Buy", &["5"]),
            node("4", Some("2"), "textbox", "Email", &[]),
            node("5", Some("3"), "StaticText", "Buy", &[]),
            node("6", Some("1"), "StaticText", "Total 3", &[]),
        ];
        nodes[2]["properties"] = json!([
            {"name": "disabled", "value": {"type": "boolean", "value": true}},
            {"name": "focusable", "value": {"type": "boolean", "value": true}},
        ]);
        nodes[3]["value"] = json!({"type": "string", "value": "a@b.test"});
        nodes[1]["ignored"] = json!(true);

        let snapshot = render(&nodes);

        assert_eq!(
            snapshot.text,
            "- RootWebArea \"Shop\" [ref=e101]\n  - button \"Buy\" [disabled=true] [ref=e103]\n  - textbox \"Email\" value=\"a@b.test\" [ref=e104]\n  - text \"Total 3\"\n"
        );
        assert_eq!(snapshot.refs, BTreeSet::from([101, 103, 104]));
    }

    #[test]
    fn scopes_start_at_a_ref_and_sum_up_the_levels_they_cut() {
        // Given: a page with two sections of two lines each.
        let line = |depth, text: &str, node| Line::new(depth, text, Some(node));
        let lines = vec![
            line(0, "- main [ref=e1]", 1),
            line(1, "- region \"A\" [ref=e2]", 2),
            line(2, "- link \"A1\" [ref=e3]", 3),
            line(2, "- link \"A2\" [ref=e4]", 4),
            line(1, "- region \"B\" [ref=e5]", 5),
            line(2, "- link \"B1\" [ref=e6]", 6),
        ];

        // When: the agent reads one level of the page, then one section.
        let shallow = text(&scope(&lines, None, Some(1)).unwrap());
        let section = text(&scope(&lines, Some(2), None).unwrap());

        // Then: cut levels are counted under their holder; a section is
        // re-indented from its own element.
        let more = "more lines deeper; pass the ref above to browser_snapshot";
        assert_eq!(
            shallow,
            format!(
                "- main [ref=e1]\n  - region \"A\" [ref=e2]\n    - … 2 {more}\n  - region \"B\" [ref=e5]\n    - … 1 {more}\n"
            )
        );
        assert_eq!(
            section,
            "- region \"A\" [ref=e2]\n  - link \"A1\" [ref=e3]\n  - link \"A2\" [ref=e4]\n"
        );
        assert_eq!(scope(&lines, Some(99), None), None);
    }

    #[test]
    fn long_pages_are_truncated_with_a_note() {
        let children: Vec<String> = (2..MAX_SNAPSHOT_LINES as i64 + 12)
            .map(|id| id.to_string())
            .collect();
        let child_refs: Vec<&str> = children.iter().map(String::as_str).collect();
        let mut nodes = vec![node("1", None, "list", "Items", &child_refs)];
        nodes.extend(
            child_refs
                .iter()
                .map(|id| node(id, Some("1"), "listitem", id, &[])),
        );

        let snapshot = render(&nodes);

        assert_eq!(snapshot.text.lines().count(), MAX_SNAPSHOT_LINES + 1);
        assert!(
            snapshot
                .text
                .ends_with("[snapshot truncated: 11 more lines; scroll, or pass a ref and depth to browser_snapshot]\n")
        );
    }
    fn known() -> (String, SecretRedactor) {
        // A known value that quoting would rewrite: quote and newline.
        let value = ["fixture-\"known\"", "\nvalue-", &"k".repeat(12)].concat();
        let redactor = SecretRedactor::with_known_values([value.clone()]);
        (value, redactor)
    }

    #[test]
    fn names_and_values_are_redacted_decoded_and_flagged_per_line() {
        let (value, redactor) = known();
        let mut nodes = vec![
            node("1", None, "RootWebArea", "Shop", &["2", "3"]),
            node("2", Some("1"), "button", &value, &[]),
            node("3", Some("1"), "textbox", "Key", &[]),
        ];
        nodes[2]["value"] = json!({"type": "string", "value": value});

        let tree = tree_with(&nodes, &redactor);

        let shown = text(&tree.lines);
        let leaked = shown.contains("fixture-") || shown.contains("value-kk");
        assert!(!leaked, "known value reached the outline");
        assert!(shown.contains("- button "), "{shown}");
        assert!(shown.contains("[ref=e102]") && shown.contains("[ref=e103]"));
        assert_eq!(tree.refs, BTreeSet::from([101, 102, 103]));
        let first = redaction(&tree.lines[..1]);
        let all = redaction(&tree.lines);
        assert!(!first.changed && all.changed && !all.omitted);
        let part = scope(&tree.lines, Some(103), None).unwrap();
        assert!(redaction(&part).changed);
        assert!(!redaction(&scope(&tree.lines, Some(101), Some(0)).unwrap()).changed);
    }

    #[test]
    fn outlines_compare_by_the_page_text_not_by_what_is_shown() {
        let (first, _) = known();
        let second = first.replace("kkkk", "mmmm");
        let redactor = SecretRedactor::with_known_values([first.clone(), second.clone()]);
        let nodes = |name: &str| {
            vec![
                node("1", None, "RootWebArea", "Shop", &["2"]),
                node("2", Some("1"), "button", name, &[]),
            ]
        };
        let lines = |name: &str| tree_with(&nodes(name), &redactor).lines;

        let same = diff(&lines(&first), &lines(&first));
        let changed = diff(&lines(&first), &lines(&second));
        let plain = diff(&lines("Buy"), &lines(&first));

        assert_eq!(same, diff::Diff::default());
        assert_eq!(changed.changes, 1, "a changed credential is a change");
        assert!(changed.redaction.changed);
        assert!(plain.redaction.changed);
        let leaked = [&changed.text, &plain.text]
            .iter()
            .any(|text| text.contains("fixture-") || text.contains("value-"));
        assert!(!leaked, "known value reached the change list");
    }

    #[test]
    fn refs_ignore_redaction_and_match_the_outline() {
        let (value, redactor) = known();
        let nodes = vec![
            node("1", None, "RootWebArea", "Shop", &["2"]),
            node("2", Some("1"), "button", &value, &[]),
        ];

        assert_eq!(refs(&nodes), tree_with(&nodes, &redactor).refs);
    }
}
