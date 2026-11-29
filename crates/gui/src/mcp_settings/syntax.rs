//! Input-time syntax of an MCP server form: the `${VAR}` template spelling and
//! the shape of names, URLs and keychain references.
//!
//! These checks only localize mistakes while the user types. They never expand
//! a variable, resolve a name or read a file. The host validates the complete
//! definition again before it saves anything and stays the authority.

use workbench_protocol::namespaces::mcp::{MAX_VALUE_BYTES, McpTemplate, McpTemplatePart};

/// Why a template or a field could not be accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SyntaxError {
    /// A malformed `${...}` reference.
    Template,
    /// Longer than a value may be.
    TooLong,
    /// Anything else that is not allowed.
    Invalid,
}

const MAX_SERVER_ID_BYTES: usize = 128;
const MAX_NAME_BYTES: usize = 256;

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

/// An environment variable name: letters, digits and `_`, not starting with a digit.
pub(super) fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(is_name_start) && chars.all(|c| is_name_start(c) || c.is_ascii_digit())
}

fn push_literal(parts: &mut Vec<McpTemplatePart>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(McpTemplatePart::Literal { value }) = parts.last_mut() {
        value.push_str(text);
    } else {
        parts.push(McpTemplatePart::Literal {
            value: text.to_owned(),
        });
    }
}

/// Parses `${VAR}`, `${VAR:-default}` and the `$${` escape.
pub(super) fn parse_template(input: &str) -> Result<McpTemplate, SyntaxError> {
    if input.len() > MAX_VALUE_BYTES {
        return Err(SyntaxError::TooLong);
    }
    let mut parts: Vec<McpTemplatePart> = Vec::new();
    let mut rest = input;
    while let Some(index) = rest.find('$') {
        push_literal(&mut parts, &rest[..index]);
        rest = &rest[index..];
        if let Some(after) = rest.strip_prefix("$${") {
            push_literal(&mut parts, "${");
            rest = after;
        } else if let Some(after) = rest.strip_prefix("${") {
            let end = after.find('}').ok_or(SyntaxError::Template)?;
            let body = &after[..end];
            let (name, default) = match body.split_once(":-") {
                Some((name, default)) => (name, Some(default)),
                None => (body, None),
            };
            if !is_valid_env_name(name) || default.is_some_and(|d| d.contains("${")) {
                return Err(SyntaxError::Template);
            }
            parts.push(McpTemplatePart::Env {
                name: name.to_owned(),
                default: default.map(str::to_owned),
            });
            rest = &after[end + 1..];
        } else {
            push_literal(&mut parts, "$");
            rest = &rest[1..];
        }
    }
    push_literal(&mut parts, rest);
    Ok(McpTemplate(parts))
}

/// The source spelling of a template: the inverse of [`parse_template`].
pub(super) fn render_template(template: &McpTemplate) -> Result<String, SyntaxError> {
    let mut merged: Vec<McpTemplatePart> = Vec::new();
    for part in &template.0 {
        match part {
            McpTemplatePart::Literal { value } => push_literal(&mut merged, value),
            env @ McpTemplatePart::Env { .. } => merged.push(env.clone()),
        }
    }
    let mut out = String::new();
    let mut previous_dollar = false;
    for part in &merged {
        match part {
            McpTemplatePart::Literal { value } => {
                out.push_str(&value.replace("${", "$${"));
                previous_dollar = value.ends_with('$');
            }
            McpTemplatePart::Env { name, default } => {
                if previous_dollar
                    || !is_valid_env_name(name)
                    || default
                        .as_deref()
                        .is_some_and(|d| d.contains('}') || d.contains("${"))
                {
                    return Err(SyntaxError::Template);
                }
                out.push_str("${");
                out.push_str(name);
                if let Some(default) = default {
                    out.push_str(":-");
                    out.push_str(default);
                }
                out.push('}');
                previous_dollar = false;
            }
        }
    }
    Ok(out)
}

/// The template with every reference replaced by `placeholder`.
pub(super) fn with_placeholder(template: &McpTemplate, placeholder: &str) -> String {
    template
        .0
        .iter()
        .map(|part| match part {
            McpTemplatePart::Literal { value } => value.as_str(),
            McpTemplatePart::Env { .. } => placeholder,
        })
        .collect()
}

pub(super) fn validate_server_id(id: &str) -> Result<(), SyntaxError> {
    if id.is_empty() || id.len() > MAX_SERVER_ID_BYTES || id.chars().any(char::is_control) {
        return Err(SyntaxError::Invalid);
    }
    Ok(())
}

