//! A MediaWiki-flavoured wikitext renderer.
//!
//! Supports templates with parameters and the common parser functions,
//! links, files, galleries, tables, lists, headings + TOC, references and a
//! whitelist of HTML tags. Output is sanitized with ammonia, so user edits
//! cannot inject scripts. Lua modules (`{{#invoke:}}`) are not supported;
//! pages imported from Miraheze keep Miraheze's rendered HTML until they are
//! edited here.

use crate::title;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

pub trait Ctx {
    fn page_exists(&self, title: &str) -> bool;
    fn file_exists(&self, name: &str) -> bool;
    fn source(&self, title: &str) -> Option<String>;
    fn page_title(&self) -> &str;
    fn site_name(&self) -> &str;
}

#[derive(Debug, Default)]
pub struct Rendered {
    pub html: String,
    pub categories: Vec<String>,
    pub redirect: Option<String>,
}

const MARK: char = '\u{7f}';
const MAX_DEPTH: usize = 40;
const MAX_EXPANSIONS: usize = 20_000;

static RE_REDIRECT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*#REDIRECT\s*:?\s*\[\[([^\]|]+)").unwrap());
static RE_COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--.*?(?:-->|$)").unwrap());
static RE_INCLUDEONLY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<includeonly>.*?(?:</includeonly>|$)").unwrap());
static RE_NOINCLUDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<noinclude>.*?(?:</noinclude>|$)").unwrap());
static RE_ONLYINCLUDE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<onlyinclude>(.*?)</onlyinclude>").unwrap());
static RE_INCLUDE_TAGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)</?(?:noinclude|includeonly|onlyinclude)\s*>").unwrap());
static RE_EXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)<(nowiki|pre|syntaxhighlight|source|math|gallery|poem|youtube|templatestyles|tabber)(\s[^>]*?)?(?:/>|>(.*?)</(?:nowiki|pre|syntaxhighlight|source|math|gallery|poem|youtube|templatestyles|tabber)\s*>)",
    )
    .unwrap()
});
static RE_REF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<ref(\s[^>]*?)?\s*/>|<ref(\s[^>]*?)?>(.*?)</ref\s*>|<references(\s[^>]*?)?\s*/>|<references(\s[^>]*?)?>.*?</references\s*>").unwrap()
});
static RE_MAGIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"__([A-Z]+)__").unwrap());
static RE_HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(={1,6})(.+?)(={1,6})\s*$").unwrap());
static RE_BLOCK_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*</?(div|table|tr|td|th|tbody|thead|tfoot|blockquote|center|h[1-6]|ul|ol|li|dl|dt|dd|p|hr|pre|figure|figcaption|caption|style)\b").unwrap()
});
static RE_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^<(/?)([a-zA-Z][a-zA-Z0-9]*)((?:\s+[^<>]*?)?)\s*(/?)>"#).unwrap());
static RE_ENTITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^&(#[0-9]{1,7}|#[xX][0-9a-fA-F]{1,6}|[a-zA-Z][a-zA-Z0-9]{1,31});").unwrap());
static RE_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([a-zA-Z][a-zA-Z0-9_-]*)\s*(?:=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+)))?"#).unwrap()
});
static RE_ATTRS_ONLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\s*(?:[a-zA-Z][a-zA-Z0-9_-]*\s*=\s*(?:"[^"]*"|'[^']*'|[^\s"'|]+)\s*)*$"#).unwrap()
});
static RE_SIZE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d*)(?:x(\d+))?\s*px$").unwrap());
static RE_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("\u{7f}UNIQ(\\d+)Q\u{7f}").unwrap());

const INLINE_TAGS: &[&str] = &[
    "b", "i", "u", "s", "strike", "del", "ins", "small", "big", "sup", "sub", "code", "tt", "kbd",
    "var", "samp", "br", "hr", "p", "div", "span", "center", "blockquote", "font", "abbr", "cite",
    "q", "mark", "ul", "ol", "li", "dl", "dt", "dd", "table", "tr", "td", "th", "caption", "tbody",
    "thead", "tfoot", "h1", "h2", "h3", "h4", "h5", "h6", "ruby", "rt", "rp", "wbr", "em",
    "strong", "dfn", "bdi", "bdo", "time", "data", "figure", "figcaption", "rb", "rtc",
];
const ALLOWED_ATTRS: &[&str] = &[
    "class", "style", "id", "colspan", "rowspan", "align", "valign", "width", "height", "border",
    "cellpadding", "cellspacing", "bgcolor", "title", "scope", "lang", "dir", "color", "size",
    "face", "start", "type", "datetime", "value", "reversed", "headers", "abbr",
];

pub fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

pub fn safe_style(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    !(l.contains("url(")
        || l.contains("expression")
        || l.contains("javascript")
        || l.contains("@import")
        || l.contains('\\')
        || l.contains("behavior")
        || l.contains("-moz-binding"))
}

/// Keep only whitelisted attributes with escaped values.
pub fn sanitize_attrs(raw: &str) -> String {
    let mut out = String::new();
    let mut seen = HashSet::new();
    for c in RE_ATTR.captures_iter(raw) {
        let name = c[1].to_ascii_lowercase();
        if !ALLOWED_ATTRS.contains(&name.as_str()) || !seen.insert(name.clone()) {
            continue;
        }
        let val = c.get(2).or(c.get(3)).or(c.get(4)).map(|m| m.as_str()).unwrap_or("");
        if name == "style" && !safe_style(val) {
            continue;
        }
        out.push_str(&format!(" {}=\"{}\"", name, escape(&decode_basic_entities(val))));
    }
    out
}

fn decode_basic_entities(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

fn strip_tags(s: &str) -> String {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").unwrap());
    decode_basic_entities(&RE.replace_all(s, "")).replace("&nbsp;", " ")
}

// ------------------------------------------------------------ brace parser

#[derive(Debug, Clone)]
enum Node {
    Text(String),
    Tpl(Vec<Vec<Node>>),
    Param(Vec<Vec<Node>>),
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Top,
    Tpl,
    Param,
}

struct BraceParser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
}

impl<'a> BraceParser<'a> {
    fn parse(s: &'a str) -> Vec<Node> {
        let mut p = BraceParser { s, b: s.as_bytes(), i: 0 };
        p.seq(Kind::Top).map(|mut v| v.pop().unwrap_or_default()).unwrap_or_default()
    }

    fn at(&self, pat: &str) -> bool {
        self.b[self.i..].starts_with(pat.as_bytes())
    }

    /// Parse until the closer for `kind`. Returns the `|`-separated parts,
    /// or None if the construct is never closed.
    fn seq(&mut self, kind: Kind) -> Option<Vec<Vec<Node>>> {
        let mut parts: Vec<Vec<Node>> = Vec::new();
        let mut cur: Vec<Node> = Vec::new();
        let mut text_start = self.i;
        let mut link_depth = 0usize;
        macro_rules! flush {
            ($end:expr) => {
                if $end > text_start {
                    cur.push(Node::Text(self.s[text_start..$end].to_string()));
                }
            };
        }
        loop {
            if self.i >= self.b.len() {
                if kind == Kind::Top {
                    flush!(self.i);
                    parts.push(cur);
                    return Some(parts);
                }
                return None;
            }
            if self.at("{{") {
                let mut n = 0;
                while self.i + n < self.b.len() && self.b[self.i + n] == b'{' {
                    n += 1;
                }
                let start = self.i;
                flush!(start);
                let (inner_kind, consume) = if n == 3 { (Kind::Param, 3) } else { (Kind::Tpl, 2) };
                self.i = start + consume;
                match self.seq(inner_kind) {
                    Some(p) => {
                        cur.push(if inner_kind == Kind::Param { Node::Param(p) } else { Node::Tpl(p) });
                    }
                    None => {
                        // Unclosed: treat one brace as literal text and move on.
                        self.i = start + 1;
                        cur.push(Node::Text("{".into()));
                    }
                }
                text_start = self.i;
                continue;
            }
            match kind {
                Kind::Tpl if self.at("}}") => {
                    flush!(self.i);
                    self.i += 2;
                    parts.push(cur);
                    return Some(parts);
                }
                Kind::Param if self.at("}}}") => {
                    flush!(self.i);
                    self.i += 3;
                    parts.push(cur);
                    return Some(parts);
                }
                _ => {}
            }
            if kind != Kind::Top {
                if self.at("[[") {
                    link_depth += 1;
                    self.i += 2;
                    continue;
                }
                if self.at("]]") && link_depth > 0 {
                    link_depth -= 1;
                    self.i += 2;
                    continue;
                }
                if self.b[self.i] == b'|' && link_depth == 0 {
                    flush!(self.i);
                    parts.push(std::mem::take(&mut cur));
                    self.i += 1;
                    text_start = self.i;
                    continue;
                }
            }
            // advance one UTF-8 char
            self.i += 1;
            while self.i < self.b.len() && (self.b[self.i] & 0xC0) == 0x80 {
                self.i += 1;
            }
        }
    }
}

/// Split a template argument at its first top-level `=` (in a text node).
fn split_named(part: &[Node]) -> Option<(Vec<Node>, Vec<Node>)> {
    for (idx, n) in part.iter().enumerate() {
        if let Node::Text(t) = n {
            if let Some(p) = t.find('=') {
                let mut k: Vec<Node> = part[..idx].to_vec();
                k.push(Node::Text(t[..p].to_string()));
                let mut v = vec![Node::Text(t[p + 1..].to_string())];
                v.extend_from_slice(&part[idx + 1..]);
                return Some((k, v));
            }
        }
    }
    None
}

