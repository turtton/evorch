//! An unambiguous single HTTPS read. Parsing performs no I/O. Only the
//! platform sandbox can turn this syntax into a launch after review.
use crate::SandboxError;
use std::collections::HashSet;
use url::Url;

pub struct PublicRead {
    url: Url,
    head: bool,
}
fn invalid() -> SandboxError {
    SandboxError::InvalidSpec {
        detail: "Expected curl [--head] https://public.example/path. Double-quote the entire URL for public query parameters.".into(),
    }
}

// The reviewed command is a literal, never a shell program. Only '&'
// between public fields is accepted, inside one double-quoted URL.
fn public_query(query: &str) -> bool {
    let mut seen = HashSet::new();
    query.split('&').all(|pair| {
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        matches!(
            key,
            "page" | "per_page" | "limit" | "offset" | "sort" | "order" | "q"
        ) && seen.insert(key)
            && !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
    })
}

impl PublicRead {
    pub fn parse(script: &str) -> Result<Self, SandboxError> {
        let text = script.strip_prefix("curl ").ok_or_else(invalid)?;
        let (head, address) = text
            .strip_prefix("--head ")
            .map_or((false, text), |s| (true, s));
        let quoted = address
            .strip_prefix('"')
            .and_then(|text| text.strip_suffix('"'));
        let address = quoted.unwrap_or(address);
        if address.len() > 2048 {
            return Err(invalid());
        }
        let base = match (quoted, address.split_once('?')) {
            (None, None) => address,
            (Some(_), Some((base, query))) if public_query(query) => base,
            _ => return Err(invalid()),
        };
        if !base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~:/".contains(&b))
        {
            return Err(invalid());
        }
        let authority = base.strip_prefix("https://").ok_or_else(invalid)?;
        let (name, path) = authority.split_once('/').unwrap_or((authority, ""));
        let url = Url::parse(address).map_err(|_| invalid())?;
        // Reject all normalization (especially userinfo, IP syntax and
        // alternate ports). Only an omitted final slash may be supplied.
        if (quoted.is_some() && url.as_str() != address)
            || url.domain() != Some(name)
            || !name.contains('.')
            || name.len() > 253
            || !name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            })
            || matches!(
                name.rsplit('.').next(),
                Some("local" | "localhost" | "internal" | "onion" | "arpa" | "lan" | "home")
            )
            || url.path().strip_prefix('/') != Some(path)
            || path.contains(':')
        {
            return Err(invalid());
        }
        Ok(Self { url, head })
    }

    #[must_use]
    pub fn url(&self) -> &Url {
        &self.url
    }

    #[must_use]
    pub fn is_head(&self) -> bool {
        self.head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_queries_must_be_quoted_and_round_trip_exactly() {
        let address = "https://example.org/items?q=Rust-1.99_~&page=1&per_page=10&sort=name&order=asc&offset=3&limit=4";
        for (prefix, head) in [("curl ", false), ("curl --head ", true)] {
            let read = PublicRead::parse(&format!(r#"{prefix}"{address}""#)).unwrap();
            assert_eq!(read.url().as_str(), address);
            assert_eq!(read.is_head(), head);
        }
        let base = "https://example.org/?q=";
        let limit = format!("{base}{}", "a".repeat(2048 - base.len()));
        assert!(PublicRead::parse(&format!(r#"curl "{limit}""#)).is_ok());
        assert!(PublicRead::parse(&format!(r#"curl "{limit}a""#)).is_err());

        for query in [
            "",
            "page",
            "q=",
            "=1",
            "page=1&page=2",
            "sort=1&",
            "&q=1",
            "q=1&&limit=2",
            "q=1=2",
            "q=1?sort=x",
            "q=a+b",
            "q=%2F",
            "q=a#b",
            "q=%PATH%",
            "q=$HOME",
            "q=hello world",
            "q=é",
            "q=1|sort",
            "q=1;dir",
            "q=1&dir",
            "access_token=private",
            "user=name",
            "limit=1&other=1",
        ] {
            assert!(
                PublicRead::parse(&format!(r#"curl "https://example.org/items?{query}""#)).is_err(),
                "{query}"
            );
        }
        for bad in [
            "curl https://example.org/?q=Rust",
            "curl 'https://example.org/?q=Rust'",
            r#"curl "https://example.org/?q=Rust"#,
            r#"curl https://example.org/?q=Rust""#,
            r#"curl "https://example.org/"?q=Rust"#,
            r#"curl "https://example.org/?q=Rust" & dir"#,
            r#"curl "https://example.org?limit=1""#,
            r#"curl "https://example.org/a/../b?q=x""#,
            r#"curl "https://example.org:443/?q=x""#,
            r#"curl "https://name@example.org/?q=x""#,
            r#"curl "https://127.0.0.1/?q=x""#,
            r#"curl "https://host.local/?q=x""#,
        ] {
            assert!(PublicRead::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_one_exact_https_read_can_reach_review() {
        let get = PublicRead::parse("curl https://example.org/topic_1/a-b.json").unwrap();
        assert!(!get.is_head());
        assert_eq!(get.url().as_str(), "https://example.org/topic_1/a-b.json");
        let head = PublicRead::parse("curl --head https://example.org").unwrap();
        assert!(head.is_head());
        assert_eq!(head.url().as_str(), "https://example.org/");
        for bad in [
            "curl http://example.org",
            "curl https://localhost",
            "curl https://a.local",
            "curl https://a.internal/",
            "curl https://a..com",
            "curl https://host.",
            "curl https://example.org:443/",
            "curl https://example.org:8443/",
            "curl https://name@example.org",
            "curl https://@example.org",
            "curl https://127.0.0.1",
            "curl https://[::1]",
            "curl https://0x7f.1",
            "curl https://example.org/a/../b",
            "curl https://example.org/%2f",
            "curl https://example.org/a?x",
            "curl https://example.org/#key",
            "curl https://example.org/a\\b",
            "curl https://example.org|sort",
            "curl https://example.org && echo",
            "curl https://example.org\n",
            "curl -L https://example.org",
            "curl -K config",
            "curl https://example.org @input",
            "curl --head --head https://example.org",
            "curl https://example.org -o result",
        ] {
            assert!(PublicRead::parse(bad).is_err(), "{bad}");
        }
    }
}
