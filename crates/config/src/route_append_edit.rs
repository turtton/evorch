//! Appends one candidate at the end of a route as a local edit of the file's text, for the
//! automatic grouping of a newly enabled model (#1989). Nothing already written is rewritten:
//! the candidates, their order, attributes and comments stay as the file has them.

use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, TableLike, value};

use crate::RouteCandidateConfig;
use crate::toml_decor::{prefix_after_comment, raw_text, split_comma_comment, value_prefix};
use crate::types::role_profile::DEFAULT_ROLE_PROFILE;

/// `text` with `candidate` at the end of `route` of the role profile `scope` (`default` is the
/// top-level `[routing]`). Only the profile, the model and `auto` of the candidate are written.
///
/// `None` when the file does not write that route as an array of tables or an inline array that
/// takes the candidate where it is. The caller checks the result with [`is_single_insertion`].
#[must_use]
pub fn append_route_candidate(
    text: &str,
    scope: &str,
    route: &str,
    candidate: &RouteCandidateConfig,
) -> Option<String> {
    let mut doc = text.parse::<DocumentMut>().ok()?;
    let mut table: &mut dyn TableLike = doc.as_table_mut();
    let scope_path: &[&str] = if scope == DEFAULT_ROLE_PROFILE {
        &[]
    } else {
        &["role_profiles", scope]
    };
    for key in scope_path.iter().copied().chain(["routing", "routes"]) {
        table = table.get_mut(key)?.as_table_like_mut()?;
    }
    match table.get_mut(route)? {
        Item::ArrayOfTables(candidates) => push_table(candidates, candidate),
        Item::Value(toml_edit::Value::Array(candidates)) => {
            push_inline(candidates, candidate, text)?;
        }
        _ => return None,
    }
    Some(doc.to_string())
}

/// `text` followed by the new `routes` of the role profile `scope`, each an array of tables. The
/// bytes of `text` are kept as its prefix: nothing already written is serialized again.
///
/// The caller gives names that no route has: a header of an existing array of tables would extend
/// it. `None` when the result is not TOML, as when an ancestor is written as an inline table.
#[must_use]
pub fn append_new_routes(
    text: &str,
    scope: &str,
    routes: &[(String, Vec<RouteCandidateConfig>)],
) -> Option<String> {
    let mut added = Table::new();
    for (name, candidates) in routes {
        let mut tables = ArrayOfTables::new();
        for candidate in candidates {
            push_table(&mut tables, candidate);
        }
        added.insert(name, Item::ArrayOfTables(tables));
    }
    let mut ancestors = vec!["routes", "routing"];
    if scope != DEFAULT_ROLE_PROFILE {
        ancestors.extend([scope, "role_profiles"]);
    }
    // Implicit tables write no header of their own.
    for key in ancestors {
        added.set_implicit(true);
        let mut parent = Table::new();
        parent.insert(key, Item::Table(added));
        added = parent;
    }
    let separator = if text.ends_with('\n') { "\n" } else { "\n\n" };
    let after = format!("{text}{separator}{}", DocumentMut::from(added));
    after.parse::<DocumentMut>().ok()?;
    Some(after)
}

/// Whether `after` is `before` with one contiguous piece of text inserted.
#[must_use]
pub fn is_single_insertion(before: &str, after: &str) -> bool {
    let (before, after) = (before.as_bytes(), after.as_bytes());
    if after.len() <= before.len() {
        return false;
    }
    let head = before.iter().zip(after).take_while(|(a, b)| a == b).count();
    let tail = before[head..]
        .iter()
        .rev()
        .zip(after[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    head + tail == before.len()
}

fn push_table(candidates: &mut ArrayOfTables, candidate: &RouteCandidateConfig) {
    let mut table = Table::new();
    table.insert("profile", value(candidate.profile.as_str()));
    if let Some(model) = &candidate.model {
        table.insert("model", value(model.as_str()));
    }
    if candidate.auto {
        table.insert("auto", value(true));
    }
    candidates.push(table);
}

/// Pushes the candidate so that a comment stays on the line of the candidate it was written on.
/// `None` when that needs a second insertion (a comment after the last value and no comma).
fn push_inline(array: &mut Array, candidate: &RouteCandidateConfig, source: &str) -> Option<()> {
    let mut table = InlineTable::new();
    table.insert("profile", candidate.profile.as_str().into());
    if let Some(model) = &candidate.model {
        table.insert("model", model.as_str().into());
    }
    if candidate.auto {
        table.insert("auto", true.into());
    }
    let mut new = toml_edit::Value::InlineTable(table);
    if array.is_empty() {
        array.push(new);
        return Some(());
    }
    let mut prefix = value_prefix(array, source);
    let trailing = raw_text(array.trailing(), source)
        .unwrap_or_default()
        .to_owned();
    if array.trailing_comma() {
        // The comment after the last comma belongs to the candidate before it: toml_edit writes
        // the new value's prefix right after that comma, so the comment goes there.
        if let Some((comment, line_ending, rest)) = split_comma_comment(&trailing) {
            array.set_trailing(format!("{line_ending}{rest}"));
            prefix = prefix_after_comment(Some(&(comment, line_ending)), &prefix);
        }
        new.decor_mut().set_prefix(prefix);
    } else {
        let last = array.get_mut(array.len() - 1)?;
        let suffix = last
            .decor()
            .suffix()
            .and_then(|suffix| raw_text(suffix, source))
            .unwrap_or_default()
            .to_owned();
        if suffix.contains('#') || trailing.contains('#') {
            return None;
        }
        // The space before the closing bracket moves behind the new value, after the comma.
        last.decor_mut().set_suffix("");
        new.decor_mut().set_prefix(prefix);
        new.decor_mut().set_suffix(suffix);
    }
    array.push_formatted(new);
    Some(())
}

#[cfg(test)]
mod tests;