#[allow(dead_code)]
struct Frame {
    args: HashMap<String, String>,
    title: String,
}

// ------------------------------------------------------------ expression evaluator for #expr

fn eval_expr(s: &str) -> Option<f64> {
    let toks: Vec<String> = {
        let mut v = Vec::new();
        let cs: Vec<char> = s.chars().collect();
        let mut i = 0;
        while i < cs.len() {
            let c = cs[i];
            if c.is_whitespace() {
                i += 1;
            } else if c.is_ascii_digit() || c == '.' {
                let st = i;
                while i < cs.len() && (cs[i].is_ascii_digit() || cs[i] == '.' || cs[i] == 'e') {
                    i += 1;
                }
                v.push(cs[st..i].iter().collect());
            } else if c.is_ascii_alphabetic() {
                let st = i;
                while i < cs.len() && cs[i].is_ascii_alphabetic() {
                    i += 1;
                }
                v.push(cs[st..i].iter().collect::<String>().to_lowercase());
            } else if i + 1 < cs.len() && matches!((c, cs[i + 1]), ('<', '=') | ('>', '=') | ('!', '=') | ('<', '>')) {
                v.push(format!("{}{}", c, cs[i + 1]));
                i += 2;
            } else {
                v.push(c.to_string());
                i += 1;
            }
        }
        v
    };
    struct E<'a> {
        t: &'a [String],
        i: usize,
    }
    impl E<'_> {
        fn peek(&self) -> Option<&str> {
            self.t.get(self.i).map(|s| s.as_str())
        }
        fn cmp(&mut self) -> Option<f64> {
            let mut a = self.add()?;
            while let Some(op) = self.peek() {
                let op = op.to_string();
                if !matches!(op.as_str(), "=" | "<" | ">" | "<=" | ">=" | "!=" | "<>") {
                    break;
                }
                self.i += 1;
                let b = self.add()?;
                a = match op.as_str() {
                    "=" => (a == b) as i32 as f64,
                    "<" => (a < b) as i32 as f64,
                    ">" => (a > b) as i32 as f64,
                    "<=" => (a <= b) as i32 as f64,
                    ">=" => (a >= b) as i32 as f64,
                    _ => (a != b) as i32 as f64,
                };
            }
            Some(a)
        }
        fn add(&mut self) -> Option<f64> {
            let mut a = self.mul()?;
            while let Some(op) = self.peek() {
                match op {
                    "+" => { self.i += 1; a += self.mul()?; }
                    "-" => { self.i += 1; a -= self.mul()?; }
                    _ => break,
                }
            }
            Some(a)
        }
        fn mul(&mut self) -> Option<f64> {
            let mut a = self.unary()?;
            while let Some(op) = self.peek() {
                match op {
                    "*" => { self.i += 1; a *= self.unary()?; }
                    "/" | "div" => { self.i += 1; a /= self.unary()?; }
                    "mod" => { self.i += 1; let b = self.unary()?; a = (a.trunc() % b.trunc()).trunc(); }
                    _ => break,
                }
            }
            Some(a)
        }
        fn unary(&mut self) -> Option<f64> {
            match self.peek()? {
                "-" => { self.i += 1; Some(-self.unary()?) }
                "+" => { self.i += 1; self.unary() }
                "(" => {
                    self.i += 1;
                    let v = self.cmp()?;
                    if self.peek() == Some(")") { self.i += 1; }
                    Some(v)
                }
                "round" => { self.i += 1; self.unary() }
                "floor" => { self.i += 1; Some(self.unary()?.floor()) }
                "ceil" => { self.i += 1; Some(self.unary()?.ceil()) }
                "abs" => { self.i += 1; Some(self.unary()?.abs()) }
                n => { let v = n.parse().ok()?; self.i += 1; Some(v) }
            }
        }
    }
    if toks.is_empty() {
        return None;
    }
    let mut e = E { t: &toks, i: 0 };
    let v = e.cmp()?;
    if e.i != toks.len() {
        return None;
    }
    Some(v)
}

fn fmt_num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        let s = format!("{:.10}", v);
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

// ------------------------------------------------------------ renderer

struct Heading {
    level: usize,
    text: String,
    anchor: String,
}

pub struct Renderer<'c> {
    ctx: &'c dyn Ctx,
    strip: Vec<String>,
    block_marks: HashSet<usize>,
    categories: Vec<String>,
    headings: Vec<Heading>,
    anchors: HashSet<String>,
    refs: Vec<String>,
    ref_names: HashMap<String, usize>,
    refs_placed: usize,
    expansions: usize,
    stack: Vec<String>,
}

impl<'c> Renderer<'c> {
    pub fn new(ctx: &'c dyn Ctx) -> Self {
        Self {
            ctx,
            strip: Vec::new(),
            block_marks: HashSet::new(),
            categories: Vec::new(),
            headings: Vec::new(),
            anchors: HashSet::new(),
            refs: Vec::new(),
            ref_names: HashMap::new(),
            refs_placed: 0,
            expansions: 0,
            stack: Vec::new(),
        }
    }

    fn mark(&mut self, html: String, block: bool) -> String {
        let n = self.strip.len();
        self.strip.push(html);
        if block {
            self.block_marks.insert(n);
        }
        format!("{MARK}UNIQ{n}Q{MARK}")
    }

    fn unstrip(&self, s: &str) -> String {
        let mut out = s.to_string();
        for _ in 0..8 {
            if !out.contains(MARK) {
                break;
            }
            out = RE_PLACEHOLDER
                .replace_all(&out, |c: &regex::Captures| {
                    self.strip.get(c[1].parse::<usize>().unwrap_or(usize::MAX)).cloned().unwrap_or_default()
                })
                .into_owned();
        }
        out.replace(MARK, "")
    }

    // -------------------------------------------------------- preprocessing

    /// Pull out extension tags whose contents must not be parsed as wikitext.
    fn strip_extensions(&mut self, s: &str) -> String {
        let caps: Vec<_> = RE_EXT
            .captures_iter(s)
            .map(|c| {
                let m = c.get(0).unwrap();
                (
                    m.start(),
                    m.end(),
                    c[1].to_ascii_lowercase(),
                    c.get(2).map(|x| x.as_str().to_string()).unwrap_or_default(),
                    c.get(3).map(|x| x.as_str().to_string()).unwrap_or_default(),
                )
            })
            .collect();
        let mut out = String::with_capacity(s.len());
        let mut last = 0;
        for (st, en, tag, attrs, body) in caps {
            out.push_str(&s[last..st]);
            last = en;
            let ph = match tag.as_str() {
                "nowiki" => self.mark(escape(&body), false),
                "pre" => {
                    let b = body.strip_prefix('\n').unwrap_or(&body);
                    self.mark(format!("<pre{}>{}</pre>", sanitize_attrs(&attrs), escape(b)), true)
                }
                "syntaxhighlight" | "source" => {
                    let b = body.trim_matches('\n');
                    let inline = attrs.contains("inline");
                    if inline {
                        self.mark(format!("<code>{}</code>", escape(b)), false)
                    } else {
                        self.mark(format!("<pre class=\"code\">{}</pre>", escape(b)), true)
                    }
                }
                "math" => self.mark(format!("<code class=\"math\">{}</code>", escape(&body)), false),
                "templatestyles" => String::new(),
                "youtube" => {
                    let id: String = body.trim().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
                    self.mark(
                        format!("<div class=\"embed\"><a class=\"external\" href=\"https://www.youtube.com/watch?v={id}\">YouTube video {id}</a></div>"),
                        true,
                    )
                }
                // These contain wikitext; keep them as wikitext with light conversion.
                "poem" => {
                    let inner = self.strip_extensions(body.trim_matches('\n'));
                    let mut s = String::from("<div class=\"poem\">");
                    s.push_str(&inner.replace('\n', "<br>\n"));
                    s.push_str("</div>");
                    s
                }
                "tabber" => {
                    let inner = self.strip_extensions(&body);
                    let mut s = String::from("\n<div class=\"tabber\">\n");
                    for tab in inner.split("|-|") {
                        if let Some((name, content)) = tab.split_once('=') {
                            s.push_str(&format!("<div class=\"tab-title\">{}</div>\n{}\n", name.trim(), content.trim()));
                        }
                    }
                    s.push_str("</div>\n");
                    s
                }
                "gallery" => {
                    let inner = self.strip_extensions(&body);
                    // Rendered after template expansion; keep a marker tag.
                    format!("\u{1}GALLERY{}\u{1}{}\u{1}/GALLERY\u{1}", attrs.replace('\u{1}', ""), inner)
                }
                _ => String::new(),
            };
            out.push_str(&ph);
        }
        out.push_str(&s[last..]);
        out
    }

    fn prepare_page(&mut self, src: &str) -> String {
        let s = RE_COMMENT.replace_all(src, "");
        let s = RE_INCLUDEONLY.replace_all(&s, "");
        let s = RE_INCLUDE_TAGS.replace_all(&s, "");
        self.strip_extensions(&s)
    }

    fn prepare_transclusion(&mut self, src: &str) -> String {
        let s = RE_COMMENT.replace_all(src, "").into_owned();
        let s = if RE_ONLYINCLUDE.is_match(&s) {
            RE_ONLYINCLUDE.captures_iter(&s).map(|c| c[1].to_string()).collect::<Vec<_>>().join("")
        } else {
            s
        };
        let s = RE_NOINCLUDE.replace_all(&s, "");
        let s = RE_INCLUDE_TAGS.replace_all(&s, "");
        self.strip_extensions(&s)
    }

