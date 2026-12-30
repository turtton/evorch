//! Formatting of TOML array entries that a local edit must keep: the whitespace to reuse and
//! the comment that belongs to the entry before a comma.

use toml_edit::RawString;

/// Splits a line-end comment from whitespace decor, retaining its line ending.
pub(crate) fn split_comma_comment(text: &str) -> Option<(String, String, String)> {
    let newline = text.find('\n')?;
    let line_end = if newline > 0 && text.as_bytes()[newline - 1] == b'\r' {
        newline - 1
    } else {
        newline
    };
    let line = &text[..line_end];
    let comment_start = line.find('#')?;
    if !line[..comment_start]
        .chars()
        .all(|character| matches!(character, ' ' | '\t'))
    {
        return None;
    }

    Some((
        line.to_owned(),
        text[line_end..newline + 1].to_owned(),
        text[newline + 1..].to_owned(),
    ))
}

pub(crate) fn prefix_after_comment(
    trailing_comment: Option<&(String, String)>,
    prefix: &str,
) -> String {
    let Some((comment, line_ending)) = trailing_comment else {
        return prefix.to_owned();
    };

    if line_ends_comment(prefix) {
        format!("{comment}{prefix}")
    } else {
        format!("{comment}{line_ending}{prefix}")
    }
}

pub(crate) fn line_ends_comment(text: &str) -> bool {
    text.find('\n')
        .is_some_and(|newline| !text[..newline].contains('#'))
}

/// Gets the source text for parser-backed decor without losing owned decor.
pub(crate) fn raw_text<'a>(raw: &'a RawString, source: &'a str) -> Option<&'a str> {
    raw.as_str()
        .or_else(|| raw.span().and_then(|span| source.get(span)))
}

/// Whitespace to use before an appended scope, excluding any comments attached
/// to an existing value. This keeps inline and multiline arrays in their style.
pub(crate) fn value_prefix(array: &toml_edit::Array, source: &str) -> String {
    if let Some(last) = array.iter().last() {
        return last
            .decor()
            .prefix()
            .and_then(|prefix| raw_text(prefix, source))
            .map(prefix_whitespace)
            .filter(|prefix| !prefix.is_empty())
            .unwrap_or_else(|| " ".to_owned());
    }

    raw_text(array.trailing(), source)
        .map(empty_array_prefix)
        .unwrap_or_default()
}

pub(crate) fn opening_value_prefix(array: &toml_edit::Array, source: &str) -> String {
    if let Some(first) = array.iter().next() {
        return first
            .decor()
            .prefix()
            .and_then(|prefix| raw_text(prefix, source))
            .map(prefix_whitespace)
            .unwrap_or_default();
    }

    raw_text(array.trailing(), source)
        .map(empty_array_prefix)
        .unwrap_or_default()
}

pub(crate) fn prefix_whitespace(prefix: &str) -> String {
    if let Some(newline) = prefix.rfind('\n') {
        let indentation = prefix[newline + 1..]
            .chars()
            .take_while(|character| matches!(character, ' ' | '\t'))
            .collect::<String>();
        let line_ending = if newline > 0 && prefix.as_bytes()[newline - 1] == b'\r' {
            "\r\n"
        } else {
            "\n"
        };
        format!("{line_ending}{indentation}")
    } else if prefix
        .chars()
        .all(|character| matches!(character, ' ' | '\t'))
    {
        prefix.to_owned()
    } else {
        " ".to_owned()
    }
}

pub(crate) fn empty_array_prefix(trailing: &str) -> String {
    if let Some(newline) = trailing.find('\n') {
        let indentation = trailing[newline + 1..]
            .chars()
            .take_while(|character| matches!(character, ' ' | '\t'))
            .collect::<String>();
        let line_ending = if newline > 0 && trailing.as_bytes()[newline - 1] == b'\r' {
            "\r\n"
        } else {
            "\n"
        };
        format!("{line_ending}{indentation}")
    } else if trailing
        .chars()
        .all(|character| matches!(character, ' ' | '\t'))
    {
        trailing.to_owned()
    } else {
        String::new()
    }
}
