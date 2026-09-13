//! Preflight for HTML sent to Paper's `write_html`.
//!
//! Paper silently drops or mis-renders several HTML patterns: data-URI
//! `<img>` sources become 0x0 rects, empty nodes disappear, `<span>` elements
//! styled with `display: block` are flattened into the parent text node, and
//! local image paths only resolve through `paper-asset://` absolute URLs.
//! None of this fails the tool call, so without help here the first signal is
//! a wrong screenshot.
//!
//! [`prepare_html`] rewrites what can be fixed mechanically (local image paths
//! and base64 data-URI images become `paper-asset://` URLs) and collects
//! stderr warnings for the rest. Rewrites apply to `paper html`, batch
//! `htmlFile`/inline `html` steps, and generic `call write_html` payloads.

use std::{
    collections::hash_map::DefaultHasher,
    env, fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};

/// HTML after preflight, with notes (rewrites performed) and warnings
/// (suspicious patterns left as-is) for stderr. Stdout stays machine-readable.
pub struct PreparedHtml {
    pub html: String,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
}

/// Rewrite fixable patterns and lint the rest. `base_dir` resolves relative
/// `<img>` paths: the HTML file's parent directory, or the working directory
/// for stdin and inline payloads.
pub fn prepare_html(html: &str, base_dir: &Path) -> PreparedHtml {
    let mut notes = Vec::new();
    let mut warnings = Vec::new();
    let html = rewrite_image_sources(html, base_dir, &mut notes, &mut warnings);
    lint_html(&html, &mut warnings);
    let mut unique = Vec::new();
    for warning in warnings {
        if !unique.contains(&warning) {
            unique.push(warning);
        }
    }
    PreparedHtml {
        html,
        notes,
        warnings: unique,
    }
}

/// Print preflight notes and warnings to stderr, keeping stdout clean.
pub fn emit_preflight(prepared: &PreparedHtml) {
    for note in &prepared.notes {
        eprintln!("note: {note}");
    }
    for warning in &prepared.warnings {
        eprintln!("warning: {warning}");
    }
}

/// Working directory, falling back to `.` when it cannot be read.
pub fn working_dir() -> PathBuf {
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Base directory for `paper html` sources: `-` resolves against the working
/// directory, otherwise against the HTML file's parent directory.
pub fn base_dir_for_html_source(source: &str) -> PathBuf {
    if source == "-" {
        return working_dir();
    }
    base_dir_for_path(Path::new(source))
}

/// Base directory for a file on disk: its parent, or the working directory.
pub fn base_dir_for_path(path: &Path) -> PathBuf {
    match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.to_path_buf(),
        None => working_dir(),
    }
}