    // -------------------------------------------------------- template expansion

    fn expand_str(&mut self, s: &str, frame: Option<&Frame>) -> String {
        let nodes = BraceParser::parse(s);
        self.expand(&nodes, frame)
    }

    fn expand(&mut self, nodes: &[Node], frame: Option<&Frame>) -> String {
        let mut out = String::new();
        for n in nodes {
            match n {
                Node::Text(t) => out.push_str(t),
                Node::Param(parts) => {
                    let name = self.expand(&parts[0], frame).trim().to_string();
                    match frame {
                        Some(f) => {
                            if let Some(v) = f.args.get(&name) {
                                out.push_str(v);
                            } else if parts.len() > 1 {
                                let mut d = String::new();
                                for (i, p) in parts[1..].iter().enumerate() {
                                    if i > 0 {
                                        d.push('|');
                                    }
                                    d.push_str(&self.expand(p, frame));
                                }
                                out.push_str(&d);
                            } else {
                                out.push_str(&format!("{{{{{{{}}}}}}}", name));
                            }
                        }
                        None => {
                            if parts.len() > 1 {
                                // Top-level default value: show it, like MediaWiki does.
                                out.push_str(&self.expand(&parts[1], frame));
                            } else {
                                out.push_str(&format!("{{{{{{{}}}}}}}", name));
                            }
                        }
                    }
                }
                Node::Tpl(parts) => {
                    let r = self.expand_template(parts, frame);
                    if (r.starts_with('*') || r.starts_with('#') || r.starts_with(':') || r.starts_with(';') || r.starts_with("{|"))
                        && !out.is_empty()
                        && !out.ends_with('\n')
                    {
                        out.push('\n');
                    }
                    out.push_str(&r);
                }
            }
        }
        out
    }

    fn expand_template(&mut self, parts: &[Vec<Node>], frame: Option<&Frame>) -> String {
        self.expansions += 1;
        if self.expansions > MAX_EXPANSIONS || self.stack.len() > MAX_DEPTH {
            return "<span class=\"error\">Template limit reached</span>".into();
        }
        let raw_name = self.expand(&parts[0], frame);
        let name = raw_name.trim();
        let name = name
            .strip_prefix("subst:")
            .or_else(|| name.strip_prefix("safesubst:"))
            .or_else(|| name.strip_prefix("msgnw:"))
            .unwrap_or(name)
            .trim()
            .to_string();

        if let Some(r) = self.magic_word(&name, frame) {
            return r;
        }
        if let Some((fname, first)) = name.split_once(':') {
            if let Some(r) = self.parser_function(fname.trim(), first, parts, frame) {
                return r;
            }
        }

        // Ordinary template.
        let target = if let Some(rest) = name.strip_prefix(':') {
            title::normalize(rest)
        } else {
            match title::normalize(&name) {
                Some(t) if !title::namespace(&t).is_empty() => Some(t),
                Some(t) => Some(format!("Template:{}", t)),
                None => None,
            }
        };
        let Some(target) = target else {
            return format!("{{{{{}}}}}", escape(&name));
        };
        let Some(src) = self.ctx.source(&target) else {
            if target.eq_ignore_ascii_case("Template:Reflist") || target.eq_ignore_ascii_case("Template:References") {
                return "<references />".into();
            }
            return format!("[[:{}]]", target);
        };
        if self.stack.contains(&target) {
            return format!("<span class=\"error\">Template loop detected: [[:{}]]</span>", target);
        }
        // Follow a single redirect.
        let (target, src) = match RE_REDIRECT.captures(&src).and_then(|c| title::normalize(&c[1])) {
            Some(t) => match self.ctx.source(&t) {
                Some(s) => (t, s),
                None => (target, src),
            },
            None => (target, src),
        };

        let mut args = HashMap::new();
        let mut pos = 1;
        for p in &parts[1..] {
            if let Some((k, v)) = split_named(p) {
                let k = self.expand(&k, frame).trim().to_string();
                let v = self.expand(&v, frame).trim().to_string();
                args.insert(k, v);
            } else {
                let v = self.expand(p, frame);
                args.insert(pos.to_string(), v);
                pos += 1;
            }
        }
        let body = self.prepare_transclusion(&src);
        let f = Frame { args, title: target.clone() };
        self.stack.push(target);
        let out = self.expand_str(&body, Some(&f));
        self.stack.pop();
        out
    }

    fn magic_word(&mut self, name: &str, frame: Option<&Frame>) -> Option<String> {
        let page = self.ctx.page_title().to_string();
        let _ = frame;
        let now = time::OffsetDateTime::now_utc();
        Some(match name {
            "!" => "|".into(),
            "=" => "=".into(),
            "PAGENAME" | "PAGENAMEE" => escape(title::without_namespace(&page)),
            "FULLPAGENAME" | "FULLPAGENAMEE" => escape(&page),
            "BASEPAGENAME" => escape(title::without_namespace(&page).rsplit_once('/').map(|x| x.0).unwrap_or(title::without_namespace(&page))),
            "ROOTPAGENAME" => escape(title::without_namespace(&page).split('/').next().unwrap_or("")),
            "SUBPAGENAME" => escape(title::without_namespace(&page).rsplit('/').next().unwrap_or("")),
            "NAMESPACE" => title::namespace(&page).to_string(),
            "SITENAME" => escape(self.ctx.site_name()),
            "CURRENTYEAR" => now.year().to_string(),
            "CURRENTMONTH" => format!("{:02}", now.month() as u8),
            "CURRENTMONTHNAME" => now.month().to_string(),
            "CURRENTDAY" => now.day().to_string(),
            "CURRENTDAY2" => format!("{:02}", now.day()),
            "CURRENTTIMESTAMP" => format!("{:04}{:02}{:02}{:02}{:02}{:02}", now.year(), now.month() as u8, now.day(), now.hour(), now.minute(), now.second()),
            "NUMBEROFARTICLES" | "NUMBEROFPAGES" | "NUMBEROFFILES" | "NUMBEROFUSERS" => "0".into(),
            "SERVER" => String::new(),
            "SCRIPTPATH" => String::new(),
            _ => return None,
        })
    }

    fn arg(&mut self, parts: &[Vec<Node>], i: usize, frame: Option<&Frame>) -> String {
        parts.get(i).map(|p| self.expand(p, frame)).unwrap_or_default()
    }

