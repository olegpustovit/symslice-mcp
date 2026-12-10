//! HTML to Markdown for document section extraction.

use super::Section;
use super::markdown::extract_markdown_sections;

pub fn convert_html_to_markdown(mut html: &str) -> String {
    let mut out = String::new();
    let mut in_pre = false;
    while !html.is_empty() {
        let open = html.find('<').unwrap_or(html.len());
        append_text(&mut out, &html[..open]);
        html = &html[open..];
        if html.is_empty() {
            break;
        }
        if let Some(comment) = html.strip_prefix("<!--") {
            html = comment.split_once("-->").map_or("", |(_, rest)| rest);
        } else if let Some((tag, rest)) = split_tag(html) {
            html = rest;
            let (tag, closing) = tag
                .strip_prefix('/')
                .map_or((tag, false), |name| (name, true));
            match (tag.to_ascii_lowercase().as_str(), closing) {
                ("script" | "style" | "nav" | "footer" | "head", false) => {
                    html = &html[skipped_region_len(html, tag)..];
                }
                (heading @ ("h1" | "h2" | "h3" | "h4" | "h5" | "h6"), false) => {
                    out.push_str("\n\n");
                    for _ in b'0'..heading.as_bytes()[1] {
                        out.push('#');
                    }
                    out.push(' ');
                }
                ("h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div" | "li", true)
                | ("br", _) => out.push_str("\n\n"),
                ("pre", false) => {
                    in_pre = true;
                    out.push_str("\n\n");
                    out.push_str(FENCE);
                    out.push('\n');
                }
                ("pre", true) => {
                    in_pre = false;
                    out.push('\n');
                    out.push_str(FENCE);
                    out.push_str("\n\n");
                }
                ("code", _) if !in_pre => out.push('`'),
                _ => {}
            }
        } else {
            out.push('<');
            html = &html[1..];
        }
    }
    out
}

const FENCE: &str = "```";

pub fn extract_html_sections(file_path: &str, source: &str) -> Vec<Section> {
    extract_markdown_sections(file_path, &convert_html_to_markdown(source))
}

fn split_tag(html: &str) -> Option<(&str, &str)> {
    let body = html.strip_prefix('<')?;
    let name = body.trim_start_matches('/');
    if !(name.starts_with('!') || name.starts_with(|ch: char| ch.is_ascii_alphabetic())) {
        return None;
    }
    let mut quote = None;
    for (index, byte) in body.bytes().enumerate() {
        match (quote, byte) {
            (None, b'\'' | b'"') => quote = Some(byte),
            (Some(current), _) if byte == current => quote = None,
            (None, b'>') => {
                let tag = &body[..index];
                let end = tag
                    .find(|ch: char| ch.is_ascii_whitespace())
                    .unwrap_or(index);
                return Some((tag[..end].trim_end_matches('/'), &body[index + 1..]));
            }
            (None, b'<') => return None,
            _ => {}
        }
    }
    None
}

fn skipped_region_len(mut html: &str, name: &str) -> usize {
    let total = html.len();
    let raw = name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style");
    let mut depth = 1;
    while let Some(open) = html.find('<') {
        html = &html[open..];
        if let Some((tag, rest)) = split_tag(html) {
            html = rest;
            if tag
                .strip_prefix('/')
                .is_some_and(|tag| tag.eq_ignore_ascii_case(name))
            {
                depth -= 1;
                if depth == 0 {
                    return total - html.len();
                }
            } else if !raw && tag.eq_ignore_ascii_case(name) {
                depth += 1;
            }
        } else {
            html = &html[1..];
        }
    }
    total
}

fn append_text(out: &mut String, mut text: &str) {
    while let Some(start) = text.find('&') {
        out.push_str(&text[..start]);
        text = &text[start + 1..];
        if let Some(end) = text.find(';').filter(|&end| end <= 16)
            && let Some(decoded) = decode_entity(&text[..end])
        {
            out.push(decoded);
            text = &text[end + 1..];
        } else {
            out.push('&');
        }
    }
    out.push_str(text);
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => {
            let numeric = entity.strip_prefix('#')?;
            let code = if let Some(hex) = numeric.strip_prefix(['x', 'X']) {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                numeric.parse().ok()?
            };
            char::from_u32(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_document_chrome_and_preserves_utf8_and_entities() {
        let html = "<nav>x<nav>y</nav></nav><!-- z --><h1 title='>'>Café</h1><p>日本語 &#x2713; &amp</p><script>hidden</script><footer>footer</footer>";
        let md = convert_html_to_markdown(html);
        assert_eq!(md.trim(), "# Café\n\n日本語 ✓ &amp");
    }
}