fn rewrite_image_sources(
    html: &str,
    base_dir: &Path,
    notes: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> String {
    let tags = find_tags(html, "img");
    if tags.is_empty() {
        return html.to_owned();
    }
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for tag in &tags {
        let text = &html[tag.start..tag.end];
        let Some(src) = parse_attrs(text)
            .into_iter()
            .find(|(name, _, _, _)| name == "src")
            .map(|(_, value, start, end)| (value, start, end))
        else {
            warnings.push("<img> without a src renders as an empty rect in Paper".to_owned());
            continue;
        };
        let (src, value_start, value_end) = src;
        let trimmed = src.trim();
        if trimmed.is_empty() {
            warnings.push("<img> with an empty src renders as an empty rect in Paper".to_owned());
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("data:") {
            match materialize_data_uri(trimmed) {
                Ok((url, path)) => {
                    notes.push(format!(
                        "materialized a data-URI <img> (Paper renders those as 0x0) to {} and rewrote src to {url}",
                        path.display()
                    ));
                    edits.push((tag.start + value_start, tag.start + value_end, url));
                }
                Err(reason) => warnings.push(format!(
                    "<img src=\"data:...\"> {reason}; Paper renders data-URI images as a 0x0 rect — use a paper-asset:///absolute/path or https:// URL instead"
                )),
            }
        } else if is_remote_url(&lower)
            || lower.starts_with("paper-asset://")
            || lower.starts_with("paper-gen://")
        {
            // Paper resolves these itself; leave them untouched.
        } else if has_url_scheme(trimmed) {
            warnings.push(format!(
                "<img src=\"{trimmed}\"> uses an unsupported URL scheme; Paper resolves https://, paper-asset://, and paper-gen:// URLs"
            ));
        } else {
            let (url, path, exists) = local_to_asset_url(trimmed, base_dir);
            notes.push(format!("rewrote local <img src=\"{trimmed}\"> to {url}"));
            if !exists {
                warnings.push(format!(
                    "<img src=\"{trimmed}\"> points at {} which does not exist; Paper will render a broken image",
                    path.display()
                ));
            }
            edits.push((tag.start + value_start, tag.start + value_end, url));
        }
    }
    apply_edits(html, &edits)
}

fn lint_html(html: &str, warnings: &mut Vec<String>) {
    lint_spans(html, warnings);
    if !find_tags(html, "table").is_empty() {
        warnings.push(
            "<table> is not supported by Paper; rebuild the layout with flexbox, padding, and gap"
                .to_owned(),
        );
    }
    for style in style_sources(html) {
        let normalized = normalize_style(&style);
        if normalized.contains("grid") {
            warnings.push(
                "display: grid is not supported by Paper; use flexbox with padding and gap"
                    .to_owned(),
            );
        }
        if has_display_value(&normalized, "inline") {
            warnings.push(
                "display: inline is not supported by Paper; use flexbox with padding and gap"
                    .to_owned(),
            );
        }
        if normalized.contains("margin") {
            warnings.push(
                "margin is not supported by Paper; use padding and gap for spacing".to_owned(),
            );
        }
    }
}

fn lint_spans(html: &str, warnings: &mut Vec<String>) {
    for tag in find_tags(html, "span") {
        let text = &html[tag.start..tag.end];
        let attrs = parse_attrs(text);
        if let Some(style) = attrs
            .iter()
            .find(|(name, _, _, _)| name == "style")
            .map(|(_, value, _, _)| value)
            && has_display_value(&normalize_style(style), "block")
        {
            warnings.push(
                "<span> with display: block is flattened into the parent text node by Paper; use a <div> for block-level elements"
                    .to_owned(),
            );
        }
        let self_closing = text.trim_end_matches('>').trim_end().ends_with('/');
        if self_closing {
            warnings.push(
                "empty <span> is dropped by Paper; add text content or use a sized <div>"
                    .to_owned(),
            );
        } else if let Some(close) = find_closing_tag(html, tag.end, "span") {
            let inner = &html[tag.end..close];
            if !inner.contains('<') && inner.trim().is_empty() {
                warnings.push(
                    "empty <span> is dropped by Paper; add text content or use a sized <div>"
                        .to_owned(),
                );
            }
        }
    }
}

/// Decode a base64 data-URI image into the shared temp asset directory and
/// return the `paper-asset://` URL plus the file path.
fn materialize_data_uri(src: &str) -> Result<(String, PathBuf), String> {
    let rest = src.split_at("data:".len()).1;
    let comma = rest
        .find(',')
        .ok_or_else(|| "it is missing the `,` separator between metadata and data".to_owned())?;
    let (meta, data) = rest.split_at(comma);
    let data = &data[1..];
    let mut meta_parts = meta.split(';');
    let mime = meta_parts.next().unwrap_or("").trim().to_ascii_lowercase();
    if !meta_parts.any(|part| part.eq_ignore_ascii_case("base64")) {
        return Err("only base64 data-URIs can be embedded".to_owned());
    }
    let extension = match mime.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        "image/avif" => "avif",
        _ if mime.is_empty() => {
            return Err("it has no MIME type".to_owned());
        }
        _ => {
            return Err(format!(
                "MIME type `{mime}` is not a supported image format"
            ));
        }
    };
    let compact: String = data.split_whitespace().collect();
    let bytes = STANDARD
        .decode(&compact)
        .map_err(|_| "it contains invalid base64 data".to_owned())?;
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    let digest = hasher.finish();
    let directory = env::temp_dir().join("paper-cli-assets");
    fs::create_dir_all(&directory)
        .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
    let path = directory.join(format!("img-{digest:016x}.{extension}"));
    if !path.is_file() {
        fs::write(&path, &bytes)
            .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    }
    Ok((asset_url(&path), path))
}

/// Resolve a local `<img>` path against `base_dir` and map it to the
/// `paper-asset://` absolute URL Paper requires, reporting the resolved path
/// and whether the file exists.
fn local_to_asset_url(src: &str, base_dir: &Path) -> (String, PathBuf, bool) {
    let joined = if let Some(rest) = src.strip_prefix("~/") {
        match home_dir() {
            Some(home) => home.join(rest),
            None => base_dir.join(src),
        }
    } else {
        let candidate = PathBuf::from(src);
        if candidate.is_absolute() {
            candidate
        } else {
            base_dir.join(candidate)
        }
    };
    let exists = joined.is_file();
    let resolved = fs::canonicalize(&joined).unwrap_or(joined);
    let url = asset_url(&resolved);
    (url, resolved, exists)
}

fn asset_url(path: &Path) -> String {
    format!(
        "paper-asset://{}",
        path.to_string_lossy().replace('\\', "/")
    )
}

fn home_dir() -> Option<PathBuf> {
    env::var("HOME")
        .or_else(|_| env::var("USERPROFILE"))
        .map(PathBuf::from)
        .ok()
}

fn is_remote_url(lower_src: &str) -> bool {
    lower_src.starts_with("http://")
        || lower_src.starts_with("https://")
        || lower_src.starts_with("//")
}

/// True when the value carries a URL scheme (`scheme:...`), excluding Windows
/// drive prefixes such as `C:/` or `C:\` which are local paths.
fn has_url_scheme(src: &str) -> bool {
    let bytes = src.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    match src.find(':') {
        Some(colon) => !src[..colon].contains('/'),
        None => false,
    }
}

fn normalize_style(style: &str) -> String {
    style
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<String>()
}

/// True when the whitespace-stripped, lowercased style sets `display` to
/// exactly `value`. A boundary check keeps `inline-block` from matching
/// `inline`.
fn has_display_value(normalized: &str, value: &str) -> bool {
    let needle = format!("display:{value}");
    let bytes = normalized.as_bytes();
    let mut from = 0;
    while let Some(offset) = normalized[from..].find(&needle) {
        let after = from + offset + needle.len();
        match bytes.get(after) {
            None => return true,
            Some(next) if !next.is_ascii_alphanumeric() && *next != b'-' => return true,
            _ => {}
        }
        from = after;
    }
    false
}

/// Every inline `style` attribute value plus every `<style>` block body.
fn style_sources(html: &str) -> Vec<String> {
    let mut sources = Vec::new();
    for tag in find_tags(html, "style") {
        if let Some(close) = find_closing_tag(html, tag.end, "style") {
            sources.push(html[tag.end..close].to_owned());
        }
    }
    for tag in all_tags(html) {
        let text = &html[tag.start..tag.end];
        for (name, value, _, _) in parse_attrs(text) {
            if name == "style" && !value.trim().is_empty() {
                sources.push(value);
            }
        }
    }
    sources
}

struct TagRef {
    start: usize,
    end: usize,
}

/// Byte ranges (`<` through one past `>`) of every opening tag named `name`,
/// matched case-insensitively. Comments and `<script>` bodies are skipped so
/// markup-looking text inside them is never rewritten or linted.
fn find_tags(html: &str, name: &str) -> Vec<TagRef> {
    let bytes = html.as_bytes();
    let wanted = name.as_bytes();
    let mut tags = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(next) = skip_special(html, bytes, i) {
            i = next;
            continue;
        }
        if bytes[i] == b'<'
            && tag_name_matches(bytes, i, wanted)
            && tag_boundary(bytes, i + 1 + wanted.len())
            && let Some(end) = tag_end(bytes, i)
        {
            tags.push(TagRef { start: i, end });
            i = end;
            continue;
        }
        i += 1;
    }
    tags
}

