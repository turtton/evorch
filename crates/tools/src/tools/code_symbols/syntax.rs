//! Rust declaration extraction with tree-sitter.
//!
//! Only declaration lists are walked: the file itself and the bodies of inline
//! `mod`, `trait` and `impl` items. Function bodies and macro token trees are
//! never entered, `#[cfg]` is not evaluated and out-of-line `mod x;` is not
//! followed.

use tree_sitter::{Node, Parser};

use crate::error::ToolError;

/// One declaration, positioned for `read`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Declaration {
    pub kind: &'static str,
    /// The identifier as written in the source (`r#` included). `None` for `impl`.
    pub name: Option<String>,
    pub start_byte: usize,
    pub end_byte: usize,
    /// 1-based first line.
    pub start: usize,
    /// 1-based last line, inclusive.
    pub end: usize,
    /// First line of the nearest enclosing `mod`, `trait` or `impl`.
    pub parent_line: Option<usize>,
}

impl Declaration {
    /// The name without a raw-identifier prefix, as compared by a name search.
    pub fn bare_name(&self) -> Option<&str> {
        self.name.as_deref().map(bare)
    }
}

/// An identifier without its raw-identifier `r#` prefix.
pub(super) fn bare(identifier: &str) -> &str {
    identifier.strip_prefix("r#").unwrap_or(identifier)
}

pub(super) struct Analysis {
    pub declarations: Vec<Declaration>,
    /// The parse failed or the tree holds an ERROR or missing node.
    pub has_error: bool,
}

pub(super) fn new_parser() -> Result<Parser, ToolError> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .map_err(|error| ToolError::Io {
            detail: format!("the Rust grammar could not be loaded: {error}"),
        })?;
    Ok(parser)
}

struct List<'tree> {
    node: Node<'tree>,
    parent_line: Option<usize>,
    /// Members of a `trait` or `impl` are methods rather than free functions.
    associated: bool,
}

pub(super) fn analyze(parser: &mut Parser, source: &str) -> Analysis {
    let Some(tree) = parser.parse(source, None) else {
        return Analysis {
            declarations: Vec::new(),
            has_error: true,
        };
    };
    let root = tree.root_node();
    let mut declarations = Vec::new();
    let mut pending = vec![List {
        node: root,
        parent_line: None,
        associated: false,
    }];
    while let Some(list) = pending.pop() {
        let mut cursor = list.node.walk();
        for child in list.node.named_children(&mut cursor) {
            let Some((kind, container)) = classify(child.kind(), list.associated) else {
                continue;
            };
            let start = child.start_position().row + 1;
            if !child.has_error() {
                declarations.push(Declaration {
                    kind,
                    name: child
                        .child_by_field_name("name")
                        .and_then(|name| name.utf8_text(source.as_bytes()).ok())
                        .map(str::to_owned),
                    start_byte: child.start_byte(),
                    end_byte: child.end_byte(),
                    start,
                    end: last_line(child),
                    parent_line: list.parent_line,
                });
            }
            if container
                && let Some(body) = child
                    .child_by_field_name("body")
                    .filter(|body| body.kind() == "declaration_list")
            {
                pending.push(List {
                    node: body,
                    parent_line: Some(start),
                    associated: kind != "mod",
                });
            }
        }
    }
    declarations.sort_by(|a, b| {
        (a.start_byte, a.end_byte, a.kind, &a.name).cmp(&(
            b.start_byte,
            b.end_byte,
            b.kind,
            &b.name,
        ))
    });
    Analysis {
        declarations,
        has_error: root.has_error(),
    }
}

/// The reported kind of a declaration node and whether it holds a declaration list.
fn classify(node_kind: &str, associated: bool) -> Option<(&'static str, bool)> {
    Some(match node_kind {
        "function_item" | "function_signature_item" => {
            (if associated { "method" } else { "fn" }, false)
        }
        "struct_item" => ("struct", false),
        "enum_item" => ("enum", false),
        "union_item" => ("union", false),
        "type_item" | "associated_type" => ("type", false),
        "const_item" => ("const", false),
        "static_item" => ("static", false),
        "mod_item" => ("mod", true),
        "trait_item" => ("trait", true),
        "impl_item" => ("impl", true),
        _ => return None,
    })
}

/// The 1-based line holding the node's last character. The end position is
/// exclusive, so an end in column 0 belongs to the previous line.
fn last_line(node: Node<'_>) -> usize {
    let end = node.end_position();
    let first = node.start_position().row + 1;
    if end.column == 0 && end.row + 1 > first {
        end.row
    } else {
        end.row + 1
    }
}
