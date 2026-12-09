use std::collections::HashMap;
use std::path::{Path, PathBuf};

use html5gum::{DefaultEmitter, Token, Tokenizer};
use percent_encoding::percent_decode_str;
use pulldown_cmark::{html, CowStr, Event, Options, Parser, Tag, TagEnd};
use pulldown_cmark_escape::escape_html;

const LOCAL_FILE_ROUTE_PREFIX: &str = "/__md_tool/file/";

pub fn render(markdown: &str, base_dir: Option<&Path>) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_SMART_PUNCTUATION);
    options.insert(Options::ENABLE_MATH);

    let parser = Parser::new_ext(markdown, options).map(|event| rewrite_event(event, base_dir));
    let mut events: Vec<Event<'_>> = parser.collect();
    add_heading_ids(&mut events);
    let has_raw_html = events
        .iter()
        .any(|event| matches!(event, Event::Html(_) | Event::InlineHtml(_)));

    let mut html_output = String::with_capacity(markdown.len().saturating_add(markdown.len() / 2));
    html::push_html(&mut html_output, events.into_iter());
    if has_raw_html {
        rewrite_html_image_sources(html_output, base_dir)
    } else {
        html_output
    }
}

fn rewrite_html_image_sources(html: String, base_dir: Option<&Path>) -> String {
    let mut emitter = DefaultEmitter::<usize>::new_with_span();
    emitter.naively_switch_states(true);
    let mut output = String::new();
    let mut copied_until = 0;

    for token in Tokenizer::new_with_emitter(html.as_str(), emitter).flatten() {
        let Token::StartTag(tag) = token else {
            continue;
        };
        if tag.name != b"img" {
            continue;
        }
        let Some(src) = tag.attributes.get(b"src".as_slice()) else {
            continue;
        };
        let Ok(destination) = std::str::from_utf8(&src.value) else {
            continue;
        };
        let Some(url) = local_image_url(destination, base_dir) else {
            continue;
        };

        let Some(attribute) = html.get(src.span.start..src.span.end) else {
            continue;
        };
        // html5gum includes the trailing delimiter in unquoted attribute spans.
        let end = match attribute.as_bytes().last() {
            Some(b'\'' | b'"') => src.span.end,
            Some(b'>' | b'\t' | b'\n' | b'\r' | b'\x0c' | b' ') => src.span.end - 1,
            _ => continue,
        };
        let Some(before) = html.get(copied_until..src.span.start) else {
            continue;
        };
        output.push_str(before);
        output.push_str("src=\"");
        escape_html(&mut output, &url).expect("writing to a String is infallible");
        output.push('"');
        copied_until = end;
    }

    if copied_until == 0 {
        return html;
    }
    output.push_str(&html[copied_until..]);
    output
}

/// Build an anchor slug matching the plugin's TOC generator (`lua/md-tool/toc.lua`):
/// lowercase, drop everything that is not ASCII alphanumeric / whitespace / hyphen,
/// then turn whitespace into hyphens. Keeping this in sync ensures `:MdTool toc`
/// links resolve against the headings rendered in the preview.
fn slugify(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii_whitespace() {
            out.push('-');
        } else if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == '-' {
            out.push('-');
        }
        // any other character (punctuation, non-ASCII, ...) is dropped
    }
    out
}

