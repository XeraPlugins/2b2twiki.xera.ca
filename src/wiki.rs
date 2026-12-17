//! Glue between storage and the renderer: page HTML with caching, and
//! rewriting of HTML imported from Miraheze so it points at this site.

use crate::{db, render, title};
use anyhow::Result;
use regex::Regex;
use rusqlite::Connection;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::LazyLock;

pub struct DbCtx<'a> {
    conn: &'a Connection,
    title: String,
    site: String,
    exists: RefCell<HashMap<String, bool>>,
    files: RefCell<HashMap<String, bool>>,
    sources: RefCell<HashMap<String, Option<String>>>,
}

impl<'a> DbCtx<'a> {
    pub fn new(conn: &'a Connection, title: &str) -> Self {
        let site = db::get_setting(conn, "sitename").ok().flatten().unwrap_or_else(|| "2b2t Wiki".into());
        Self {
            conn,
            title: title.to_string(),
            site,
            exists: RefCell::default(),
            files: RefCell::default(),
            sources: RefCell::default(),
        }
    }
}

impl render::Ctx for DbCtx<'_> {
    fn page_exists(&self, t: &str) -> bool {
        if let Some(v) = self.exists.borrow().get(t) {
            return *v;
        }
        let v = db::page_exists(self.conn, t).unwrap_or(false);
        self.exists.borrow_mut().insert(t.to_string(), v);
        v
    }
    fn file_exists(&self, n: &str) -> bool {
        if let Some(v) = self.files.borrow().get(n) {
            return *v;
        }
        let v = db::file_exists(self.conn, n).unwrap_or(false);
        self.files.borrow_mut().insert(n.to_string(), v);
        v
    }
    fn source(&self, t: &str) -> Option<String> {
        if let Some(v) = self.sources.borrow().get(t) {
            return v.clone();
        }
        let v = db::current_content(self.conn, t).ok().flatten();
        self.sources.borrow_mut().insert(t.to_string(), v.clone());
        v
    }
    fn page_title(&self) -> &str {
        &self.title
    }
    fn site_name(&self) -> &str {
        &self.site
    }
}

pub fn render_text(conn: &Connection, page_title: &str, src: &str) -> render::Rendered {
    let ctx = DbCtx::new(conn, page_title);
    render::Renderer::new(&ctx).render(src)
}

#[allow(dead_code)]
pub struct PageView {
    pub html: String,
    pub categories: Vec<String>,
    pub redirect: Option<String>,
    pub rev_id: i64,
    pub content: String,
}

/// HTML for the current revision of a page, using imported HTML or the cache when possible.
pub fn page_view(conn: &Connection, t: &str) -> Result<Option<PageView>> {
    let Some(p) = db::page(conn, t)? else { return Ok(None) };
    let Some(rev_id) = p.current_rev else { return Ok(None) };
    let Some(rev) = db::revision(conn, rev_id)? else { return Ok(None) };
    let content = rev.content;

    let is_code = t.ends_with(".css") || t.ends_with(".js") || t.ends_with(".json") || t.starts_with("Module:");
    if is_code {
        let html = format!("<pre class=\"code\">{}</pre>", render::escape(&content));
        return Ok(Some(PageView { html, categories: vec![], redirect: None, rev_id, content }));
    }

    if p.imported_rev == Some(rev_id) {
        if let Some(h) = p.imported_html {
            let r = render_text(conn, t, &content);
            if r.redirect.is_some() {
                return Ok(Some(PageView { html: r.html, categories: r.categories, redirect: r.redirect, rev_id, content }));
            }
            let cats = db::categories_of(conn, t)?;
            return Ok(Some(PageView { html: h, categories: cats, redirect: None, rev_id, content }));
        }
    }
    if let Some(h) = p.html_cache {
        let redirect = if content.trim_start().len() > 9 && content.trim_start()[..9].eq_ignore_ascii_case("#redirect") {
            render_text(conn, t, &content).redirect
        } else {
            None
        };
        let cats = db::categories_of(conn, t)?;
        return Ok(Some(PageView { html: h, categories: cats, redirect, rev_id, content }));
    }
    let r = render_text(conn, t, &content);
    db::set_page_html_cache(conn, t, &r.html)?;
    db::set_categories(conn, t, &r.categories)?;
    Ok(Some(PageView { html: r.html, categories: r.categories, redirect: r.redirect, rev_id, content }))
}

// ------------------------------------------------------------ imported HTML

static RE_SRCSET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"\s(?:srcset|data-srcset)="[^"]*""#).unwrap());
static RE_UPLOAD_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(src|href|data-src)="((?:https?:)?//[^"\s]+?)/(thumb/)?[0-9a-f]/[0-9a-f]{2}/([^/"?#]+)(?:/(\d+)px-[^"]*)?""#).unwrap()
});
static RE_REDLINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"href="(?:https?://[^"/]+)?/w/index\.php\?title=([^"&]+)[^"]*""#).unwrap());
static RE_SCRIPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<script\b.*?</script\s*>").unwrap());
static RE_ON_ATTR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\son[a-z]+\s*=\s*("[^"]*"|'[^']*')"#).unwrap());

/// Rewrite HTML from the source wiki's parser so links and images resolve locally.
pub fn rewrite_imported(html: &str, source_origin: &str) -> String {
    let mut s = RE_SCRIPT.replace_all(html, "").into_owned();
    s = RE_ON_ATTR.replace_all(&s, "").into_owned();
    s = RE_SRCSET.replace_all(&s, "").into_owned();
    s = RE_UPLOAD_URL
        .replace_all(&s, |c: &regex::Captures| {
            let name = percent_encoding::percent_decode_str(&c[4]).decode_utf8_lossy().replace('_', " ");
            let mut url = title::image_url(&name);
            if let Some(w) = c.get(5) {
                url.push_str(&format!("?w={}", w.as_str()));
            }
            format!("{}=\"{}\"", &c[1], url)
        })
        .into_owned();
    s = RE_REDLINK
        .replace_all(&s, |c: &regex::Captures| {
            let t = percent_encoding::percent_decode_str(&c[1]).decode_utf8_lossy().to_string();
            format!("href=\"{}\"", title::url(&t.replace('_', " ")))
        })
        .into_owned();
    if !source_origin.is_empty() {
        s = s.replace(&format!("href=\"{}/wiki/", source_origin), "href=\"/wiki/");
        let schemeless = source_origin.trim_start_matches("https:").trim_start_matches("http:");
        s = s.replace(&format!("href=\"{}/wiki/", schemeless), "href=\"/wiki/");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rewrite() {
        let h = r#"<a href="/wiki/File:Spawn_2019.png" class="mw-file-description"><img src="https://static.wikitide.net/2b2twiki/thumb/a/ab/Spawn_2019.png/300px-Spawn_2019.png" srcset="x 1.5x" width="300"></a><a href="/w/index.php?title=Nope_Page&amp;action=edit&amp;redlink=1" class="new">x</a><a href="https://2b2t.miraheze.org/wiki/Spawn">s</a><a href="https://static.wikitide.net/2b2twiki/c/cd/Song.ogg">m</a>"#;
        let o = rewrite_imported(h, "https://2b2t.miraheze.org");
        assert!(o.contains(r#"src="/images/Spawn_2019.png?w=300""#), "{o}");
        assert!(!o.contains("srcset"));
        assert!(o.contains(r#"href="/wiki/Nope_Page""#), "{o}");
        assert!(o.contains(r#"href="/wiki/Spawn""#));
        assert!(o.contains(r#"href="/images/Song.ogg""#));
    }
}
