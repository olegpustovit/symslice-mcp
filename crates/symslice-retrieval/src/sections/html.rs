//! HTML to markdown-ish text for section extraction (no external HTML parser).

use super::Section;
use super::markdown::extract_markdown_sections;

/// Convert HTML to markdown-like text suitable for section extraction.
pub fn convert_html_to_markdown(html: &str) -> String {
    let stripped = strip_skipped_regions(html);
    html_to_markdown_lite(&stripped)
}

pub fn extract_html_sections(file_path: &str, source: &str) -> Vec<Section> {
    let markdown = convert_html_to_markdown(source);
    extract_markdown_sections(file_path, &markdown)
}

const SKIP_TAGS: &[&str] = &["script", "style", "nav", "footer", "head"];

fn strip_skipped_regions(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some((tag_end, tag_name, is_close)) = parse_tag_name(bytes, i) {
                if SKIP_TAGS.iter().any(|t| tag_name.eq_ignore_ascii_case(t)) {
                    if is_close {
                        i = tag_end;
                        continue;
                    }
                    if let Some(end) = find_matching_close(bytes, tag_end, &tag_name) {
                        i = end;
                        continue;
                    }
                }
                i = tag_end;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn parse_tag_name(bytes: &[u8], start: usize) -> Option<(usize, String, bool)> {
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let mut i = start + 1;
    let mut close = false;
    if bytes.get(i) == Some(&b'/') {
        close = true;
        i += 1;
    }
    if bytes.get(i) == Some(&b'!') {
        return None;
    }
    let name_start = i;
    while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
        i += 1;
    }
    if name_start == i {
        return None;
    }
    let name = String::from_utf8_lossy(&bytes[name_start..i]).to_ascii_lowercase();
    while i < bytes.len() && bytes[i] != b'>' {
        i += 1;
    }
    if bytes.get(i) != Some(&b'>') {
        return None;
    }
    Some((i + 1, name, close))
}

fn find_matching_close(bytes: &[u8], from: usize, tag: &str) -> Option<usize> {
    let mut i = from;
    let mut depth = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some((tag_end, name, is_close)) = parse_tag_name(bytes, i) {
                if name.eq_ignore_ascii_case(tag) {
                    if is_close {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return Some(tag_end);
                        }
                    } else {
                        depth += 1;
                    }
                }
                i = tag_end;
                continue;
            }
        }
        i += 1;
    }
    None
}

fn html_to_markdown_lite(html: &str) -> String {
    let mut out = String::new();
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut in_pre = false;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some((tag_end, tag, is_close)) = parse_tag_name(bytes, i) {
                match tag.as_str() {
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if !is_close => {
                        let level = tag[1..].parse::<usize>().unwrap_or(1);
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        out.push_str(&"#".repeat(level));
                        out.push(' ');
                    }
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" if is_close => {
                        out.push_str("\n\n");
                    }
                    "p" | "div" | "br" | "li" if is_close || tag == "br" => {
                        out.push_str("\n\n");
                    }
                    "pre" if !is_close => {
                        in_pre = true;
                        out.push_str("\n\n```\n");
                    }
                    "pre" if is_close => {
                        in_pre = false;
                        out.push_str("\n```\n\n");
                    }
                    "code" if !in_pre && !is_close => {
                        out.push('`');
                    }
                    "code" if !in_pre && is_close => {
                        out.push('`');
                    }
                    _ => {}
                }
                i = tag_end;
                continue;
            }
        }
        let ch = bytes[i] as char;
        if ch == '>' && i > 0 && bytes[i - 1] == b'-' {
            // skip dangling from failed comment parse
        } else if ch != '\r' {
            push_decoded_char(&mut out, html, &mut i);
            continue;
        }
        i += 1;
    }
    decode_entities(&mut out);
    collapse_blank_lines(&out)
}

fn push_decoded_char(out: &mut String, html: &str, i: &mut usize) {
    let ch = html[*i..].chars().next().unwrap_or('\0');
    if ch == '&' {
        if let Some((decoded, len)) = decode_entity_at(&html[*i..]) {
            out.push_str(decoded);
            *i += len;
            return;
        }
    }
    out.push(ch);
    *i += ch.len_utf8();
}

fn decode_entity_at(rest: &str) -> Option<(&'static str, usize)> {
    let mut end = 1;
    while end < rest.len() && rest.as_bytes()[end] != b';' {
        end += 1;
    }
    let entity = &rest[..=end];
    let decoded = match entity {
        "&amp;" => "&",
        "&lt;" => "<",
        "&gt;" => ">",
        "&quot;" => "\"",
        "&#39;" | "&apos;" => "\u{27}",
        "&nbsp;" => " ",
        _ => return None,
    };
    Some((decoded, entity.len()))
}

fn decode_entities(_out: &mut String) {}

fn collapse_blank_lines(text: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if lines.last().is_some_and(|l| !l.is_empty()) {
                lines.push("");
            }
        } else {
            lines.push(trimmed);
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_nav_footer_stripped() {
        let html = "<nav>x</nav><main><h1>T</h1><p>ok</p></main><script>no</script><footer>f</footer>";
        let md = convert_html_to_markdown(html);
        assert!(!md.contains("no"));
        assert!(!md.contains("f"));
        assert!(md.contains("ok"));
    }
}