/// Byte ranges of every opening tag (any name), with the same comment and
/// `<script>` skipping as [`find_tags`].
fn all_tags(html: &str) -> Vec<TagRef> {
    let bytes = html.as_bytes();
    let mut tags = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(next) = skip_special(html, bytes, i) {
            i = next;
            continue;
        }
        if bytes[i] == b'<'
            && bytes
                .get(i + 1)
                .is_some_and(|next| next.is_ascii_alphabetic())
            && let Some(end) = tag_end(bytes, i)
        {
            tags.push(TagRef { start: i, end });
            i = end;
            continue;
        }
        i += 1;
    }
    tags
}

/// Offset of the `<` starting the closing tag `</name>`, or `None`.
fn find_closing_tag(html: &str, from: usize, name: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let wanted = name.as_bytes();
    let mut i = from;
    while i + 2 + wanted.len() <= bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + 2 + wanted.len()].eq_ignore_ascii_case(wanted)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Skip comments and whole `<script>...</script>` blocks starting at `i`.
fn skip_special(html: &str, bytes: &[u8], i: usize) -> Option<usize> {
    if bytes[i] != b'<' {
        return None;
    }
    if bytes.len() >= i + 4 && &bytes[i..i + 4] == b"<!--" {
        let mut j = i + 4;
        while j + 3 <= bytes.len() {
            if &bytes[j..j + 3] == b"-->" {
                return Some(j + 3);
            }
            j += 1;
        }
        return Some(bytes.len());
    }
    if tag_name_matches(bytes, i, b"script") && tag_boundary(bytes, i + 1 + b"script".len()) {
        let end = tag_end(bytes, i).unwrap_or(bytes.len());
        if let Some(close) = find_closing_tag(html, end, "script") {
            return tag_end(bytes, close).or(Some(bytes.len()));
        }
        return Some(bytes.len());
    }
    None
}

