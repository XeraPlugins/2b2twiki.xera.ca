//! Page title normalization, MediaWiki style.

use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};

pub const NAMESPACES: &[&str] = &[
    "Talk", "User", "User talk", "Project", "Project talk", "File", "File talk", "MediaWiki",
    "MediaWiki talk", "Template", "Template talk", "Help", "Help talk", "Category",
    "Category talk", "Module", "Module talk",
];

fn ucfirst(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

/// Normalize a title: underscores to spaces, trimmed, collapsed whitespace,
/// canonical namespace, first letter upper-cased. Returns None for invalid titles.
pub fn normalize(raw: &str) -> Option<String> {
    let mut s: String = raw.replace('_', " ");
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(i) = s.find('#') {
        s.truncate(i);
        s = s.trim().to_string();
    }
    let s = s.trim_start_matches(':').trim();
    if s.is_empty() || s.len() > 255 {
        return None;
    }
    if s.chars().any(|c| matches!(c, '<' | '>' | '[' | ']' | '{' | '}' | '|') || c.is_control()) {
        return None;
    }
    if let Some((ns, rest)) = s.split_once(':') {
        let ns_norm = ucfirst(&ns.trim().to_lowercase());
        let ns_norm = match ns_norm.as_str() {
            "Image" => "File".to_string(),
            "Image talk" => "File talk".to_string(),
            other => other.to_string(),
        };
        if let Some(canon) = NAMESPACES.iter().find(|n| n.eq_ignore_ascii_case(&ns_norm)) {
            let rest = rest.trim();
            if rest.is_empty() {
                return None;
            }
            return Some(format!("{}:{}", canon, ucfirst(rest)));
        }
    }
    Some(ucfirst(s))
}

pub fn namespace(title: &str) -> &str {
    if let Some((ns, _)) = title.split_once(':') {
        if NAMESPACES.contains(&ns) {
            return NAMESPACES.iter().find(|n| **n == ns).copied().unwrap_or("");
        }
    }
    ""
}

pub fn without_namespace(title: &str) -> &str {
    let ns = namespace(title);
    if ns.is_empty() {
        title
    } else {
        &title[ns.len() + 1..]
    }
}

const PATH_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'&')
    .add(b'+')
    .add(b'\'')
    .add(b'\\')
    .add(b'^')
    .add(b'|');

pub fn encode_path(s: &str) -> String {
    utf8_percent_encode(s, PATH_SET).to_string()
}

/// URL path for a title, e.g. `/wiki/Main_Page`.
pub fn url(title: &str) -> String {
    format!("/wiki/{}", encode_path(&title.replace(' ', "_")))
}

pub fn image_url(name: &str) -> String {
    format!("/images/{}", encode_path(&name.replace(' ', "_")))
}

pub fn anchor(s: &str) -> String {
    let t = s.trim().replace(' ', "_");
    let mut out = String::new();
    for ch in t.chars() {
        if ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':') {
            out.push(ch);
        } else {
            for b in ch.to_string().bytes() {
                out.push_str(&format!(".{:02X}", b));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn norm() {
        assert_eq!(normalize("main_page").as_deref(), Some("Main page"));
        assert_eq!(normalize("template:infobox base").as_deref(), Some("Template:Infobox base"));
        assert_eq!(normalize("Image:Spawn.png").as_deref(), Some("File:Spawn.png"));
        assert_eq!(normalize("2b2t: lore").as_deref(), Some("2b2t: lore"));
        assert_eq!(normalize("Foo#bar").as_deref(), Some("Foo"));
        assert_eq!(normalize("<x>"), None);
    }
}
