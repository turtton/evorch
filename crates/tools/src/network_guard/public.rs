//! A single user-reviewed public read. Existing web tools have different
//! local network and redirect policies. Never reuse a resolver result
//! after its request, or send unreviewed cookies, headers or credentials.
use super::{Addrs, Name, NetworkGuard, Resolve, Resolving, SocketAddr, io, size};
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE};
use sandbox::network::{PublicRead, public_destination};
use std::sync::Arc;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Destination,
    Transport,
    Status(u16),
    Response,
}

impl Failure {
    /// Never surface remote headers, internal DNS records, URL or error text.
    pub(crate) fn diagnostic(&self) -> String {
        match self {
            Self::Destination => "HTTPS destination was not confirmed public".into(),
            Self::Transport => "HTTPS connection failed".into(),
            Self::Status(code) => format!("HTTPS request returned HTTP {code}"),
            Self::Response => {
                "HTTPS response exceeded limits or used an unsupported encoding".into()
            }
        }
    }
}

struct Pinned {
    host: String,
    peer: SocketAddr,
}

impl Resolve for Pinned {
    fn resolve(&self, name: Name) -> Resolving {
        let matched = name.as_str() == self.host;
        let peer = self.peer;
        Box::pin(async move {
            if !matched {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
            }
            Ok(Box::new(std::iter::once(peer)) as Addrs)
        })
    }
}

pub(crate) struct PreparedRead {
    request: reqwest::RequestBuilder,
    head: bool,
}

impl NetworkGuard {
    #[cfg(windows)]
    pub(crate) fn for_public_read() -> Result<Self, Failure> {
        let builder =
            hickory_resolver::TokioResolver::builder_tokio().map_err(|_| Failure::Destination)?;
        Ok(Self::with_resolver(Arc::new(
            super::HickoryResolver::reviewed(builder),
        )))
    }

    pub(crate) async fn prepare_public(&self, read: PublicRead) -> Result<PreparedRead, Failure> {
        let name = read.url().domain().ok_or(Failure::Destination)?;
        // Force an absolute DNS question. Local DNS search suffixes cannot
        // change what the operator reviewed.
        let answers = self
            .resolver
            .resolve(&format!("{name}."))
            .await
            .map_err(|_| Failure::Destination)?;
        if answers.is_empty()
            || answers.len() > 64
            || !answers.iter().copied().all(public_destination)
        {
            return Err(Failure::Destination);
        }
        let address = answers
            .iter()
            .find(|address| address.is_ipv4())
            .unwrap_or(&answers[0]);
        // The URL keeps its hostname for Host, SNI and certificate checks.
        // Permit exactly one peer. There is no fallback DNS lookup.
        self.prepare_at(&read, SocketAddr::new(*address, 443))
    }

    fn prepare_at(&self, read: &PublicRead, peer: SocketAddr) -> Result<PreparedRead, Failure> {
        let host = read.url().domain().ok_or(Failure::Destination)?.to_owned();
        let client = self
            .client_builder()
            .dns_resolver(Arc::new(Pinned { host, peer }))
            .retry(reqwest::retry::never())
            .https_only(true)
            .http1_only()
            .pool_max_idle_per_host(0)
            .no_gzip()
            .no_deflate()
            .no_brotli()
            .no_zstd()
            .build()
            .map_err(|_| Failure::Transport)?;
        let url = read.url().clone();
        let request = if read.is_head() {
            client.head(url)
        } else {
            client.get(url)
        };
        Ok(PreparedRead {
            request: request.header(ACCEPT_ENCODING, "identity"),
            head: read.is_head(),
        })
    }
}

impl PreparedRead {
    pub(crate) async fn send(self) -> Result<Vec<u8>, Failure> {
        let mut response = self.request.send().await.map_err(|_| Failure::Transport)?;
        let status = response.status();
        if !status.is_success() {
            return Err(Failure::Status(status.as_u16()));
        }
        let headers = response.headers();
        let bytes = headers
            .iter()
            .map(|(k, v)| k.as_str().len() + v.len())
            .sum::<usize>();
        if headers.len() > 64 || bytes > 16 * 1024 {
            return Err(Failure::Response);
        }
        if self.head {
            // HEAD describes the remote resource. Never forward cookies,
            // challenge fields, arbitrary server text or locations.
            let mut text = format!("HTTP {}\n", status.as_u16());
            if let Some(length) = headers
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
            {
                text.push_str(&format!("content-length: {length}\n"));
            }
            if let Some(mime) = headers
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(';').next())
                .filter(|s| {
                    s.len() <= 128
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-.+/".contains(&b))
                })
            {
                text.push_str(&format!("content-type: {mime}\n"));
            }
            return Ok(text.into_bytes());
        }
        size::check_content_length(headers).map_err(|_| Failure::Response)?;
        if headers
            .get_all(CONTENT_ENCODING)
            .iter()
            .any(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
        {
            return Err(Failure::Response);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Transport)? {
            size::append_chunk(&mut body, &chunk).map_err(|_| Failure::Response)?;
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests;