/// Assign `id` attributes to headings so in-document anchor links (e.g. a table
/// of contents) can jump to them. Duplicate slugs get `-1`, `-2`, ... suffixes,
/// matching both GitHub and the plugin's own TOC numbering.
fn add_heading_ids(events: &mut [Event<'_>]) {
    let mut seen: HashMap<String, u32> = HashMap::new();

    for i in 0..events.len() {
        let needs_id = matches!(
            &events[i],
            Event::Start(Tag::Heading { id, .. }) if id.is_none()
        );
        if !needs_id {
            continue;
        }

        let mut text = String::new();
        for event in &events[i + 1..] {
            match event {
                Event::End(TagEnd::Heading(_)) => break,
                Event::Text(t) | Event::Code(t) => text.push_str(t),
                _ => {}
            }
        }

        let base = slugify(&text);
        if base.is_empty() {
            continue;
        }

        let count = seen.entry(base.clone()).or_insert(0);
        let anchor = if *count > 0 {
            format!("{base}-{count}")
        } else {
            base.clone()
        };
        *count += 1;

        if let Event::Start(Tag::Heading { id, .. }) = &mut events[i] {
            *id = Some(CowStr::from(anchor));
        }
    }
}

fn rewrite_event<'a>(event: Event<'a>, base_dir: Option<&Path>) -> Event<'a> {
    match event {
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Image {
            link_type,
            dest_url: rewrite_image_dest_url(dest_url, base_dir),
            title,
            id,
        }),
        other => other,
    }
}

fn rewrite_image_dest_url(dest_url: CowStr<'_>, base_dir: Option<&Path>) -> CowStr<'static> {
    let destination = dest_url.into_string();
    CowStr::from(local_image_url(&destination, base_dir).unwrap_or(destination))
}

fn local_image_url(destination: &str, base_dir: Option<&Path>) -> Option<String> {
    let (path, suffix) = resolve_local_image_path(destination, base_dir)?;
    let encoded = hex_encode(path.to_string_lossy().as_bytes());
    Some(format!("{LOCAL_FILE_ROUTE_PREFIX}{encoded}{suffix}"))
}

fn resolve_local_image_path<'a>(
    destination: &'a str,
    base_dir: Option<&Path>,
) -> Option<(PathBuf, &'a str)> {
    let trimmed = destination.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with(LOCAL_FILE_ROUTE_PREFIX)
    {
        return None;
    }

    let (path_part, suffix) = split_suffix(trimmed);
    if path_part.is_empty() {
        return None;
    }

    if let Some(path) = file_uri_to_path(path_part) {
        return Some((path, suffix));
    }

    if has_non_file_scheme(path_part) {
        return None;
    }

    let decoded = percent_decode_str(path_part).decode_utf8().ok()?;
    let path = Path::new(decoded.as_ref());
    if is_windows_absolute(&decoded) || path.is_absolute() {
        return Some((path.to_path_buf(), suffix));
    }

    base_dir.map(|dir| (dir.join(path), suffix))
}

fn split_suffix(value: &str) -> (&str, &str) {
    let mut suffix_index = value.len();

    if let Some(index) = value.find('#') {
        suffix_index = suffix_index.min(index);
    }
    if let Some(index) = value.find('?') {
        suffix_index = suffix_index.min(index);
    }

    value.split_at(suffix_index)
}

fn file_uri_to_path(value: &str) -> Option<PathBuf> {
    let rest = value.strip_prefix("file://")?;
    let without_authority = rest.strip_prefix("localhost/").unwrap_or(rest);
    let decoded = percent_decode_str(without_authority).decode_utf8().ok()?;

    #[cfg(windows)]
    let normalized = decoded
        .strip_prefix('/')
        .filter(|path| is_windows_absolute(path))
        .unwrap_or(decoded.as_ref());

    #[cfg(not(windows))]
    let normalized = decoded.as_ref();

    Some(PathBuf::from(normalized))
}

fn has_non_file_scheme(value: &str) -> bool {
    let Some(index) = value.find(':') else {
        return false;
    };

    let scheme = &value[..index];
    if scheme.len() == 1 && scheme.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return false;
    }

    !scheme.is_empty()
        && scheme
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