fn tag_name_matches(bytes: &[u8], at: usize, wanted: &[u8]) -> bool {
    if bytes.len() < at + 1 + wanted.len() {
        return false;
    }
    bytes[at + 1..at + 1 + wanted.len()].eq_ignore_ascii_case(wanted)
}

fn tag_boundary(bytes: &[u8], at: usize) -> bool {
    match bytes.get(at) {
        None => true,
        Some(next) => matches!(next, b'/' | b'>' | b' ' | b'\t' | b'\n' | b'\r'),
    }
}

/// Offset one past the `>` closing the tag opened at `start`, honoring quotes.
fn tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    let mut i = start + 1;
    while i < bytes.len() {
        let byte = bytes[i];
        match quote {
            Some(open) => {
                if byte == open {
                    quote = None;
                }
            }
            None => match byte {
                b'\'' | b'"' => quote = Some(byte),
                b'>' => return Some(i + 1),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

/// Parse a tag's attributes into `(lowercased name, value, value start, value
/// end)`, with offsets relative to the tag start. Valueless attributes carry
/// an empty value.
fn parse_attrs(tag: &str) -> Vec<(String, String, usize, usize)> {
    let bytes = tag.as_bytes();
    let mut attrs = Vec::new();
    let mut i = 1;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' && bytes[i] != b'>'
    {
        i += 1;
    }
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'>' {
            break;
        }
        if bytes[i] == b'/' {
            i += 1;
            continue;
        }
        let name_start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':' | b'.'))
        {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let name = tag[name_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let value_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                let value_end = i;
                attrs.push((
                    name,
                    tag[value_start..value_end].to_owned(),
                    value_start,
                    value_end,
                ));
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let value_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                let mut value_end = i;
                if value_end > value_start && bytes[value_end - 1] == b'/' {
                    value_end -= 1;
                }
                attrs.push((
                    name,
                    tag[value_start..value_end].to_owned(),
                    value_start,
                    value_end,
                ));
            }
        } else {
            attrs.push((name, String::new(), i, i));
        }
    }
    attrs
}