/// A logical keychain reference name.
pub(super) fn validate_keychain_name(name: &str) -> Result<(), SyntaxError> {
    let ok = !name.is_empty()
        && name.len() <= MAX_SERVER_ID_BYTES
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    ok.then_some(()).ok_or(SyntaxError::Invalid)
}

fn is_header_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '!' | '#'
                | '$'
                | '%'
                | '&'
                | '\''
                | '*'
                | '+'
                | '-'
                | '.'
                | '^'
                | '_'
                | '`'
                | '|'
                | '~'
        )
}

/// Header names evorch itself owns; the user must not override them.
fn is_managed_header(lower: &str) -> bool {
    lower.starts_with("mcp-")
        || lower.starts_with("proxy-")
        || matches!(
            lower,
            "host"
                | "content-length"
                | "content-type"
                | "content-encoding"
                | "accept"
                | "accept-encoding"
                | "transfer-encoding"
                | "connection"
                | "keep-alive"
                | "te"
                | "trailer"
                | "upgrade"
                | "expect"
                | "last-event-id"
        )
}

pub(super) fn validate_header_name(name: &str) -> Result<(), SyntaxError> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES || !name.chars().all(is_header_token_char) {
        return Err(SyntaxError::Invalid);
    }
    if is_managed_header(&name.to_ascii_lowercase()) {
        return Err(SyntaxError::Invalid);
    }
    Ok(())
}

fn validate_authority(authority: &str) -> Result<(), SyntaxError> {
    if authority.contains('@') {
        return Err(SyntaxError::Invalid);
    }
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, after) = inner.split_once(']').ok_or(SyntaxError::Invalid)?;
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.'))
        {
            return Err(SyntaxError::Invalid);
        }
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':').ok_or(SyntaxError::Invalid)?),
        };
        (host, port)
    } else {
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        let host_ok = !host.is_empty()
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
        if !host_ok {
            return Err(SyntaxError::Invalid);
        }
        (host, port)
    };
    let _ = host;
    if let Some(port) = port {
        let digits = !port.is_empty() && port.chars().all(|c| c.is_ascii_digit());
        match port.parse::<u16>() {
            Ok(value) if digits && value >= 1 => {}
            _ => return Err(SyntaxError::Invalid),
        }
    }
    Ok(())
}

/// Structural URL check: `http`/`https`, a host, an optional port, no user
/// info, no fragment, no whitespace, control or non-ASCII character.
pub(super) fn validate_url(url: &str) -> Result<(), SyntaxError> {
    if url.len() > MAX_VALUE_BYTES {
        return Err(SyntaxError::TooLong);
    }
    if !url.is_ascii() || url.chars().any(|c| c.is_control() || c == ' ' || c == '\\') {
        return Err(SyntaxError::Invalid);
    }
    let (scheme, rest) = url.split_once("://").ok_or(SyntaxError::Invalid)?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(SyntaxError::Invalid);
    }
    if rest.contains('#') {
        return Err(SyntaxError::Invalid);
    }
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    validate_authority(&rest[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_template_round_trips_through_its_source_spelling() {
        for source in ["plain", "${A}", "x${A:-d}y", "$${A}", "a$b", "${A}${B}"] {
            let parsed = parse_template(source).expect(source);
            assert_eq!(render_template(&parsed).as_deref(), Ok(source), "{source}");
        }
    }

    #[test]
    fn a_malformed_reference_is_refused() {
        for source in ["${", "${1A}", "${A:-${B}}", "${}"] {
            assert_eq!(
                parse_template(source),
                Err(SyntaxError::Template),
                "{source}"
            );
        }
        let long = "a".repeat(MAX_VALUE_BYTES + 1);
        assert_eq!(parse_template(&long), Err(SyntaxError::TooLong));
    }

    #[test]
    fn a_url_needs_a_scheme_a_host_and_no_user_info_or_fragment() {
        for ok in [
            "http://localhost:8080/mcp",
            "https://example.com",
            "http://[::1]:1/x?q=1",
        ] {
            assert_eq!(validate_url(ok), Ok(()), "{ok}");
        }
        for bad in [
            "ftp://example.com",
            "https://user@example.com",
            "https://example.com/#frag",
            "https://example.com:0",
            "https://exa mple.com",
            "example.com",
        ] {
            assert!(validate_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn header_names_owned_by_evorch_are_refused() {
        assert_eq!(validate_header_name("X-Api-Key"), Ok(()));
        for bad in ["Host", "content-type", "Mcp-Session-Id", "bad name", ""] {
            assert!(validate_header_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn keychain_names_use_a_restricted_alphabet() {
        assert_eq!(validate_keychain_name("my.key_1-a"), Ok(()));
        assert!(validate_keychain_name("a b").is_err());
        assert!(validate_keychain_name("").is_err());
    }
}