fn is_windows_absolute(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(char::from_digit((byte >> 4) as u32, 16).expect("valid hex"));
        encoded.push(char::from_digit((byte & 0x0f) as u32, 16).expect("valid hex"));
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::{hex_encode, render};
    use std::path::Path;

    #[test]
    fn rewrites_relative_local_image_paths() {
        let html = render(
            "![alt](<./images/test image.png>)",
            Some(Path::new("/tmp/project")),
        );
        let expected = format!(
            "src=\"/__md_tool/file/{}\"",
            hex_encode(b"/tmp/project/./images/test image.png")
        );
        assert!(html.contains(&expected), "{html}");
    }

    #[test]
    fn rewrites_local_images_in_html_blocks() {
        let markdown =
            "<p align=\"center\">\n  <img src=\"docs/logo.png\" alt=\"Logo\" width=\"160\">\n</p>";
        let html = render(markdown, Some(Path::new("/tmp/project")));
        let expected = format!(
            r#"<img src="/__md_tool/file/{}" alt="Logo" width="160">"#,
            hex_encode(b"/tmp/project/docs/logo.png")
        );
        assert!(html.contains(&expected), "{html}");
    }

    #[test]
    fn preserves_the_delimiter_after_an_unquoted_local_src() {
        let html = render(
            "<img src=docs/logo.png width=160> <img src=docs/logo.png>",
            Some(Path::new("/tmp/project")),
        );
        let path = hex_encode(b"/tmp/project/docs/logo.png");
        let expected = format!(
            r#"<img src="/__md_tool/file/{path}" width=160> <img src="/__md_tool/file/{path}">"#
        );
        assert!(html.contains(&expected), "{html}");
    }

    #[test]
    fn rewrites_inline_html_image_urls_with_escaped_paths() {
        let markdown = "Logo <IMG SRC='docs/%E5%9B%BE%20A&amp;B.png?size=2&amp;v=1#logo'>";
        let html = render(markdown, Some(Path::new("/tmp/project")));
        let expected = format!(
            r#"/__md_tool/file/{}?size=2&amp;v=1#logo"#,
            hex_encode("/tmp/project/docs/图 A&B.png".as_bytes())
        );
        assert!(html.contains(&expected), "{html}");
    }

    #[test]
    fn keeps_remote_html_images_and_rewrites_markdown_images_in_the_same_document() {
        let markdown = "<img src=https://example.com/test.png>\n\n![alt](docs/logo.png)";
        let html = render(markdown, Some(Path::new("/tmp/project")));
        let expected = format!(
            r#"src="/__md_tool/file/{}""#,
            hex_encode(b"/tmp/project/docs/logo.png")
        );
        assert!(
            html.contains("<img src=https://example.com/test.png>"),
            "{html}"
        );
        assert!(html.contains(&expected), "{html}");
    }

    #[test]
    fn keeps_remote_image_paths_unchanged() {
        let html = render(
            "![alt](https://example.com/test.png)",
            Some(Path::new("/tmp/project")),
        );
        assert!(
            html.contains("src=\"https://example.com/test.png\""),
            "{html}"
        );
    }

    #[test]
    fn adds_heading_ids_matching_toc_slugs() {
        let html = render(
            "## 1. FPLIER: Federated Pathway-Level Information Extractor",
            None,
        );
        assert!(
            html.contains(r#"<h2 id="1-fplier-federated-pathway-level-information-extractor">"#),
            "{html}"
        );
    }

    #[test]
    fn deduplicates_heading_ids() {
        let html = render("# Intro\n\n# Intro\n\n# Intro", None);
        assert!(html.contains(r#"<h1 id="intro">"#), "{html}");
        assert!(html.contains(r#"<h1 id="intro-1">"#), "{html}");
        assert!(html.contains(r#"<h1 id="intro-2">"#), "{html}");
    }

    #[test]
    fn rewrites_reference_style_images() {
        let markdown = "![alt][img]\n\n[img]: assets/pic.png";
        let html = render(markdown, Some(Path::new("/tmp/project")));
        let expected = format!(
            "src=\"/__md_tool/file/{}\"",
            hex_encode(b"/tmp/project/assets/pic.png")
        );
        assert!(html.contains(&expected), "{html}");
    }
}
