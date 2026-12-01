//! Which links the desktop may be asked to open.
//!
//! A link in rendered text can carry any scheme, and egui hands every
//! `OutputCommand::OpenUrl` to the platform, which passes it to whatever program is
//! registered for that scheme (`file:`, `mailto:`, a custom handler, ...). Only
//! `http` and `https` addresses go to the desktop; any other link is plain text.
//! Every caller that opens a URL externally goes through this module.

use std::path::Path;

use super::file_viewer::resolve_file_link;

/// Whether `url` is an `http` or `https` address the desktop may open.
pub fn is_web_url(url: &str) -> bool {
    let Some((scheme, _)) = url.split_once("://") else {
        return false;
    };
    (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
        && url::Url::parse(url).is_ok_and(|parsed| {
            matches!(parsed.scheme(), "http" | "https")
                && parsed.host_str().is_some_and(|host| !host.is_empty())
        })
}

/// A link to a local file: a path, relative or absolute, or a `file:` URL of this
/// machine. These go to the embedded viewer, never to the desktop.
fn is_local_link(url: &str) -> bool {
    resolve_file_link(url, Some(Path::new("/"))).is_some()
}

/// Whether a markdown link to `destination` is drawn as a link. Anything else, a
/// `mailto:`, a custom scheme or a bare `#fragment`, is plain text.
pub fn is_clickable_link(destination: &str) -> bool {
    is_web_url(destination) || is_local_link(destination)
}

/// Drops every `OpenUrl` command emitted since output command `from` that is not a web
/// address. For widgets that draw third-party text and never open a local file.
pub fn retain_web_only(ctx: &egui::Context, from: usize) {
    ctx.output_mut(|output| {
        let mut index = 0;
        output.commands.retain(|command| {
            let eligible = index >= from;
            index += 1;
            !(eligible
                && matches!(command, egui::OutputCommand::OpenUrl(open) if !is_web_url(&open.url)))
        });
    });
}

/// Asks the desktop to open `open`, unless it is not a web address. Returns whether
/// the request was made.
pub fn open_web_url(ctx: &egui::Context, open: egui::OpenUrl) -> bool {
    let allowed = is_web_url(&open.url);
    if allowed {
        ctx.open_url(open);
    }
    allowed
}

/// Drops the `OpenUrl` commands emitted since output command `from` that are neither
/// a web address nor a local-file link. Local-file links stay for the embedded
/// viewer (`core_client::local::take_links`), which takes them before the frame
/// ends; this is for widgets, such as markdown hyperlinks, that call
/// `ctx.open_url` themselves with whatever the text says.
pub fn retain_openable(ctx: &egui::Context, from: usize) {
    ctx.output_mut(|output| {
        let mut index = 0;
        output.commands.retain(|command| {
            let eligible = index >= from;
            index += 1;
            !(eligible
                && matches!(command, egui::OutputCommand::OpenUrl(open)
                    if !is_web_url(&open.url) && !is_local_link(&open.url)))
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: addresses with web and non-web schemes
    // When: each is checked
    // Then: only http and https addresses with a host are web URLs
    #[test]
    fn only_http_and_https_addresses_are_web_urls() {
        for url in [
            "http://example.com",
            "https://example.com/a?b=c#d",
            "HTTPS://Example.com",
        ] {
            assert!(is_web_url(url), "{url}");
        }
        for url in [
            "file:///etc/passwd",
            "file://otherhost/etc/hosts",
            "mailto:me@example.com",
            "javascript:alert(1)",
            "ssh://host/x",
            "vscode://file/etc/passwd",
            "x-custom-handler:run",
            "https:example.com",
            "https://",
            " https://example.com",
            "https://example.com/a b",
            "https://example.com/\n",
            "example.com",
            "src/main.rs",
            "",
        ] {
            assert!(!is_web_url(url), "{url:?}");
        }
    }

    // Given: web, local, bare fragment and foreign-scheme destinations
    // When: each is asked whether it is drawn as a link
    // Then: web and local ones (a path with a line or an anchor included) are, the
    //       others are plain text
    #[test]
    fn only_web_and_local_destinations_are_clickable() {
        for url in [
            "https://example.com",
            "src/main.rs#L3",
            "src/main.rs:3",
            "/etc/hosts",
            "file:///etc/hosts",
        ] {
            assert!(is_clickable_link(url), "{url}");
        }
        for url in [
            "#heading",
            "mailto:me@example.com",
            "file://otherhost/etc/hosts",
            "evil-scheme://run",
            "javascript:alert(1)",
        ] {
            assert!(!is_clickable_link(url), "{url}");
        }
    }

    // Given: web, local-file and foreign-scheme OpenUrl commands, and one emitted
    //        before `from`
    // When: the commands since `from` are swept
    // Then: web and local-file ones stay (the latter for the embedded viewer), the
    //       others and nothing earlier are dropped
    #[test]
    fn the_sweep_keeps_web_and_local_links_and_drops_the_rest() {
        let ctx = egui::Context::default();
        ctx.open_url(egui::OpenUrl::new_tab("mailto:early@example.com"));
        let from = ctx.output(|output| output.commands.len());
        for url in [
            "https://example.com",
            "file:///etc/hosts",
            "src/main.rs#L3",
            "file://otherhost/etc/hosts",
            "mailto:me@example.com",
            "evil-scheme://run",
        ] {
            ctx.open_url(egui::OpenUrl::same_tab(url));
        }

        retain_openable(&ctx, from);

        let kept: Vec<String> = ctx.output(|output| {
            output
                .commands
                .iter()
                .filter_map(|command| match command {
                    egui::OutputCommand::OpenUrl(open) => Some(open.url.clone()),
                    _ => None,
                })
                .collect()
        });
        assert_eq!(
            kept,
            [
                "mailto:early@example.com",
                "https://example.com",
                "file:///etc/hosts",
                "src/main.rs#L3"
            ]
        );
    }

    // Given: a web and a non-web address
    // When: each is opened through `open_web_url`
    // Then: only the web one reaches the output commands
    #[test]
    fn open_web_url_refuses_other_schemes() {
        let ctx = egui::Context::default();
        assert!(!open_web_url(
            &ctx,
            egui::OpenUrl::new_tab("mailto:me@example.com")
        ));
        assert!(open_web_url(
            &ctx,
            egui::OpenUrl::new_tab("https://example.com")
        ));
        ctx.output(|output| {
            assert!(matches!(&output.commands[..],
                [egui::OutputCommand::OpenUrl(open)] if open.url == "https://example.com"));
        });
    }
}
