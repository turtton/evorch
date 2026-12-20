//! An unambiguous single HTTPS read. Parsing performs no I/O. Only the
//! platform sandbox can turn this syntax into a launch after review.
use crate::SandboxError;
use url::Url;

pub struct PublicRead {
    url: Url,
    head: bool,
}
fn invalid() -> SandboxError {
    SandboxError::InvalidSpec {
        detail: "Expected curl [--head] https://public.example/path with a literal public hostname and path".into(),
    }
}

impl PublicRead {
    pub fn parse(script: &str) -> Result<Self, SandboxError> {
        let text = script.strip_prefix("curl ").ok_or_else(invalid)?;
        let (head, address) = text
            .strip_prefix("--head ")
            .map_or((false, text), |s| (true, s));
        if address.len() > 2048
            || !address
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~:/".contains(&b))
        {
            return Err(invalid());
        }
        let authority = address.strip_prefix("https://").ok_or_else(invalid)?;
        let (name, path) = authority.split_once('/').unwrap_or((authority, ""));
        let url = Url::parse(address).map_err(|_| invalid())?;
        // Reject all normalization (especially userinfo, IP syntax and
        // alternate ports). Only an omitted final slash may be supplied.
        if url.domain() != Some(name)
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