    fn parser_function(&mut self, fname: &str, first: &str, parts: &[Vec<Node>], frame: Option<&Frame>) -> Option<String> {
        let first_t = first.trim();
        let lname = fname.to_lowercase();
        Some(match lname.as_str() {
            "#if" => {
                if !first_t.is_empty() { self.arg(parts, 1, frame).trim().to_string() } else { self.arg(parts, 2, frame).trim().to_string() }
            }
            "#ifeq" => {
                let b = self.arg(parts, 1, frame);
                let b = b.trim();
                let eq = match (first_t.parse::<f64>(), b.parse::<f64>()) {
                    (Ok(x), Ok(y)) => x == y,
                    _ => first_t == b,
                };
                if eq { self.arg(parts, 2, frame).trim().to_string() } else { self.arg(parts, 3, frame).trim().to_string() }
            }
            "#ifexist" => {
                let exists = title::normalize(first_t)
                    .map(|t| {
                        if let Some(f) = t.strip_prefix("File:") { self.ctx.file_exists(f) || self.ctx.page_exists(&t) } else { self.ctx.page_exists(&t) }
                    })
                    .unwrap_or(false);
                if exists { self.arg(parts, 1, frame).trim().to_string() } else { self.arg(parts, 2, frame).trim().to_string() }
            }
            "#iferror" => {
                if first.contains("class=\"error\"") { self.arg(parts, 1, frame).trim().to_string() }
                else if parts.len() > 2 { self.arg(parts, 2, frame).trim().to_string() }
                else { first_t.to_string() }
            }
            "#expr" => match eval_expr(first_t) {
                Some(v) => fmt_num(v),
                None if first_t.is_empty() => String::new(),
                None => "<span class=\"error\">Expression error</span>".into(),
            },
            "#ifexpr" => {
                let v = eval_expr(first_t).unwrap_or(0.0);
                if v != 0.0 { self.arg(parts, 1, frame).trim().to_string() } else { self.arg(parts, 2, frame).trim().to_string() }
            }
            "#switch" => {
                let mut found = false;
                let mut default: Option<String> = None;
                let mut last_unnamed: Option<String> = None;
                for p in &parts[1..] {
                    if let Some((k, v)) = split_named(p) {
                        let k = self.expand(&k, frame).trim().to_string();
                        let matches = found
                            || k == first_t
                            || matches!((k.parse::<f64>(), first_t.parse::<f64>()), (Ok(a), Ok(b)) if a == b);
                        if matches {
                            return Some(self.expand(&v, frame).trim().to_string());
                        }
                        if k == "#default" {
                            default = Some(self.expand(&v, frame).trim().to_string());
                        }
                        last_unnamed = None;
                    } else {
                        let k = self.expand(p, frame).trim().to_string();
                        if k == first_t {
                            found = true;
                        }
                        last_unnamed = Some(k);
                    }
                }
                last_unnamed.or(default).unwrap_or_default()
            }
            "#tag" => {
                let tag: String = first_t.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
                let content = self.arg(parts, 1, frame);
                let mut attrs = String::new();
                for p in parts.iter().skip(2) {
                    if let Some((k, v)) = split_named(p) {
                        let k = self.expand(&k, frame).trim().to_string();
                        let v = self.expand(&v, frame).trim().trim_matches('"').to_string();
                        attrs.push_str(&format!(" {}=\"{}\"", k, v.replace('"', "&quot;")));
                    }
                }
                let raw = format!("<{tag}{attrs}>{content}</{tag}>");
                // Re-run extension stripping so #tag:nowiki / #tag:pre etc. work.
                self.strip_extensions(&raw)
            }
            "#invoke" => format!("<span class=\"error\">Lua module \"{}\" is not supported</span>", escape(first_t)),
            "#time" | "#timel" => {
                let now = time::OffsetDateTime::now_utc();
                match first_t {
                    "Y" => now.year().to_string(),
                    "n" => (now.month() as u8).to_string(),
                    "j" => now.day().to_string(),
                    _ => format!("{}-{:02}-{:02}", now.year(), now.month() as u8, now.day()),
                }
            }
            "#titleparts" => {
                let n: usize = self.arg(parts, 1, frame).trim().parse().unwrap_or(0);
                let segs: Vec<&str> = first_t.split('/').collect();
                if n == 0 { first_t.to_string() } else { segs[..n.min(segs.len())].join("/") }
            }
            "#len" => first_t.chars().count().to_string(),
            "#pos" => {
                let needle = self.arg(parts, 1, frame);
                first_t.find(needle.as_str()).map(|p| first_t[..p].chars().count().to_string()).unwrap_or_default()
            }
            "#sub" => {
                let st: i64 = self.arg(parts, 1, frame).trim().parse().unwrap_or(0);
                let len: Option<i64> = self.arg(parts, 2, frame).trim().parse().ok();
                let chars: Vec<char> = first_t.chars().collect();
                let n = chars.len() as i64;
                let s = if st < 0 { (n + st).max(0) } else { st.min(n) } as usize;
                let e = match len { Some(l) if l < 0 => (n + l).max(s as i64) as usize, Some(l) => (s as i64 + l).min(n) as usize, None => n as usize };
                chars[s..e.max(s)].iter().collect()
            }
            "#replace" => {
                let a = self.arg(parts, 1, frame);
                let b = self.arg(parts, 2, frame);
                if a.is_empty() { first_t.to_string() } else { first_t.replace(a.as_str(), b.as_str()) }
            }
            "#explode" => {
                let d = self.arg(parts, 1, frame);
                let i: i64 = self.arg(parts, 2, frame).trim().parse().unwrap_or(0);
                let segs: Vec<&str> = if d.is_empty() { vec![first_t] } else { first_t.split(d.as_str()).collect() };
                let idx = if i < 0 { segs.len() as i64 + i } else { i };
                segs.get(idx.max(0) as usize).map(|s| s.to_string()).unwrap_or_default()
            }
            "#urlencode" | "urlencode" => percent_encoding::utf8_percent_encode(first_t, percent_encoding::NON_ALPHANUMERIC).to_string(),
            "anchorencode" => title::anchor(first_t),
            "lc" => first_t.to_lowercase(),
            "uc" => first_t.to_uppercase(),
            "lcfirst" => {
                let mut c = first_t.chars();
                c.next().map(|f| f.to_lowercase().collect::<String>() + c.as_str()).unwrap_or_default()
            }
            "ucfirst" => {
                let mut c = first_t.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            }
            "fullurl" | "localurl" | "canonicalurl" | "fullurle" | "localurle" => {
                let t = title::normalize(first_t).unwrap_or_default();
                let q = self.arg(parts, 1, frame);
                if q.trim().is_empty() { title::url(&t) } else { format!("{}?{}", title::url(&t), q.trim()) }
            }
            "filepath" => title::image_url(first_t),
            "ns" => match first_t {
                "0" | "" => String::new(),
                "1" => "Talk".into(), "2" => "User".into(), "4" => "Project".into(), "6" => "File".into(),
                "10" => "Template".into(), "12" => "Help".into(), "14" => "Category".into(), "828" => "Module".into(),
                other => other.to_string(),
            },
            "formatnum" => {
                match first_t.parse::<f64>() {
                    Ok(v) if v.fract() == 0.0 => {
                        let s = (v.abs() as i64).to_string();
                        let mut o = String::new();
                        for (i, ch) in s.chars().enumerate() {
                            if i > 0 && (s.len() - i) % 3 == 0 { o.push(','); }
                            o.push(ch);
                        }
                        if v < 0.0 { format!("-{}", o) } else { o }
                    }
                    _ => first_t.to_string(),
                }
            }
            "padleft" | "padright" => {
                let len: usize = self.arg(parts, 1, frame).trim().parse().unwrap_or(0);
                let pad = { let p = self.arg(parts, 2, frame); if p.is_empty() { "0".to_string() } else { p } };
                let cur = first_t.chars().count();
                if cur >= len { first_t.to_string() } else {
                    let fill: String = pad.chars().cycle().take(len - cur).collect();
                    if lname == "padleft" { fill + first_t } else { first_t.to_string() + &fill }
                }
            }
            "plural" => {
                let n: f64 = first_t.parse().unwrap_or(1.0);
                if n == 1.0 { self.arg(parts, 1, frame).trim().to_string() } else {
                    let o = self.arg(parts, 2, frame);
                    if o.is_empty() { self.arg(parts, 1, frame).trim().to_string() } else { o.trim().to_string() }
                }
            }
            "displaytitle" | "defaultsort" | "defaultsortkey" | "defaultcategorysort" => String::new(),
            "int" => escape(first_t),
            "#language" | "#babel" | "#seo" | "#css" | "#widget" | "#vardefine" | "#dplvar" => String::new(),
            "#var" | "#varexists" => String::new(),
            "#dpl" | "#categorytree" | "#ask" | "#show" => String::new(),
            _ => return None,
        })
    }

    // -------------------------------------------------------- refs

    fn extract_refs(&mut self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut last = 0;
        let matches: Vec<_> = RE_REF.captures_iter(s).collect();
        for c in matches {
            let m = c.get(0).unwrap();
            out.push_str(&s[last..m.start()]);
            last = m.end();
            let whole = m.as_str();
            if whole.to_ascii_lowercase().starts_with("<references") {
                let list = self.references_html();
                out.push_str(&self.mark(list, true));
                continue;
            }
            let attrs = c.get(1).or(c.get(2)).map(|x| x.as_str()).unwrap_or("");
            let name = RE_ATTR
                .captures_iter(attrs)
                .find(|a| a[1].eq_ignore_ascii_case("name"))
                .map(|a| a.get(2).or(a.get(3)).or(a.get(4)).map(|x| x.as_str().to_string()).unwrap_or_default());
            let body = c.get(3).map(|x| x.as_str()).unwrap_or("");
            let n = match name.as_ref().and_then(|n| self.ref_names.get(n)).copied() {
                Some(n) => {
                    if !body.trim().is_empty() && self.refs[n - 1].is_empty() {
                        self.refs[n - 1] = self.inline(body.trim());
                    }
                    n
                }
                None => {
                    let html = self.inline(body.trim());
                    self.refs.push(html);
                    let n = self.refs.len();
                    if let Some(nm) = name {
                        self.ref_names.insert(nm, n);
                    }
                    n
                }
            };
            let sup = format!("<sup class=\"reference\"><a href=\"#cite_note-{n}\">[{n}]</a></sup>");
            out.push_str(&self.mark(sup, false));
        }
        out.push_str(&s[last..]);
        out
    }

    fn references_html(&mut self) -> String {
        if self.refs_placed >= self.refs.len() {
            return String::new();
        }
        let mut s = format!("<ol class=\"references\" start=\"{}\">", self.refs_placed + 1);
        for i in self.refs_placed..self.refs.len() {
            s.push_str(&format!("<li id=\"cite_note-{}\">{}</li>", i + 1, self.refs[i]));
        }
        s.push_str("</ol>");
        self.refs_placed = self.refs.len();
        s
    }

    // -------------------------------------------------------- galleries

