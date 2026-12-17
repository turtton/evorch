//! The browser renders external images as links and linkifies URLs in prose.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

use crate::panes::web_link::is_web_url;

pub(super) fn links(source: &str) -> Cow<'_, str> {
    let mut edits = Vec::new();
    let mut text: Option<Range<usize>> = None;
    let mut image = None;
    let mut in_link = false;
    let mut in_code = false;
    for (event, range) in Parser::new_ext(source, Options::ENABLE_TABLES).into_offset_iter() {
        if matches!(event, Event::Text(_)) && image.is_none() && !in_link && !in_code {
            if let Some(text) = &mut text
                && range.start == text.end
            {
                text.end = range.end;
                continue;
            }
            if let Some(text) = text.replace(range) {
                bare_links(&source[text.clone()], text.start, &mut edits);
            }
            continue;
        }
        if let Some(text) = text.take() {
            bare_links(&source[text.clone()], text.start, &mut edits);
        }
        match event {
            Event::Start(Tag::Link { .. }) => in_link = true,
            Event::End(TagEnd::Link) => in_link = false,
            Event::Start(Tag::CodeBlock(_)) => in_code = true,
            Event::End(TagEnd::CodeBlock) => in_code = false,
            Event::Start(Tag::Image { dest_url, .. }) if image.is_none() => {
                image = Some((range.start, dest_url, String::new(), in_link, 1_u32));
            }
            Event::Start(Tag::Image { .. }) => {
                if let Some((_, _, _, _, depth)) = &mut image {
                    *depth += 1;
                }
            }
            Event::Text(value) | Event::Code(value) => {
                if let Some((_, _, alt, _, _)) = &mut image {
                    alt.push_str(&value);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, _, alt, _, _)) = &mut image {
                    alt.push(' ');
                }
            }
            Event::End(TagEnd::Image) => {
                if let Some((_, _, _, _, depth)) = &mut image {
                    *depth -= 1;
                    if *depth != 0 {
                        continue;
                    }
                }
                if let Some((start, url, alt, inside_link, _)) = image.take() {
                    let mut label = String::from("Image: ");
                    let alt = if alt.trim().is_empty() {
                        url.as_ref()
                    } else {
                        &alt
                    };
                    for ch in alt.chars() {
                        if ch.is_ascii_punctuation() {
                            let _ = write!(label, "&#{};", u32::from(ch));
                        } else {
                            label.push(ch);
                        }
                    }
                    let replacement = if !inside_link && is_web_url(&url) {
                        // Angle destinations also support parentheses. The parser has
                        // already decoded entities in the original destination.
                        let url = url
                            .replace('&', "&amp;")
                            .replace('\\', "&#92;")
                            .replace('<', "%3C")
                            .replace('>', "%3E");
                        format!("[{label}](<{url}>)")
                    } else {
                        label
                    };
                    edits.push((start..range.end, replacement));
                }
            }
            _ => {}
        }
    }
    if let Some(text) = text {
        bare_links(&source[text.clone()], text.start, &mut edits);
    }
    if edits.is_empty() {
        return Cow::Borrowed(source);
    }
    let mut result = String::with_capacity(source.len());
    let mut start = 0;
    for (range, replacement) in edits {
        result.push_str(&source[start..range.start]);
        result.push_str(&replacement);
        start = range.end;
    }
    result.push_str(&source[start..]);
    Cow::Owned(result)
}

fn bare_links(text: &str, offset: usize, edits: &mut Vec<(Range<usize>, String)>) {
    let mut cursor = 0;
    while let Some(at) = text[cursor..].find("://").map(|index| cursor + index) {
        cursor = at + 3;
        let start = if at >= 5 && text.as_bytes()[at - 5..at].eq_ignore_ascii_case(b"https") {
            at - 5
        } else if at >= 4 && text.as_bytes()[at - 4..at].eq_ignore_ascii_case(b"http") {
            at - 4
        } else {
            continue;
        };
        if text[..start].ends_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '\\') {
            continue;
        }
        let tail = &text[cursor..];
        let end = cursor
            + tail
                .bytes()
                .take_while(|ch| {
                    ch.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(ch)
                })
                .count();
        let mut url =
            text[start..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '*', '_', '~']);
        let opens = url.bytes().filter(|ch| *ch == b'(').count();
        let closes = url.bytes().filter(|ch| *ch == b')').count();
        for _ in opens..closes {
            let Some(shorter) = url.strip_suffix(')') else {
                break;
            };
            url = shorter;
        }
        if is_web_url(url) {
            edits.push((
                offset + start..offset + start + url.len(),
                format!("<{url}>"),
            ));
            cursor = end;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_prose_and_images_are_linkified() {
        let source = "(https://example.org/path(a)?x=1&y=2),\n\n\
            `https://example.org/code` [existing](https://example.org/link)\n\n\
            ![**alt**](https://example.org/a.png?x=1&y=2) ![local](file:///tmp/a)\n\n\
            [![wrapped](https://example.org/ignored)](https://example.org/outer)\n\n\
            ```\nhttps://example.org/fenced\n```";
        let prepared = links(source);
        let mut urls = Vec::new();
        for event in Parser::new(&prepared) {
            match event {
                Event::Start(Tag::Link { dest_url, .. }) => urls.push(dest_url.into_string()),
                Event::Start(Tag::Image { .. }) => panic!("image remained in {prepared}"),
                _ => {}
            }
        }
        assert_eq!(
            urls,
            [
                "https://example.org/path(a)?x=1&y=2",
                "https://example.org/link",
                "https://example.org/a.png?x=1&y=2",
                "https://example.org/outer",
            ],
            "{prepared}"
        );
    }
}