fn apply_edits(html: &str, edits: &[(usize, usize, String)]) -> String {
    if edits.is_empty() {
        return html.to_owned();
    }
    let mut output = String::with_capacity(html.len());
    let mut cursor = 0;
    for (start, end, replacement) in edits {
        output.push_str(&html[cursor..*start]);
        output.push_str(replacement);
        cursor = *end;
    }
    output.push_str(&html[cursor..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_DATA_URI: &str = "data:image/png;base64,iVBORw0KGgo=";

    fn check(html: &str) -> PreparedHtml {
        prepare_html(html, Path::new("/base"))
    }

    #[test]
    fn plain_html_passes_through_untouched() {
        let prepared = check("<div style=\"display: flex;\"><p>Hello</p></div>");
        assert_eq!(
            prepared.html,
            "<div style=\"display: flex;\"><p>Hello</p></div>"
        );
        assert!(prepared.notes.is_empty());
        assert!(prepared.warnings.is_empty());
    }

    #[test]
    fn relative_image_path_is_rewritten_to_paper_asset_url() {
        let directory = tempfile::tempdir().unwrap();
        let asset = directory.path().join("assets").join("photo.jpg");
        fs::create_dir_all(asset.parent().unwrap()).unwrap();
        fs::write(&asset, b"fake-jpeg").unwrap();

        let html = "<img src=\"assets/photo.jpg\" style=\"width: 100px\" />";
        let prepared = prepare_html(html, directory.path());
        let canonical = fs::canonicalize(&asset).unwrap();

        assert_eq!(prepared.warnings, Vec::<String>::new());
        assert_eq!(prepared.notes.len(), 1);
        assert!(prepared.notes[0].contains("rewrote local"));
        assert!(
            prepared.html.contains(&format!(
                "paper-asset://{}",
                canonical.to_string_lossy().replace('\\', "/")
            )),
            "unexpected html: {}",
            prepared.html
        );
        assert!(!prepared.html.contains("src=\"assets/photo.jpg\""));
    }

    #[test]
    fn missing_local_image_is_rewritten_with_a_warning() {
        let prepared = check("<img src=\"nope.png\" />");
        assert_eq!(prepared.notes.len(), 1);
        assert_eq!(prepared.warnings.len(), 1);
        assert!(prepared.warnings[0].contains("does not exist"));
        assert!(prepared.html.contains("paper-asset:///base/nope.png"));
    }

    #[test]
    fn absolute_image_path_is_rewritten_to_paper_asset_url() {
        let prepared = check("<img src='/tmp/shot.png'>");
        assert!(prepared.html.contains("paper-asset:///tmp/shot.png"));
        assert_eq!(prepared.notes.len(), 1);
    }

    #[test]
    fn remote_and_paper_urls_are_left_alone() {
        for src in [
            "https://example.com/a.png",
            "http://example.com/a.png",
            "//example.com/a.png",
            "paper-asset:///tmp/a.png",
            "paper-gen://model?prompt=a",
        ] {
            let html = format!("<img src=\"{src}\" />");
            let prepared = check(&html);
            assert_eq!(prepared.html, html, "src {src} should pass through");
            assert!(prepared.notes.is_empty());
            assert!(prepared.warnings.is_empty());
        }
    }

    #[test]
    fn unsupported_img_scheme_warns_without_rewriting() {
        let html = "<img src=\"ftp://example.com/a.png\" />";
        let prepared = check(html);
        assert_eq!(prepared.html, html);
        assert!(prepared.notes.is_empty());
        assert_eq!(prepared.warnings.len(), 1);
        assert!(prepared.warnings[0].contains("unsupported URL scheme"));
    }

    #[test]
    fn img_without_src_warns() {
        let prepared = check("<div><img style=\"width: 10px\" /></div>");
        assert_eq!(prepared.warnings.len(), 1);
        assert!(prepared.warnings[0].contains("without a src"));
    }

    #[test]
    fn data_uri_image_is_materialized_to_a_temp_asset() {
        let html = format!("<img src=\"{PNG_DATA_URI}\" />");
        let prepared = check(&html);
        assert!(prepared.warnings.is_empty());
        assert_eq!(prepared.notes.len(), 1);
        assert!(prepared.notes[0].contains("0x0"));

        let url = prepared.html;
        let path = url
            .split_once("paper-asset://")
            .expect("rewritten src should be a paper-asset URL")
            .1
            .trim_end_matches("\" />");
        let bytes = fs::read(path).expect("materialized asset should exist");
        assert_eq!(bytes, [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        assert!(path.ends_with(".png"));
    }

    #[test]
    fn non_base64_data_uri_warns_and_is_left_alone() {
        let html = "<img src=\"data:image/png,hello\" />";
        let prepared = check(html);
        assert_eq!(prepared.html, html);
        assert!(prepared.notes.is_empty());
        assert_eq!(prepared.warnings.len(), 1);
        assert!(prepared.warnings[0].contains("0x0"));
    }

    #[test]
    fn empty_spans_warn_while_content_spans_stay_quiet() {
        let prepared = check("<span style=\"display: inline-block\"></span>");
        assert_eq!(prepared.warnings.len(), 1);
        assert!(prepared.warnings[0].contains("empty <span>"));

        let prepared = check("<span style=\"display: inline-block\" />");
        assert_eq!(prepared.warnings.len(), 1);

        for quiet in [
            "<span>cursor</span>",
            "<span>&nbsp;</span>",
            "<span> <b>x</b> </span>",
            "<div></div>",
        ] {
            assert!(check(quiet).warnings.is_empty(), "{quiet} should not warn");
        }
    }

    #[test]
    fn block_span_warns_but_block_div_does_not() {
        let prepared = check("<span style=\"display: block; color: red\">Hi</span>");
        assert_eq!(prepared.warnings.len(), 1);
        assert!(prepared.warnings[0].contains("use a <div>"));

        let prepared = check("<span STYLE=\"DISPLAY:BLOCK\">Hi</span>");
        assert_eq!(prepared.warnings.len(), 1);

        let prepared = check("<div style=\"display: block\">Hi</div>");
        assert!(prepared.warnings.is_empty());

        let prepared = check("<span style=\"display: inline-block\">Hi</span>");
        assert!(prepared.warnings.is_empty());
    }

    #[test]
    fn unsupported_layout_warns_from_attributes_and_style_blocks() {
        let prepared = check("<div style=\"display: grid; gap: 8px\">x</div>");
        assert!(
            prepared
                .warnings
                .iter()
                .any(|w| w.contains("display: grid"))
        );

        let prepared = check("<style>.a { display: inline; margin-top: 4px }</style>");
        assert!(
            prepared
                .warnings
                .iter()
                .any(|w| w.contains("display: inline"))
        );
        assert!(prepared.warnings.iter().any(|w| w.contains("margin")));

        let prepared = check("<div style=\"margin: 0 auto\">x</div>");
        assert!(prepared.warnings.iter().any(|w| w.contains("margin")));

        // `inline-block` must not trip the `display: inline` warning.
        let prepared = check("<span style=\"display: inline-block\">x</span>");
        assert!(prepared.warnings.iter().all(|w| !w.contains("inline")));
    }

    #[test]
    fn tables_warn() {
        let prepared = check("<table><tr><td>x</td></tr></table>");
        assert_eq!(prepared.warnings.len(), 1);
        assert!(prepared.warnings[0].contains("<table>"));
    }

    #[test]
    fn markup_inside_comments_and_scripts_is_ignored() {
        let html =
            "<!-- <img src=\"x.png\"> --><script>const s = \"<img src=y.png>\";</script><p>ok</p>";
        let prepared = check(html);
        assert_eq!(prepared.html, html);
        assert!(prepared.notes.is_empty());
        assert!(prepared.warnings.is_empty());
    }

    #[test]
    fn tag_matching_is_case_insensitive_and_quote_aware() {
        let directory = tempfile::tempdir().unwrap();
        let html = "<IMG SRC=a.png STYLE=\"width: 1px\"/>";
        let prepared = prepare_html(html, directory.path());
        assert!(prepared.html.contains("paper-asset://"));
        assert!(prepared.html.contains("STYLE=\"width: 1px\""));

        let html = "<img alt=\"a > b\" src=\"https://example.com/x.png\" />";
        let prepared = check(html);
        assert_eq!(prepared.html, html);
    }

    #[test]
    fn windows_drive_paths_are_local_not_schemes() {
        assert!(!has_url_scheme("C:/Users/a/b.png"));
        assert!(!has_url_scheme("C:\\Users\\a\\b.png"));
        assert!(has_url_scheme("ftp://example.com/a.png"));
        assert!(!has_url_scheme("assets/a.png"));
        assert!(!has_url_scheme("/tmp/a.png"));
    }

    #[test]
    fn base_dir_prefers_the_html_files_parent() {
        assert_eq!(
            base_dir_for_html_source("-"),
            working_dir(),
            "stdin resolves against the working directory"
        );
        assert_eq!(
            base_dir_for_html_source("hero.html"),
            working_dir(),
            "bare filenames resolve against the working directory"
        );
        assert_eq!(
            base_dir_for_html_source("pages/hero.html"),
            PathBuf::from("pages")
        );
    }
}