    fn render_galleries(&mut self, s: &str) -> String {
        static RE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new("(?s)\u{1}GALLERY([^\u{1}]*)\u{1}(.*?)\u{1}/GALLERY\u{1}").unwrap());
        if !s.contains('\u{1}') {
            return s.to_string();
        }
        let caps: Vec<_> = RE
            .captures_iter(s)
            .map(|c| (c.get(0).unwrap().range(), c[1].to_string(), c[2].to_string()))
            .collect();
        let mut out = String::new();
        let mut last = 0;
        for (range, attrs, body) in caps {
            out.push_str(&s[last..range.start]);
            last = range.end;
            let mut html = format!("<ul class=\"gallery\"{}>", sanitize_attrs(&attrs).replace(" class=\"", " data-c=\""));
            for line in body.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let (file, caption) = match line.split_once('|') {
                    Some((f, c)) => (f, c.rsplit('|').next().unwrap_or(c)),
                    None => (line, ""),
                };
                let file = file.trim();
                let file = title::normalize(file)
                    .map(|t| t.strip_prefix("File:").map(|x| x.to_string()).unwrap_or(t))
                    .unwrap_or_default();
                if file.is_empty() {
                    continue;
                }
                let cap = self.inline(caption.trim());
                let img = if self.ctx.file_exists(&file) {
                    format!(
                        "<a href=\"{}\"><img src=\"{}\" alt=\"{}\" loading=\"lazy\"></a>",
                        title::url(&format!("File:{}", file)),
                        title::image_url(&file),
                        escape(&file)
                    )
                } else {
                    format!("<a class=\"new\" href=\"{}\">File:{}</a>", title::url(&format!("File:{}", file)), escape(&file))
                };
                html.push_str(&format!("<li class=\"gallerybox\"><div class=\"gallery-thumb\">{img}</div><div class=\"gallerytext\">{cap}</div></li>"));
            }
            html.push_str("</ul>");
            out.push_str(&self.mark(html, true));
        }
        out.push_str(&s[last..]);
        out
    }

    // -------------------------------------------------------- inline

    pub fn inline(&mut self, text: &str) -> String {
        text.split('\n').map(|l| self.inline_line(l)).collect::<Vec<_>>().join("\n")
    }

    fn inline_line(&mut self, t: &str) -> String {
        let b = t.as_bytes();
        let mut o = String::with_capacity(t.len() + 16);
        let mut i = 0;
        let mut quote_stack: Vec<char> = Vec::new();
        while i < b.len() {
            let c = b[i];
            match c {
                0x7f => {
                    // placeholder: copy through to the closing marker
                    if let Some(end) = t[i + 1..].find(MARK) {
                        o.push_str(&t[i..i + 1 + end + 1]);
                        i += end + 2;
                    } else {
                        i += 1;
                    }
                }
                b'\'' if t[i..].starts_with("''") => {
                    let mut n = 0;
                    while i + n < b.len() && b[i + n] == b'\'' {
                        n += 1;
                    }
                    i += n;
                    let (lit, kind) = match n {
                        2 => (0, "i"),
                        3 => (0, "b"),
                        4 => (1, "b"),
                        5 => (0, "bi"),
                        n => (n - 5, "bi"),
                    };
                    for _ in 0..lit {
                        o.push_str("&#39;");
                    }
                    let toggles: Vec<char> = if kind == "bi" {
                        // close in reverse order of opening if both open
                        if quote_stack.ends_with(&['b', 'i']) { vec!['i', 'b'] } else if quote_stack.ends_with(&['i', 'b']) { vec!['b', 'i'] } else if quote_stack.contains(&'i') { vec!['i', 'b'] } else { vec!['b', 'i'] }
                    } else {
                        vec![kind.chars().next().unwrap()]
                    };
                    for tg in toggles {
                        if let Some(pos) = quote_stack.iter().position(|x| *x == tg) {
                            let above: Vec<char> = quote_stack.drain(pos..).collect();
                            for x in above.iter().rev() {
                                o.push_str(if *x == 'b' { "</b>" } else { "</i>" });
                            }
                            for x in above.iter().skip(1) {
                                o.push_str(if *x == 'b' { "<b>" } else { "<i>" });
                                quote_stack.push(*x);
                            }
                        } else {
                            o.push_str(if tg == 'b' { "<b>" } else { "<i>" });
                            quote_stack.push(tg);
                        }
                    }
                }
                b'[' if t[i..].starts_with("[[") => {
                    // find matching ]]
                    let mut depth = 0;
                    let mut j = i;
                    let mut end = None;
                    while j + 1 < b.len() {
                        if b[j] == b'[' && b[j + 1] == b'[' {
                            depth += 1;
                            j += 2;
                        } else if b[j] == b']' && b[j + 1] == b']' {
                            depth -= 1;
                            j += 2;
                            if depth == 0 {
                                end = Some(j);
                                break;
                            }
                        } else {
                            j += 1;
                        }
                    }
                    match end {
                        Some(e) => {
                            let inner = &t[i + 2..e - 2];
                            // link trail
                            let mut k = e;
                            while k < b.len() && b[k].is_ascii_lowercase() {
                                k += 1;
                            }
                            let trail = &t[e..k];
                            match self.wikilink(inner, trail) {
                                Some((html, used_trail)) => {
                                    o.push_str(&html);
                                    i = if used_trail { k } else { e };
                                }
                                None => {
                                    o.push_str("[[");
                                    i += 2;
                                }
                            }
                        }
                        None => {
                            o.push_str("[[");
                            i += 2;
                        }
                    }
                }
                b'[' => {
                    let rest = &t[i + 1..];
                    let lower = rest.get(..10).unwrap_or(rest).to_ascii_lowercase();
                    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("//") || lower.starts_with("mailto:") {
                        if let Some(close) = rest.find(']') {
                            let inner = &rest[..close];
                            let (url, label) = match inner.find([' ', '\t']) {
                                Some(p) => (&inner[..p], inner[p + 1..].trim()),
                                None => (inner, ""),
                            };
                            let label_html = if label.is_empty() { "[link]".to_string() } else { self.inline_line(label) };
                            o.push_str(&format!(
                                "<a class=\"external\" rel=\"nofollow noopener\" href=\"{}\">{}</a>",
                                escape(&decode_basic_entities(url)),
                                label_html
                            ));
                            i += 1 + close + 1;
                            continue;
                        }
                    }
                    o.push('[');
                    i += 1;
                }
                b'<' => {
                    if let Some(m) = RE_TAG.captures(&t[i..]) {
                        let name = m[2].to_ascii_lowercase();
                        if INLINE_TAGS.contains(&name.as_str()) {
                            let closing = &m[1] == "/";
                            if closing {
                                o.push_str(&format!("</{}>", name));
                            } else if matches!(name.as_str(), "br" | "hr" | "wbr") {
                                o.push_str(&format!("<{}{}>", name, sanitize_attrs(&m[3])));
                            } else {
                                o.push_str(&format!("<{}{}>", name, sanitize_attrs(&m[3])));
                                if &m[4] == "/" {
                                    o.push_str(&format!("</{}>", name));
                                }
                            }
                            i += m.get(0).unwrap().end();
                            continue;
                        }
                    }
                    o.push_str("&lt;");
                    i += 1;
                }
                b'&' => {
                    if let Some(m) = RE_ENTITY.find(&t[i..]) {
                        o.push_str(m.as_str());
                        i += m.end();
                    } else {
                        o.push_str("&amp;");
                        i += 1;
                    }
                }
                b'>' => {
                    o.push_str("&gt;");
                    i += 1;
                }
                b'"' => {
                    o.push_str("&quot;");
                    i += 1;
                }
                b'h' if (t[i..].starts_with("http://") || t[i..].starts_with("https://"))
                    && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'"' || b[i - 1] == b'=' || b[i - 1] == b'/')) =>
                {
                    let mut j = i;
                    while j < b.len() && !b[j].is_ascii_whitespace() && !matches!(b[j], b'<' | b'>' | b'[' | b']' | b'"' | b'|' | 0x7f) {
                        j += 1;
                    }
                    while j > i && matches!(b[j - 1], b'.' | b',' | b';' | b':' | b'!' | b'?' | b')' | b'\'') {
                        j -= 1;
                    }
                    let url = &t[i..j];
                    o.push_str(&format!(
                        "<a class=\"external free\" rel=\"nofollow noopener\" href=\"{0}\">{0}</a>",
                        escape(url)
                    ));
                    i = j;
                }
                _ => {
                    let ch_len = t[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                    o.push_str(&t[i..i + ch_len]);
                    i += ch_len;
                }
            }
        }
        for x in quote_stack.iter().rev() {
            o.push_str(if *x == 'b' { "</b>" } else { "</i>" });
        }
        o
    }

    /// Split on top-level `|` (not inside nested [[ ]]).
    fn split_pipes(s: &str) -> Vec<&str> {
        let b = s.as_bytes();
        let mut out = Vec::new();
        let mut depth = 0i32;
        let mut st = 0;
        let mut i = 0;
        while i < b.len() {
            if i + 1 < b.len() && b[i] == b'[' && b[i + 1] == b'[' {
                depth += 1;
                i += 2;
                continue;
            }
            if i + 1 < b.len() && b[i] == b']' && b[i + 1] == b']' {
                depth -= 1;
                i += 2;
                continue;
            }
            if b[i] == b'|' && depth <= 0 {
                out.push(&s[st..i]);
                st = i + 1;
            }
            i += 1;
        }
        out.push(&s[st..]);
        out
    }

    /// Render the inside of `[[...]]`. Returns html and whether the link trail was consumed.
    fn wikilink(&mut self, inner: &str, trail: &str) -> Option<(String, bool)> {
        let colon = inner.trim_start().starts_with(':');
        let inner_nc = if colon { inner.trim_start()[1..].to_string() } else { inner.to_string() };
        let parts = Self::split_pipes(&inner_nc);
        let target_raw = parts[0].trim();
        if target_raw.contains(MARK) || target_raw.contains('\n') {
            return None;
        }
        // interwiki to Wikipedia
        let lower = target_raw.to_ascii_lowercase();
        for pre in ["wikipedia:", "wp:", "w:"] {
            if lower.starts_with(pre) {
                let t = &target_raw[pre.len()..];
                let label = if parts.len() > 1 { self.inline(parts[1..].join("|").trim()) } else { escape(t) };
                return Some((
                    format!(
                        "<a class=\"external\" rel=\"nofollow noopener\" href=\"https://en.wikipedia.org/wiki/{}\">{}</a>",
                        title::encode_path(&t.replace(' ', "_")),
                        label
                    ),
                    false,
                ));
            }
        }
        // Section-only link
        if let Some(sec) = target_raw.strip_prefix('#') {
            let label = if parts.len() > 1 { self.inline(parts[1..].join("|").trim()) } else { escape(sec) };
            return Some((format!("<a href=\"#{}\">{}{}</a>", escape(&title::anchor(sec)), label, escape(trail)), true));
        }
        let media = lower.starts_with("media:");
        let norm_target = if media { format!("File:{}", &target_raw[6..]) } else { target_raw.to_string() };
        let t = title::normalize(&norm_target)?;
        let frag = target_raw.split_once('#').map(|(_, f)| f.to_string());
        let ns = title::namespace(&t);

        if ns == "Category" && !colon {
            let cat = title::without_namespace(&t).to_string();
            if !self.categories.contains(&cat) {
                self.categories.push(cat);
            }
            return Some((String::new(), false));
        }
        if ns == "File" && !colon && !media {
            return Some((self.file_embed(title::without_namespace(&t), &parts[1..]), false));
        }
        if media {
            let name = title::without_namespace(&t);
            let label = if parts.len() > 1 { self.inline(parts[1..].join("|").trim()) } else { escape(name) };
            return Some((format!("<a href=\"{}\">{}</a>", title::image_url(name), label), false));
        }

        let label = if parts.len() > 1 {
            let l = parts[1..].join("|");
            if l.trim().is_empty() {
                // pipe trick
                static RE_PAREN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\([^)]*\)\s*$").unwrap());
                escape(&RE_PAREN.replace(title::without_namespace(&t), ""))
            } else {
                self.inline(l.trim())
            }
        } else {
            escape(target_raw.trim_start_matches(':'))
        };
        let label = format!("{}{}", label, escape(trail));
        let mut href = title::url(&t);
        if let Some(f) = &frag {
            href.push('#');
            href.push_str(&title::anchor(f));
        }
        if t == self.ctx.page_title() && frag.is_none() {
            return Some((format!("<strong class=\"selflink\">{}</strong>", label), true));
        }
        let exists = self.ctx.page_exists(&t)
            || (ns == "File" && self.ctx.file_exists(title::without_namespace(&t)))
            || ns == "Category";
        let cls = if exists { "" } else { " class=\"new\"" };
        Some((
            format!("<a{} href=\"{}\" title=\"{}\">{}</a>", cls, escape(&href), escape(&t), label),
            true,
        ))
    }

    fn file_embed(&mut self, name: &str, opts: &[&str]) -> String {
        let mut thumb = false;
        let mut frameless = false;
        let mut align: Option<&str> = None;
        let mut width: Option<u32> = None;
        let mut height: Option<u32> = None;
        let mut link: Option<String> = None;
        let mut alt: Option<String> = None;
        let mut caption: Option<String> = None;
        let mut border = false;
        for o in opts {
            let o = o.trim();
            match o {
                "thumb" | "thumbnail" | "frame" | "framed" => thumb = true,
                "frameless" => frameless = true,
                "border" => border = true,
                "left" | "right" | "center" | "centre" | "none" => align = Some(if o == "centre" { "center" } else { o }),
                "upright" | "baseline" | "middle" | "sub" | "super" | "text-top" | "text-bottom" | "top" | "bottom" => {}
                _ => {
                    if let Some(c) = RE_SIZE.captures(o) {
                        width = c.get(1).and_then(|m| m.as_str().parse().ok());
                        height = c.get(2).and_then(|m| m.as_str().parse().ok());
                    } else if let Some(l) = o.strip_prefix("link=") {
                        link = Some(l.trim().to_string());
                    } else if let Some(a) = o.strip_prefix("alt=") {
                        alt = Some(a.to_string());
                    } else if o.starts_with("upright=") || o.starts_with("page=") || o.starts_with("class=") || o.starts_with("lang=") {
                    } else {
                        caption = Some(o.to_string());
                    }
                }
            }
        }
        let file_page = format!("File:{}", name);
        if !self.ctx.file_exists(name) {
            return format!(
                "<a class=\"new\" href=\"{}\" title=\"{}\">{}</a>",
                title::url(&file_page),
                escape(&file_page),
                escape(&file_page)
            );
        }
        if (thumb || frameless) && width.is_none() && height.is_none() {
            width = Some(250);
        }
        let lower = name.to_ascii_lowercase();
        let mut src = title::image_url(name);
        let resizable = [".png", ".jpg", ".jpeg", ".webp", ".bmp"].iter().any(|e| lower.ends_with(e));
        if let (true, Some(w)) = (resizable, width) {
            src.push_str(&format!("?w={}", w));
        }
        let mut size_attr = String::new();
        if let Some(w) = width {
            size_attr.push_str(&format!(" width=\"{}\"", w));
        }
        if let Some(h) = height {
            size_attr.push_str(&format!(" height=\"{}\"", h));
        }
        let alt_txt = alt.clone().or_else(|| caption.clone().map(|c| strip_tags(&c))).unwrap_or_else(|| name.to_string());
        let media = if lower.ends_with(".mp4") || lower.ends_with(".webm") || lower.ends_with(".ogv") {
            format!("<video controls preload=\"metadata\" src=\"{}\"{}></video>", src, size_attr)
        } else if lower.ends_with(".mp3") || lower.ends_with(".ogg") || lower.ends_with(".oga") || lower.ends_with(".wav") || lower.ends_with(".flac") {
            format!("<audio controls preload=\"metadata\" src=\"{}\"></audio>", src)
        } else {
            let img = format!(
                "<img src=\"{}\" alt=\"{}\"{}{} loading=\"lazy\" decoding=\"async\">",
                src,
                escape(&alt_txt),
                size_attr,
                if border { " class=\"thumbborder\"" } else { "" }
            );
            match &link {
                Some(l) if l.is_empty() => img,
                Some(l) if l.starts_with("http://") || l.starts_with("https://") => {
                    format!("<a class=\"external\" rel=\"nofollow noopener\" href=\"{}\">{}</a>", escape(l), img)
                }
                Some(l) => match title::normalize(l) {
                    Some(t) => format!("<a href=\"{}\">{}</a>", title::url(&t), img),
                    None => img,
                },
                None => format!("<a href=\"{}\" class=\"image\">{}</a>", title::url(&file_page), img),
            }
        };
        if thumb {
            let cap = caption.map(|c| self.inline(&c)).unwrap_or_default();
            let al = align.unwrap_or("right");
            let w = width.map(|w| format!(" style=\"width:{}px\"", w + 2)).unwrap_or_default();
            format!(
                "<figure class=\"thumb t{al}\"><div class=\"thumbinner\"{w}>{media}<figcaption class=\"thumbcaption\">{cap}</figcaption></div></figure>"
            )
        } else if let Some(al) = align {
            if al == "center" {
                format!("<div class=\"center\"><span class=\"floatnone\">{media}</span></div>")
            } else {
                format!("<span class=\"float{al}\">{media}</span>")
            }
        } else {
            media
        }
    }

    // -------------------------------------------------------- blocks

    fn heading(&mut self, level: usize, raw: &str) -> String {
        let html = self.inline(raw.trim());
        let plain = strip_tags(&self.unstrip(&html));
        let mut a = title::anchor(plain.trim());
        if a.is_empty() {
            a = "section".into();
        }
        let base = a.clone();
        let mut n = 2;
        while !self.anchors.insert(a.clone()) {
            a = format!("{}_{}", base, n);
            n += 1;
        }
        self.headings.push(Heading { level, text: plain.trim().to_string(), anchor: a.clone() });
        format!("<h{level} id=\"{}\">{}</h{level}>", escape(&a), html)
    }

    fn is_block_placeholder(&self, line: &str) -> bool {
        let t = line.trim();
        if let Some(c) = RE_PLACEHOLDER.captures(t) {
            if c.get(0).unwrap().as_str().len() == t.len() {
                return self.block_marks.contains(&c[1].parse::<usize>().unwrap_or(usize::MAX));
            }
        }
        false
    }

    pub fn blocks(&mut self, text: &str, para: bool) -> String {
        let lines: Vec<&str> = text.split('\n').collect();
        let mut out = String::new();
        let mut paragraph: Vec<String> = Vec::new();
        let mut list_stack: Vec<char> = Vec::new();
        let mut pre: Vec<String> = Vec::new();
        let mut i = 0;

        fn list_type(c: char) -> char {
            match c {
                '*' => 'u',
                '#' => 'o',
                _ => 'd',
            }
        }
        fn list_open(c: char) -> &'static str {
            match c { '*' => "<ul>", '#' => "<ol>", _ => "<dl>" }
        }
        fn list_close(c: char) -> &'static str {
            match c { '*' => "</ul>", '#' => "</ol>", _ => "</dl>" }
        }
        fn item_open(c: char) -> &'static str {
            match c { ';' => "<dt>", ':' => "<dd>", _ => "<li>" }
        }
        fn item_close(c: char) -> &'static str {
            match c { ';' => "</dt>", ':' => "</dd>", _ => "</li>" }
        }

        macro_rules! flush_para {
            () => {
                if !paragraph.is_empty() {
                    let joined = paragraph.join("\n");
                    let html = self.inline(&joined);
                    if para {
                        out.push_str(&format!("<p>{}</p>\n", html));
                    } else {
                        out.push_str(&html);
                        out.push('\n');
                    }
                    paragraph.clear();
                }
            };
        }
        macro_rules! flush_list {
            () => {
                while let Some(c) = list_stack.pop() {
                    out.push_str(item_close(c));
                    out.push_str(list_close(c));
                }
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            };
        }
        macro_rules! flush_pre {
            () => {
                if !pre.is_empty() {
                    let html = pre.iter().map(|l| self.inline(l)).collect::<Vec<_>>().join("\n");
                    out.push_str(&format!("<pre>{}</pre>\n", html));
                    pre.clear();
                }
            };
        }

        while i < lines.len() {
            let line = lines[i];
            let tl = line.trim_start();

            // tables
            if tl.starts_with("{|") {
                flush_para!();
                flush_list!();
                flush_pre!();
                let mut depth = 0;
                let mut j = i;
                while j < lines.len() {
                    let l = lines[j].trim_start();
                    if l.starts_with("{|") {
                        depth += 1;
                    } else if l.starts_with("|}") {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    j += 1;
                }
                let end = j.min(lines.len() - 1);
                let html = self.table(&lines[i..=end]);
                out.push_str(&html);
                out.push('\n');
                i = end + 1;
                continue;
            }

            // list items
            if !tl.is_empty() && line.starts_with(['*', '#', ':', ';']) {
                flush_para!();
                flush_pre!();
                let prefix: String = line.chars().take_while(|c| matches!(c, '*' | '#' | ':' | ';')).collect();
                let mut content = line[prefix.len()..].to_string();
                let p: Vec<char> = prefix.chars().collect();
                let mut common = 0;
                while common < p.len() && common < list_stack.len() && list_type(p[common]) == list_type(list_stack[common]) {
                    common += 1;
                }
                while list_stack.len() > common {
                    let c = list_stack.pop().unwrap();
                    out.push_str(item_close(c));
                    out.push_str(list_close(c));
                }
                if list_stack.len() == p.len() && !p.is_empty() {
                    let c = list_stack.pop().unwrap();
                    out.push_str(item_close(c));
                    let nc = *p.last().unwrap();
                    out.push_str(item_open(nc));
                    list_stack.push(nc);
                } else {
                    for &ch in &p[list_stack.len()..] {
                        out.push_str(list_open(ch));
                        out.push_str(item_open(ch));
                        list_stack.push(ch);
                    }
                }
                // "; term : definition" on one line
                if *p.last().unwrap() == ';' {
                    if let Some(pos) = find_def_colon(&content) {
                        let def = content[pos + 1..].to_string();
                        content.truncate(pos);
                        out.push_str(&self.inline(content.trim()));
                        out.push_str("</dt><dd>");
                        list_stack.pop();
                        list_stack.push(':');
                        content = def;
                    }
                }
                out.push_str(&self.inline(content.trim()));
                i += 1;
                continue;
            } else if !list_stack.is_empty() {
                flush_list!();
            }

            // headings
            if let Some(c) = RE_HEADING.captures(line.trim_end()) {
                let level = c[1].len().min(c[3].len());
                let mut inner = c[2].to_string();
                // unequal markers keep the extras in the text
                if c[1].len() > level {
                    inner = format!("{}{}", "=".repeat(c[1].len() - level), inner);
                }
                if c[3].len() > level {
                    inner.push_str(&"=".repeat(c[3].len() - level));
                }
                flush_para!();
                flush_pre!();
                out.push_str(&self.heading(level, &inner));
                out.push('\n');
                i += 1;
                continue;
            }

            if tl.starts_with("----") && line.starts_with("----") {
                flush_para!();
                flush_pre!();
                out.push_str("<hr>\n");
                let rest = line.trim_start_matches('-');
                if !rest.trim().is_empty() {
                    paragraph.push(rest.to_string());
                }
                i += 1;
                continue;
            }

            if line.trim().is_empty() {
                flush_para!();
                flush_pre!();
                i += 1;
                continue;
            }

            if self.is_block_placeholder(line) || RE_BLOCK_TAG.is_match(line) {
                flush_para!();
                flush_pre!();
                out.push_str(&self.inline(line));
                out.push('\n');
                i += 1;
                continue;
            }

            if para && line.starts_with(' ') && !line.trim().is_empty() {
                flush_para!();
                pre.push(line[1..].to_string());
                i += 1;
                continue;
            }
            flush_pre!();

            paragraph.push(line.to_string());
            i += 1;
        }
        flush_para!();
        flush_list!();
        flush_pre!();
        out
    }

    fn cell_split(cell: &str) -> (String, String) {
        // attributes | content
        let b = cell.as_bytes();
        let mut depth = 0i32;
        let mut i = 0;
        while i < b.len() {
            if i + 1 < b.len() && b[i] == b'[' && b[i + 1] == b'[' {
                depth += 1;
                i += 2;
                continue;
            }
            if i + 1 < b.len() && b[i] == b']' && b[i + 1] == b']' {
                depth -= 1;
                i += 2;
                continue;
            }
            if b[i] == b'|' && depth == 0 {
                let attrs = &cell[..i];
                if RE_ATTRS_ONLY.is_match(attrs) && !attrs.trim().is_empty() {
                    return (attrs.to_string(), cell[i + 1..].to_string());
                }
                break;
            }
            i += 1;
        }
        (String::new(), cell.to_string())
    }

    fn table(&mut self, lines: &[&str]) -> String {
        struct Cell {
            th: bool,
            attrs: String,
            content: String,
        }
        struct Row {
            attrs: String,
            cells: Vec<Cell>,
        }
        let first = lines[0].trim_start();
        let tattrs = sanitize_attrs(&first[2..]);
        let mut caption: Option<String> = None;
        let mut rows: Vec<Row> = Vec::new();
        let mut before = String::new();
        let mut depth = 0;
        let mut in_caption = false;

        for raw in &lines[1..] {
            let l = raw.trim_start();
            if depth > 0 {
                if l.starts_with("{|") {
                    depth += 1;
                } else if l.starts_with("|}") {
                    depth -= 1;
                }
                if let Some(c) = rows.last_mut().and_then(|r| r.cells.last_mut()) {
                    c.content.push('\n');
                    c.content.push_str(raw);
                }
                continue;
            }
            if l.starts_with("|}") {
                break;
            }
            if l.starts_with("{|") {
                depth = 1;
                if rows.is_empty() {
                    rows.push(Row { attrs: String::new(), cells: Vec::new() });
                }
                let r = rows.last_mut().unwrap();
                if r.cells.is_empty() {
                    r.cells.push(Cell { th: false, attrs: String::new(), content: String::new() });
                }
                let c = r.cells.last_mut().unwrap();
                c.content.push('\n');
                c.content.push_str(raw);
                continue;
            }
            if let Some(rest) = l.strip_prefix("|+") {
                caption = Some(Self::cell_split(rest).1);
                in_caption = true;
                continue;
            }
            if let Some(rest) = l.strip_prefix("|-") {
                in_caption = false;
                rows.push(Row { attrs: sanitize_attrs(rest.trim_start_matches('-')), cells: Vec::new() });
                continue;
            }
            let (is_cell, th, rest) = if let Some(r) = l.strip_prefix('!') {
                (true, true, r)
            } else if let Some(r) = l.strip_prefix('|') {
                (true, false, r)
            } else {
                (false, false, l)
            };
            if is_cell {
                in_caption = false;
                if rows.is_empty() {
                    rows.push(Row { attrs: String::new(), cells: Vec::new() });
                }
                let pieces: Vec<String> = if th {
                    rest.split("!!").flat_map(|p| p.split("||")).map(|s| s.to_string()).collect()
                } else {
                    rest.split("||").map(|s| s.to_string()).collect()
                };
                for p in pieces {
                    let (a, c) = Self::cell_split(&p);
                    rows.last_mut().unwrap().cells.push(Cell { th, attrs: sanitize_attrs(&a), content: c });
                }
            } else if in_caption {
                if let Some(c) = caption.as_mut() {
                    c.push('\n');
                    c.push_str(raw);
                }
            } else if let Some(c) = rows.last_mut().and_then(|r| r.cells.last_mut()) {
                c.content.push('\n');
                c.content.push_str(raw);
            } else {
                before.push_str(raw);
                before.push('\n');
            }
        }

        let mut out = String::new();
        if !before.trim().is_empty() {
            out.push_str(&self.blocks(&before, true));
        }
        out.push_str(&format!("<table{}>", tattrs));
        if let Some(c) = caption {
            out.push_str(&format!("<caption>{}</caption>", self.inline(c.trim())));
        }
        out.push_str("<tbody>");
        for r in rows {
            if r.cells.is_empty() {
                continue;
            }
            out.push_str(&format!("<tr{}>", r.attrs));
            for c in r.cells {
                let tag = if c.th { "th" } else { "td" };
                let content = c.content.trim_matches(|ch| ch == ' ' || ch == '\t');
                let html = if content.contains('\n') {
                    let (first, rest) = content.split_once('\n').unwrap();
                    let mut h = self.inline(first.trim());
                    let restb = self.blocks(rest, true);
                    if !restb.trim().is_empty() {
                        h.push('\n');
                        h.push_str(&restb);
                    }
                    h
                } else {
                    self.inline(content.trim())
                };
                out.push_str(&format!("<{tag}{}>{}</{tag}>", c.attrs, html));
            }
            out.push_str("</tr>");
        }
        out.push_str("</tbody></table>");
        out
    }

    fn toc(&self) -> String {
        if self.headings.is_empty() {
            return String::new();
        }
        let min = self.headings.iter().map(|h| h.level).min().unwrap_or(2);
        let mut counters = [0usize; 7];
        let mut s = String::from("<div id=\"toc\" class=\"toc\"><div class=\"toctitle\">Contents</div><ul>");
        for h in &self.headings {
            let depth = h.level - min + 1;
            counters[depth] += 1;
            for c in counters.iter_mut().skip(depth + 1) {
                *c = 0;
            }
            let num: Vec<String> = (1..=depth).map(|d| counters[d].max(1).to_string()).collect();
            s.push_str(&format!(
                "<li class=\"toclevel-{}\"><a href=\"#{}\"><span class=\"tocnumber\">{}</span> {}</a></li>",
                depth,
                escape(&h.anchor),
                num.join("."),
                escape(&h.text)
            ));
        }
        s.push_str("</ul></div>");
        s
    }

    pub fn render(mut self, src: &str) -> Rendered {
        if let Some(c) = RE_REDIRECT.captures(src) {
            if let Some(t) = title::normalize(&c[1]) {
                let html = format!(
                    "<div class=\"redirectmsg\">Redirect to: <a href=\"{}\">{}</a></div>",
                    title::url(&t),
                    escape(&t)
                );
                // still collect categories
                let _ = self.inline(src);
                return Rendered { html, categories: self.categories, redirect: Some(t) };
            }
        }
        let s = self.prepare_page(src);
        let s = self.expand_str(&s, None);
        let s = self.render_galleries(&s);
        let s = self.extract_refs(&s);

        let mut notoc = false;
        let mut forcetoc = false;
        let mut toc_here = false;
        let s = RE_MAGIC
            .replace_all(&s, |c: &regex::Captures| match &c[1] {
                "NOTOC" => { notoc = true; String::new() }
                "FORCETOC" => { forcetoc = true; String::new() }
                "TOC" => { toc_here = true; "\u{2}TOC\u{2}".into() }
                "NOEDITSECTION" | "NEWSECTIONLINK" | "NONEWSECTIONLINK" | "NOGALLERY" | "HIDDENCAT" | "INDEX" | "NOINDEX" | "STATICREDIRECT" | "NOTITLE" | "DISAMBIG" | "EXPECTUNUSEDCATEGORY" | "NOCC" | "NOCONTENTCONVERT" => String::new(),
                other => format!("__{}__", other),
            })
            .into_owned();

        let mut html = self.blocks(&s, true);
        if !self.refs.is_empty() && self.refs_placed < self.refs.len() {
            let list = self.references_html();
            html.push_str("<h2 id=\"References\">References</h2>");
            html.push_str(&list);
        }
        let show_toc = !notoc && (toc_here || forcetoc || self.headings.len() >= 4);
        if show_toc {
            let toc = self.toc();
            if html.contains("\u{2}TOC\u{2}") {
                html = html.replacen("\u{2}TOC\u{2}", &toc, 1);
            } else if let Some(pos) = html.find("<h") {
                html.insert_str(pos, &toc);
            }
        }
        html = html.replace("\u{2}TOC\u{2}", "").replace("<p>\u{2}TOC\u{2}</p>", "");
        let html = self.unstrip(&html);
        Rendered { html: sanitize_html(&html), categories: self.categories, redirect: None }
    }
}

fn find_def_colon(s: &str) -> Option<usize> {
    // first ':' not inside [[ ]] or a URL scheme
    let b = s.as_bytes();
    let mut depth = 0;
    let mut i = 0;
    while i < b.len() {
        if i + 1 < b.len() && &b[i..i + 2] == b"[[" { depth += 1; i += 2; continue; }
        if i + 1 < b.len() && &b[i..i + 2] == b"]]" { depth -= 1; i += 2; continue; }
        if b[i] == b':' && depth == 0 && !s[..i].ends_with("http") && !s[..i].ends_with("https") {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Final safety net: balance tags and enforce the whitelist.
pub fn sanitize_html(html: &str) -> String {
    static CLEANER: LazyLock<ammonia::Builder<'static>> = LazyLock::new(|| {
        let mut b = ammonia::Builder::default();
        let mut tags: HashSet<&'static str> = INLINE_TAGS.iter().copied().collect();
        for t in ["a", "img", "pre", "video", "audio", "ol", "nav", "section", "sup", "figure", "figcaption"] {
            tags.insert(t);
        }
        b.tags(tags);
        let mut generic: HashSet<&'static str> = ALLOWED_ATTRS.iter().copied().collect();
        generic.insert("data-c");
        b.generic_attributes(generic);
        let mut tag_attrs: HashMap<&'static str, HashSet<&'static str>> = HashMap::new();
        tag_attrs.insert("a", ["href"].into_iter().collect());
        tag_attrs.insert("img", ["src", "alt", "loading", "decoding"].into_iter().collect());
        tag_attrs.insert("video", ["src", "controls", "preload"].into_iter().collect());
        tag_attrs.insert("audio", ["src", "controls", "preload"].into_iter().collect());
        b.tag_attributes(tag_attrs);
        b.link_rel(Some("noopener"));
        b.url_relative(ammonia::UrlRelative::PassThrough);
        b.url_schemes(["http", "https", "mailto"].into_iter().collect());
        b.strip_comments(true);
        b.id_prefix(None);
        b.attribute_filter(|_el, attr, value| {
            if attr == "style" && !safe_style(value) {
                None
            } else {
                Some(value.into())
            }
        });
        b
    });
    CLEANER.clean(html).to_string()
}

// ------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    struct T {
        pages: HashMap<String, String>,
    }
    impl Ctx for T {
        fn page_exists(&self, t: &str) -> bool {
            self.pages.contains_key(t)
        }
        fn file_exists(&self, n: &str) -> bool {
            n == "Spawn.png"
        }
        fn source(&self, t: &str) -> Option<String> {
            self.pages.get(t).cloned()
        }
        fn page_title(&self) -> &str {
            "Test"
        }
        fn site_name(&self) -> &str {
            "2b2t Wiki"
        }
    }

    fn r(src: &str) -> Rendered {
        let mut pages = HashMap::new();
        pages.insert("Template:Hi".into(), "Hello {{{1|world}}}!<noinclude>[[Category:T]]</noinclude>".into());
        pages.insert("Template:Box".into(), "<div class=\"box\">{{{title}}}: {{{body|none}}}</div>".into());
        pages.insert("Template:If".into(), "{{#if:{{{x|}}}|yes|no}}-{{#switch:{{{y}}}|a|b=AB|c=C|#default=D}}".into());
        pages.insert("Spawn".into(), "x".into());
        let t = T { pages };
        Renderer::new(&t).render(src)
    }

    #[test]
    fn templates() {
        assert!(r("{{Hi}}").html.contains("Hello world!"));
        assert!(r("{{hi|there}}").html.contains("Hello there!"));
        assert!(r("{{Box|title=T|body=[[Spawn|the spawn]]}}").html.contains("<div class=\"box\">T: <a href=\"/wiki/Spawn\""));
        assert!(r("{{If|x=1|y=a}}").html.contains("yes-AB"));
        assert!(r("{{If|y=q}}").html.contains("no-D"));
        assert!(r("{{#expr: (2+3)*4}}").html.contains("20"));
        assert!(r("{{Missing}}").html.contains("class=\"new\""));
        assert!(r("{{Hi}}").categories.is_empty());
    }

    #[test]
    fn inline_and_blocks() {
        let h = r("'''bold''' and ''it'' [[Spawn]] [[Nope|x]] [https://2b2t.org site]\n\n* a\n** b\n# c\n\n== Head ==\ntext<script>alert(1)</script>").html;
        assert!(h.contains("<b>bold</b>"));
        assert!(h.contains("<i>it</i>"));
        assert!(h.contains("href=\"/wiki/Spawn\""));
        assert!(h.contains("class=\"new\""));
        assert!(h.contains("https://2b2t.org"));
        assert!(h.contains("<ul><li>a<ul><li>b</li></ul></li></ul>"));
        assert!(h.contains("<ol><li>c</li></ol>"));
        assert!(h.contains("<h2 id=\"Head\">Head</h2>"));
        assert!(!h.contains("<script"));
    }

    #[test]
    fn tables_files_refs() {
        let h = r("{| class=\"wikitable\"\n! A !! B\n|-\n| style=\"color:red\" | 1 || 2\n|}\n[[File:Spawn.png|thumb|Spawn area]] text<ref>Source one</ref><ref name=a>Two</ref><ref name=a/>\n[[Category:Places]]").html;
        assert!(h.contains("<table class=\"wikitable\">"));
        assert!(h.contains("<th>A</th><th>B</th>"));
        assert!(h.contains("<td style=\"color:red\">1</td>"));
        assert!(h.contains("<img src=\"/images/Spawn.png?w=250\""));
        assert!(h.contains("Spawn area"));
        assert!(h.contains("[2]"));
        assert!(h.contains("class=\"references\""));
        let rr = r("[[Category:Places]]");
        assert_eq!(rr.categories, vec!["Places".to_string()]);
    }

    #[test]
    fn redirect_and_nowiki() {
        assert_eq!(r("#REDIRECT [[Spawn]]").redirect.as_deref(), Some("Spawn"));
        assert!(r("<nowiki>{{Hi}} [[x]]</nowiki>").html.contains("{{Hi}} [[x]]"));
        assert!(r("<gallery>\nSpawn.png|cap\n</gallery>").html.contains("gallerybox"));
    }
}
