//! Route handlers.

use crate::web::{fmt_time, notice, page, raw, AppError, AppState, HResult, Req, Tabs};
use crate::{auth, db, images, title, wiki};
use axum::{
    extract::{Multipart, Path, Query, RawQuery, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    Form,
};
use maud::{html, Markup};
use serde::Deserialize;

fn redirect(to: &str) -> Response {
    Redirect::to(to).into_response()
}

fn require_user(req: &Req, returnto: &str) -> Result<db::User, Response> {
    match &req.user {
        Some(u) => Ok(u.clone()),
        None => Err(redirect(&format!(
            "/special/login?returnto={}",
            percent_encoding::utf8_percent_encode(returnto, percent_encoding::NON_ALPHANUMERIC)
        ))),
    }
}

fn require_admin(req: &Req) -> Result<db::User, AppError> {
    match &req.user {
        Some(u) if u.is_admin => Ok(u.clone()),
        _ => Err(AppError::Forbidden("Only wiki admins can do that.".into())),
    }
}

fn status_badge(s: &str) -> Markup {
    html! { span class={ "status " (s) } { (s) } }
}

fn user_link(name: &str) -> Markup {
    html! { a href=(format!("/special/contributions/{}", title::encode_path(name))) { (name) } }
}

fn diff_table(old: &str, new: &str) -> Markup {
    let diff = similar::TextDiff::from_lines(old, new);
    let groups = diff.grouped_ops(3);
    html! {
        @if groups.is_empty() {
            p.muted { "No changes." }
        } @else {
            table.diff {
                @for (gi, group) in groups.iter().enumerate() {
                    @if gi > 0 { tr.sep { td colspan="3" { "⋯" } } }
                    @for op in group {
                        @for ch in diff.iter_changes(op) {
                            @let (cls, sign) = match ch.tag() {
                                similar::ChangeTag::Delete => ("del", "−"),
                                similar::ChangeTag::Insert => ("ins", "+"),
                                similar::ChangeTag::Equal => ("eq", " "),
                            };
                            tr class=(cls) {
                                td.ln { (ch.old_index().map(|i| (i + 1).to_string()).unwrap_or_default()) }
                                td.ln { (ch.new_index().map(|i| (i + 1).to_string()).unwrap_or_default()) }
                                td.code { span.sign { (sign) } (ch.value().trim_end_matches('\n')) }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn file_media(name: &str, mime: &str) -> Markup {
    let url = title::image_url(name);
    html! {
        @if mime.starts_with("image/") {
            a href=(url) { img.file-preview src=(url) alt=(name); }
        } @else if mime.starts_with("video/") {
            video.file-preview controls preload="metadata" src=(url) {}
        } @else if mime.starts_with("audio/") {
            audio controls preload="metadata" src=(url) {}
        } @else {
            a href=(url) { (name) }
        }
    }
}

fn human_size(n: i64) -> String {
    let n = n as f64;
    if n >= 1048576.0 { format!("{:.1} MB", n / 1048576.0) } else if n >= 1024.0 { format!("{:.0} KB", n / 1024.0) } else { format!("{} bytes", n) }
}

// ---------------------------------------------------------------- basic

pub async fn root(req: Req) -> Response {
    redirect(&title::url(&req.site.main_page))
}

pub async fn not_found(req: Req) -> Response {
    let mut r = page(&req, "Not found", None, html! { h1 { "Not found" } p { "There's nothing at this address." } });
    *r.status_mut() = StatusCode::NOT_FOUND;
    r
}

pub async fn robots() -> Response {
    ([(header::CONTENT_TYPE, "text/plain")], "User-agent: *\nDisallow: /special/\nDisallow: /*?action=\nDisallow: /*?oldid=\nDisallow: /*?diff=\n").into_response()
}

pub async fn style_css() -> Response {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=3600")],
        include_str!("../static/style.css"),
    )
        .into_response()
}

pub async fn site_css(State(st): State<AppState>) -> HResult {
    let css = st
        .db
        .run(|c| Ok(db::current_content(c, "MediaWiki:Common.css")?.unwrap_or_default()))
        .await?;
    // Imported stylesheets may reference remote images; those are blocked by CSP anyway.
    Ok((
        [(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "public, max-age=300")],
        css,
    )
        .into_response())
}

// ---------------------------------------------------------------- wiki pages

#[derive(Deserialize, Default)]
pub struct WikiQuery {
    action: Option<String>,
    oldid: Option<i64>,
    diff: Option<i64>,
    rdfrom: Option<String>,
    redirect: Option<String>,
    submitted: Option<i64>,
}

pub async fn wiki_get(
    State(st): State<AppState>,
    req: Req,
    Path(raw_title): Path<String>,
    Query(q): Query<WikiQuery>,
    RawQuery(rq): RawQuery,
) -> HResult {
    let Some(t) = title::normalize(&raw_title) else {
        return Err(AppError::BadRequest("That is not a valid page title.".into()));
    };
    if t.replace(' ', "_") != raw_title {
        let mut to = title::url(&t);
        if let Some(rq) = rq {
            to.push('?');
            to.push_str(&rq);
        }
        return Ok(Redirect::permanent(&to).into_response());
    }
    match q.action.as_deref() {
        Some("edit") => return edit_page(st, req, t, None, None).await,
        Some("history") => return history(st, req, t).await,
        Some("raw") => {
            let c = st.db.run(move |c| db::current_content(c, &t)).await?;
            return match c {
                Some(c) => Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], c).into_response()),
                None => Err(AppError::NotFound("No such page.".into())),
            };
        }
        _ => {}
    }
    if let Some(id) = q.diff {
        return diff_view(st, req, t, id).await;
    }
    if let Some(id) = q.oldid {
        return old_view(st, req, t, id).await;
    }
    view(st, req, t, q).await
}

struct ViewData {
    pv: Option<wiki::PageView>,
    pending: i64,
    file: Option<db::FileRow>,
    members: Vec<String>,
    submitted: Option<db::Revision>,
}

async fn view(st: AppState, req: Req, t: String, q: WikiQuery) -> HResult {
    let t2 = t.clone();
    let submitted_id = q.submitted;
    let d = st
        .db
        .run(move |c| {
            let pv = wiki::page_view(c, &t2)?;
            let pending = db::pending_for_page(c, &t2)?;
            let file = match t2.strip_prefix("File:") {
                Some(n) => db::file_by_name(c, n)?,
                None => None,
            };
            let members = match t2.strip_prefix("Category:") {
                Some(n) => db::category_members(c, n)?,
                None => vec![],
            };
            let submitted = match submitted_id {
                Some(id) => db::revision(c, id)?.filter(|r| r.page_title == t2),
                None => None,
            };
            Ok(ViewData { pv, pending, file, members, submitted })
        })
        .await?;

    if let Some(pv) = &d.pv {
        if let Some(target) = &pv.redirect {
            if q.redirect.as_deref() != Some("no") && q.rdfrom.is_none() && target != &t {
                let to = format!(
                    "{}?rdfrom={}",
                    title::url(target),
                    percent_encoding::utf8_percent_encode(&t, percent_encoding::NON_ALPHANUMERIC)
                );
                return Ok(redirect(&to));
            }
        }
    }

    let is_cat = t.starts_with("Category:");
    let exists = d.pv.is_some() || d.file.is_some() || (is_cat && !d.members.is_empty());
    let (subcats, files, pages): (Vec<&String>, Vec<&String>, Vec<&String>) = {
        let mut a = vec![];
        let mut b = vec![];
        let mut c = vec![];
        for m in &d.members {
            if m.starts_with("Category:") { a.push(m) } else if m.starts_with("File:") { b.push(m) } else { c.push(m) }
        }
        (a, b, c)
    };
    let body = html! {
        h1.page-title { (t) }
        @if let Some(from) = &q.rdfrom {
            p.redirected { "(Redirected from " a href={ (title::url(from)) "?redirect=no" } { (from) } ")" }
        }
        @if let Some(r) = &d.submitted {
            @if r.status == "pending" {
                (notice("info", html! { "Thanks! Your edit was submitted and is waiting for an admin to review it. "
                    a href={ (title::url(&t)) "?oldid=" (r.id) } { "View your pending version" } "." }))
            }
        }
        @if d.pending > 0 && req.user.is_some() {
            (notice("pending", html! { (d.pending) " pending edit" @if d.pending != 1 { "s" } " awaiting review. "
                @if req.is_admin() { a href="/special/queue" { "Open the review queue" } } @else { a href={ (title::url(&t)) "?action=history" } { "See history" } } }))
        }
        @if let Some(f) = &d.file {
            div.filepage {
                (file_media(&f.name, &f.mime))
                table.fileinfo {
                    tr { th { "File" } td { a href=(title::image_url(&f.name)) { (f.name) } } }
                    tr { th { "Type" } td { (f.mime) } }
                    tr { th { "Size" } td { (human_size(f.size)) } }
                    tr { th { "Uploaded by" } td { (f.uploader) " on " (fmt_time(f.created_at)) } }
                }
                p { a href={ "/special/upload?name=" (percent_encoding::utf8_percent_encode(&f.name, percent_encoding::NON_ALPHANUMERIC)) } { "Upload a new version of this file" } }
                @if d.pv.is_none() && !f.description.is_empty() {
                    div.description { (f.description) }
                }
            }
        }
        @if let Some(pv) = &d.pv {
            div.wiki-content { (raw(&pv.html)) }
        } @else if !exists {
            div.missing {
                p { "This page doesn't exist yet." }
                @if t.starts_with("File:") {
                    p { a.button href={ "/special/upload?name=" (percent_encoding::utf8_percent_encode(&t[5..], percent_encoding::NON_ALPHANUMERIC)) } { "Upload this file" } }
                } @else {
                    p { a.button href={ (title::url(&t)) "?action=edit" } { "Create this page" } }
                }
                p { a href={ "/special/search?fulltext=1&q=" (percent_encoding::utf8_percent_encode(title::without_namespace(&t), percent_encoding::NON_ALPHANUMERIC)) } { "Search for this title" } }
            }
        }
        @if is_cat && !d.members.is_empty() {
            div.category-members {
                @if !subcats.is_empty() {
                    h2 { "Subcategories" }
                    ul.columns { @for m in &subcats { li { a href=(title::url(m)) { (title::without_namespace(m)) } } } }
                }
                @if !pages.is_empty() {
                    h2 { "Pages in category \"" (title::without_namespace(&t)) "\"" }
                    p.muted { (pages.len()) " pages" }
                    ul.columns { @for m in &pages { li { a href=(title::url(m)) { (m) } } } }
                }
                @if !files.is_empty() {
                    h2 { "Files in this category" }
                    ul.gallery {
                        @for m in &files {
                            li.gallerybox {
                                div.gallery-thumb { a href=(title::url(m)) { img src={ (title::image_url(title::without_namespace(m))) "?w=180" } alt=(m) loading="lazy"; } }
                                div.gallerytext { (title::without_namespace(m)) }
                            }
                        }
                    }
                }
            }
        }
        @if let Some(pv) = &d.pv {
            @if !pv.categories.is_empty() {
                div.catlinks {
                    "Categories: "
                    @for (i, c) in pv.categories.iter().enumerate() {
                        @if i > 0 { " · " }
                        a href=(title::url(&format!("Category:{}", c))) { (c) }
                    }
                }
            }
        }
    };
    let mut resp = page(&req, &t, Some(Tabs { title: &t, active: "read" }), body);
    if !exists {
        *resp.status_mut() = StatusCode::NOT_FOUND;
    }
    Ok(resp)
}

async fn old_view(st: AppState, req: Req, t: String, id: i64) -> HResult {
    let t2 = t.clone();
    let (rev, html, current) = st
        .db
        .run(move |c| {
            let rev = db::revision(c, id)?.filter(|r| r.page_title == t2);
            let html = rev.as_ref().map(|r| wiki::render_text(c, &t2, &r.content).html);
            let current = db::page(c, &t2)?.and_then(|p| p.current_rev);
            Ok((rev, html, current))
        })
        .await?;
    let Some(rev) = rev else { return Err(AppError::NotFound("No such revision.".into())) };
    let can_see = rev.status == "approved"
        || req.is_admin()
        || req.user.as_ref().map(|u| u.username == rev.author_name).unwrap_or(false);
    if !can_see {
        return Err(AppError::Forbidden("This revision hasn't been approved yet.".into()));
    }
    let body = html! {
        h1.page-title { (t) }
        (notice(if rev.status == "approved" { "info" } else { "pending" }, html! {
            @if Some(rev.id) == current { "This is the current revision" } @else { "Revision " (rev.id) }
            " by " (user_link(&rev.author_name)) " at " (fmt_time(rev.created_at)) " " (status_badge(&rev.status))
            @if !rev.comment.is_empty() { " — " i { (rev.comment) } }
            @if !rev.review_note.is_empty() { br; "Reviewer note: " (rev.review_note) }
            " · " a href={ (title::url(&t)) "?diff=" (rev.id) } { "diff" }
            @if req.is_admin() && rev.status == "pending" { " · " a href={ "/special/review/" (rev.id) } { "review" } }
        }))
        div.wiki-content { (raw(&html.unwrap_or_default())) }
    };
    Ok(page(&req, &t, Some(Tabs { title: &t, active: "history" }), body))
}

/// Content and id of the revision a diff should compare against.
fn diff_base(c: &rusqlite::Connection, rev: &db::Revision) -> anyhow::Result<(Option<i64>, String)> {
    if let Some(b) = rev.base_rev {
        if let Some(r) = db::revision(c, b)? {
            return Ok((Some(b), r.content));
        }
    }
    let prev: Option<i64> = rusqlite::OptionalExtension::optional(c.query_row(
        "SELECT id FROM revisions WHERE page_title=?1 AND id<?2 AND status='approved' ORDER BY id DESC LIMIT 1",
        rusqlite::params![rev.page_title, rev.id],
        |r| r.get(0),
    ))?;
    match prev {
        Some(p) => Ok((Some(p), db::revision(c, p)?.map(|r| r.content).unwrap_or_default())),
        None => Ok((None, String::new())),
    }
}

async fn diff_view(st: AppState, req: Req, t: String, id: i64) -> HResult {
    let t2 = t.clone();
    let res = st
        .db
        .run(move |c| {
            let Some(rev) = db::revision(c, id)?.filter(|r| r.page_title == t2) else { return Ok(None) };
            let (base_id, base) = diff_base(c, &rev)?;
            Ok(Some((rev, base_id, base)))
        })
        .await?;
    let Some((rev, base_id, base)) = res else { return Err(AppError::NotFound("No such revision.".into())) };
    let can_see = rev.status == "approved"
        || req.is_admin()
        || req.user.as_ref().map(|u| u.username == rev.author_name).unwrap_or(false);
    if !can_see {
        return Err(AppError::Forbidden("This revision hasn't been approved yet.".into()));
    }
    let body = html! {
        h1.page-title { (t) ": changes" }
        p {
            @if let Some(b) = base_id { "Comparing " a href={ (title::url(&t)) "?oldid=" (b) } { "revision " (b) } " with " } @else { "New page: " }
            a href={ (title::url(&t)) "?oldid=" (rev.id) } { "revision " (rev.id) }
            " by " (user_link(&rev.author_name)) " (" (fmt_time(rev.created_at)) ") " (status_badge(&rev.status))
        }
        @if !rev.comment.is_empty() { p { "Summary: " i { (rev.comment) } } }
        (diff_table(&base, &rev.content))
    };
    Ok(page(&req, &t, Some(Tabs { title: &t, active: "history" }), body))
}

async fn history(st: AppState, req: Req, t: String) -> HResult {
    let t2 = t.clone();
    let (revs, current) = st
        .db
        .run(move |c| Ok((db::history(c, &t2)?, db::page(c, &t2)?.and_then(|p| p.current_rev))))
        .await?;
    let body = html! {
        h1.page-title { (t) ": history" }
        @if revs.is_empty() { p { "This page has no history." } } @else {
            table.list {
                thead { tr { th { "Revision" } th { "Date" } th { "Author" } th { "Summary" } th { "Status" } th {} } }
                tbody {
                    @for r in &revs {
                        tr class=(if Some(r.id) == current { "current" } else { "" }) {
                            td { a href={ (title::url(&t)) "?oldid=" (r.id) } { (r.id) } @if Some(r.id) == current { " (current)" } }
                            td { (fmt_time(r.created_at)) }
                            td { (user_link(&r.author_name)) }
                            td { (r.comment) }
                            td { (status_badge(&r.status)) }
                            td {
                                a href={ (title::url(&t)) "?diff=" (r.id) } { "diff" }
                                @if req.is_admin() && r.status == "pending" { " · " a href={ "/special/review/" (r.id) } { "review" } }
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(page(&req, &t, Some(Tabs { title: &t, active: "history" }), body))
}

async fn edit_page(st: AppState, req: Req, t: String, draft: Option<(String, String, Option<i64>)>, preview: Option<String>) -> HResult {
    let user = match require_user(&req, &format!("{}?action=edit", title::url(&t))) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    let t2 = t.clone();
    let (current, cur_rev, pending) = st
        .db
        .run(move |c| {
            let p = db::page(c, &t2)?;
            let cur_rev = p.and_then(|p| p.current_rev);
            Ok((db::current_content(c, &t2)?, cur_rev, db::pending_for_page(c, &t2)?))
        })
        .await?;
    let (content, comment, base) = match draft {
        Some(d) => d,
        None => (current.clone().unwrap_or_default(), String::new(), cur_rev),
    };
    let body = html! {
        h1.page-title { @if current.is_some() { "Editing " } @else { "Creating " } (t) }
        @if !user.is_admin {
            (notice("info", html! { "Edits are reviewed by an admin before they go live." }))
        }
        @if pending > 0 {
            (notice("pending", html! { "This page already has " (pending) " edit(s) waiting for review. "
                a href={ (title::url(&t)) "?action=history" } { "See history" } }))
        }
        @if base != cur_rev {
            (notice("warn", html! { "This page changed after you started editing. Your edit will be compared against the version you started from." }))
        }
        @if let Some(p) = &preview {
            div.preview {
                h2 { "Preview" }
                p.muted { "This is only a preview; nothing has been saved." }
                div.wiki-content { (raw(p)) }
            }
        }
        form.editform method="post" action=(title::url(&t)) {
            input type="hidden" name="csrf" value=(req.csrf);
            input type="hidden" name="base_rev" value=(base.map(|b| b.to_string()).unwrap_or_default());
            textarea name="content" rows="28" spellcheck="true" autofocus { (content) }
            label { "Summary " input type="text" name="comment" maxlength="500" value=(comment) placeholder="Briefly describe your changes"; }
            div.buttons {
                button type="submit" name="do" value="save" {
                    @if user.is_admin { "Save page" } @else { "Submit for review" }
                }
                button.secondary type="submit" name="do" value="preview" { "Show preview" }
                @if current.is_some() { button.secondary type="submit" name="do" value="changes" { "Show changes" } }
                a href=(title::url(&t)) { "Cancel" }
            }
        }
        details.help {
            summary { "Formatting help" }
            pre { "'''bold'''  ''italic''  [[Page]]  [[Page|text]]  [https://example.com label]\n== Heading ==\n* bullet\n# numbered\n[[File:Name.png|thumb|Caption]]\n{{Template|arg|name=value}}\n<ref>source</ref>\n[[Category:Name]]" }
        }
    };
    Ok(page(&req, &format!("Editing {}", t), Some(Tabs { title: &t, active: "edit" }), body))
}

#[derive(Deserialize)]
pub struct EditForm {
    csrf: String,
    #[serde(default)]
    base_rev: String,
    content: String,
    #[serde(default)]
    comment: String,
    #[serde(default)]
    r#do: String,
}

pub async fn wiki_post(State(st): State<AppState>, req: Req, Path(raw_title): Path<String>, Form(f): Form<EditForm>) -> HResult {
    let Some(t) = title::normalize(&raw_title) else {
        return Err(AppError::BadRequest("That is not a valid page title.".into()));
    };
    let user = match require_user(&req, &format!("{}?action=edit", title::url(&t))) {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    req.check_csrf(&f.csrf)?;
    let content = f.content.replace("\r\n", "\n").trim_end().to_string();
    if content.len() > 2_000_000 {
        return Err(AppError::BadRequest("That page is too large (2 MB limit).".into()));
    }
    let comment: String = f.comment.trim().chars().take(500).collect();
    let base: Option<i64> = f.base_rev.trim().parse().ok();

    match f.r#do.as_str() {
        "preview" => {
            let (t2, c2) = (t.clone(), content.clone());
            let html = st.db.run(move |c| Ok(wiki::render_text(c, &t2, &c2).html)).await?;
            return edit_page(st, req, t, Some((content, comment, base)), Some(html)).await;
        }
        "changes" => {
            let t2 = t.clone();
            let cur = st.db.run(move |c| db::current_content(c, &t2)).await?.unwrap_or_default();
            let d = diff_table(&cur, &content).into_string();
            return edit_page(st, req, t, Some((content, comment, base)), Some(d)).await;
        }
        _ => {}
    }

    let t2 = t.clone();
    let uid = user.id;
    let uname = user.username.clone();
    let approved = user.is_admin;
    let rev = st
        .db
        .run(move |c| {
            let cur = db::current_content(c, &t2)?;
            if cur.as_deref() == Some(content.as_str()) {
                return Ok(None);
            }
            if cur.is_none() && content.trim().is_empty() {
                return Ok(None);
            }
            let id = db::insert_revision(c, &t2, &content, Some(uid), &uname, &comment, approved, base, db::now(), None)?;
            Ok(Some(id))
        })
        .await?;
    Ok(match rev {
        None => redirect(&title::url(&t)),
        Some(_) if approved => redirect(&title::url(&t)),
        Some(id) => redirect(&format!("{}?submitted={}", title::url(&t), id)),
    })
}

// ---------------------------------------------------------------- auth

#[derive(Deserialize, Default)]
pub struct LoginQuery {
    returnto: Option<String>,
}

fn safe_return(r: Option<&str>) -> String {
    match r {
        Some(r) if r.starts_with('/') && !r.starts_with("//") && !r.starts_with("/\\") => r.to_string(),
        _ => "/".to_string(),
    }
}

fn login_page(req: &Req, returnto: &str, err: Option<&str>, username: &str) -> Response {
    page(req, "Log in", None, html! {
        h1 { "Log in" }
        @if let Some(e) = err { (notice("error", html! { (e) })) }
        form.authform method="post" action="/special/login" {
            input type="hidden" name="returnto" value=(returnto);
            label { "Username" input type="text" name="username" value=(username) required autocomplete="username" autofocus; }
            label { "Password" input type="password" name="password" required autocomplete="current-password"; }
            button type="submit" { "Log in" }
        }
        p { "No account? " a href="/special/signup" { "Sign up" } }
    })
}

pub async fn login_form(req: Req, Query(q): Query<LoginQuery>) -> Response {
    login_page(&req, &safe_return(q.returnto.as_deref()), None, "")
}

#[derive(Deserialize)]
pub struct LoginForm {
    username: String,
    password: String,
    #[serde(default)]
    returnto: String,
}

pub async fn login(State(st): State<AppState>, req: Req, Form(f): Form<LoginForm>) -> HResult {
    let name = f.username.trim().to_string();
    let pw = f.password.clone();
    let res = st
        .db
        .run(move |c| {
            let Some((u, hash)) = db::user_by_name(c, &name)? else {
                // burn comparable time so usernames can't be probed by timing
                let _ = auth::verify_password(&pw, auth::DUMMY_HASH);
                return Ok(None);
            };
            if !auth::verify_password(&pw, &hash) {
                return Ok(None);
            }
            let token = auth::random_token();
            let csrf = auth::random_token();
            db::create_session(c, u.id, &token, &csrf, crate::web::SESSION_TTL)?;
            Ok(Some(token))
        })
        .await?;
    match res {
        Some(token) => {
            let mut r = redirect(&safe_return(Some(&f.returnto)));
            r.headers_mut().append(header::SET_COOKIE, crate::web::session_cookie(&st, &token, crate::web::SESSION_TTL));
            Ok(r)
        }
        None => {
            let mut r = login_page(&req, &safe_return(Some(&f.returnto)), Some("Wrong username or password."), f.username.trim());
            *r.status_mut() = StatusCode::UNAUTHORIZED;
            Ok(r)
        }
    }
}

fn signup_page(req: &Req, err: Option<&str>, username: &str) -> Response {
    page(req, "Sign up", None, html! {
        h1 { "Create an account" }
        @if let Some(e) = err { (notice("error", html! { (e) })) }
        form.authform method="post" action="/special/signup" {
            label { "Username" input type="text" name="username" value=(username) required pattern="[A-Za-z0-9_\\-]{3,32}" autocomplete="username" autofocus; }
            small.muted { "3 to 32 letters, numbers, _ or -" }
            label { "Password" input type="password" name="password" required minlength="8" autocomplete="new-password"; }
            label { "Repeat password" input type="password" name="password2" required minlength="8" autocomplete="new-password"; }
            button type="submit" { "Sign up" }
        }
        p { "Already have an account? " a href="/special/login" { "Log in" } }
    })
}

pub async fn signup_form(State(st): State<AppState>, req: Req) -> HResult {
    if !st.cfg.allow_signup {
        return Err(AppError::Forbidden("Sign-ups are closed.".into()));
    }
    Ok(signup_page(&req, None, ""))
}

#[derive(Deserialize)]
pub struct SignupForm {
    username: String,
    password: String,
    password2: String,
}

pub async fn signup(State(st): State<AppState>, req: Req, Form(f): Form<SignupForm>) -> HResult {
    if !st.cfg.allow_signup {
        return Err(AppError::Forbidden("Sign-ups are closed.".into()));
    }
    let name = f.username.trim().to_string();
    if let Err(e) = auth::validate_username(&name) {
        return Ok(signup_page(&req, Some(e), &name));
    }
    if f.password.chars().count() < 8 {
        return Ok(signup_page(&req, Some("Use a password with at least 8 characters."), &name));
    }
    if f.password != f.password2 {
        return Ok(signup_page(&req, Some("The passwords don't match."), &name));
    }
    let pw = f.password.clone();
    let n2 = name.clone();
    let res = st
        .db
        .run(move |c| {
            if db::user_by_name(c, &n2)?.is_some() {
                return Ok(None);
            }
            let hash = auth::hash_password(&pw)?;
            let id = db::create_user(c, &n2, &hash, false)?;
            let token = auth::random_token();
            let csrf = auth::random_token();
            db::create_session(c, id, &token, &csrf, crate::web::SESSION_TTL)?;
            Ok(Some(token))
        })
        .await?;
    match res {
        None => Ok(signup_page(&req, Some("That username is taken."), &name)),
        Some(token) => {
            let mut r = redirect("/");
            r.headers_mut().append(header::SET_COOKIE, crate::web::session_cookie(&st, &token, crate::web::SESSION_TTL));
            Ok(r)
        }
    }
}

#[derive(Deserialize)]
pub struct CsrfForm {
    csrf: String,
}

pub async fn logout(State(st): State<AppState>, req: Req, Form(f): Form<CsrfForm>) -> HResult {
    if let Some(tok) = req.token.clone() {
        if req.user.is_some() {
            req.check_csrf(&f.csrf)?;
        }
        st.db.run(move |c| db::delete_session(c, &tok)).await?;
    }
    let mut r = redirect("/");
    r.headers_mut().append(header::SET_COOKIE, crate::web::session_cookie(&st, "", 0));
    Ok(r)
}

// ---------------------------------------------------------------- lists

#[derive(Deserialize, Default)]
pub struct RecentQuery {
    status: Option<String>,
}

fn rev_table(revs: &[db::Revision], req: &Req, show_page: bool) -> Markup {
    html! {
        table.list {
            thead { tr { th { "Date" } @if show_page { th { "Page" } } th { "Author" } th { "Summary" } th { "Status" } th {} } }
            tbody {
                @for r in revs {
                    tr {
                        td { (fmt_time(r.created_at)) }
                        @if show_page { td { a href=(title::url(&r.page_title)) { (r.page_title) } } }
                        td { (user_link(&r.author_name)) }
                        td { (r.comment) }
                        td { (status_badge(&r.status)) }
                        td {
                            a href={ (title::url(&r.page_title)) "?diff=" (r.id) } { "diff" }
                            @if req.is_admin() && r.status == "pending" { " · " a href={ "/special/review/" (r.id) } { "review" } }
                        }
                    }
                }
            }
        }
    }
}

pub async fn recent(State(st): State<AppState>, req: Req, Query(q): Query<RecentQuery>) -> HResult {
    let status = q.status.filter(|s| matches!(s.as_str(), "approved" | "pending" | "denied"));
    let s2 = status.clone();
    let revs = st.db.run(move |c| db::recent(c, 200, s2.as_deref())).await?;
    let body = html! {
        h1 { "Recent changes" }
        p.filters {
            a href="/special/recent" { "All" } " · "
            a href="/special/recent?status=approved" { "Approved" } " · "
            a href="/special/recent?status=pending" { "Pending" } " · "
            a href="/special/recent?status=denied" { "Denied" }
        }
        @if revs.is_empty() { p.muted { "No edits yet. Imported pages don't show up here." } } @else { (rev_table(&revs, &req, true)) }
    };
    Ok(page(&req, "Recent changes", None, body))
}

pub async fn contributions(State(st): State<AppState>, req: Req, Path(user): Path<String>) -> HResult {
    let u2 = user.clone();
    let revs = st.db.run(move |c| db::contributions(c, &u2)).await?;
    let body = html! {
        h1 { "Contributions by " (user) }
        @if revs.is_empty() { p.muted { "No edits yet." } } @else { (rev_table(&revs, &req, true)) }
    };
    Ok(page(&req, &format!("Contributions by {}", user), None, body))
}

#[derive(Deserialize, Default)]
pub struct AllPagesQuery {
    prefix: Option<String>,
    from: Option<String>,
}

pub async fn all_pages(State(st): State<AppState>, req: Req, Query(q): Query<AllPagesQuery>) -> HResult {
    let prefix = q.prefix.unwrap_or_default();
    let from = q.from.unwrap_or_default();
    let (p2, f2) = (prefix.clone(), from.clone());
    let mut list = st.db.run(move |c| db::all_pages(c, &p2, &f2, 501)).await?;
    let next = if list.len() > 500 { list.pop() } else { None };
    let body = html! {
        h1 { "All pages" }
        form.inline-form method="get" action="/special/allpages" {
            input type="text" name="prefix" value=(prefix) placeholder="Title prefix, e.g. Template:";
            button type="submit" { "Go" }
        }
        ul.columns { @for t in &list { li { a href=(title::url(t)) { (t) } } } }
        @if let Some(n) = next {
            p { a href={ "/special/allpages?prefix=" (percent_encoding::utf8_percent_encode(&prefix, percent_encoding::NON_ALPHANUMERIC)) "&from=" (percent_encoding::utf8_percent_encode(&n, percent_encoding::NON_ALPHANUMERIC)) } { "Next page (" (n) ") →" } }
        }
    };
    Ok(page(&req, "All pages", None, body))
}

#[derive(Deserialize, Default)]
pub struct FilesQuery {
    offset: Option<i64>,
}

pub async fn files(State(st): State<AppState>, req: Req, Query(q): Query<FilesQuery>) -> HResult {
    let off = q.offset.unwrap_or(0).max(0);
    let list = st.db.run(move |c| db::list_files(c, 121, off)).await?;
    let more = list.len() > 120;
    let body = html! {
        h1 { "Files" }
        ul.gallery {
            @for f in list.iter().take(120) {
                li.gallerybox {
                    div.gallery-thumb {
                        a href=(title::url(&format!("File:{}", f.name))) {
                            @if f.mime.starts_with("image/") { img src={ (title::image_url(&f.name)) "?w=180" } alt=(f.name) loading="lazy"; }
                            @else { span.fileicon { (images::extension(&f.name).to_uppercase()) } }
                        }
                    }
                    div.gallerytext { (f.name) }
                }
            }
        }
        p.pager {
            @if off > 0 { a href={ "/special/files?offset=" ((off - 120).max(0)) } { "← Previous" } " " }
            @if more { a href={ "/special/files?offset=" (off + 120) } { "Next →" } }
        }
    };
    Ok(page(&req, "Files", None, body))
}

pub async fn random(State(st): State<AppState>, req: Req) -> HResult {
    let t = st.db.run(|c| db::random_page(c)).await?;
    Ok(redirect(&title::url(&t.unwrap_or(req.site.main_page))))
}

#[derive(Deserialize, Default)]
pub struct SearchQuery {
    q: Option<String>,
    fulltext: Option<String>,
}

fn snippet(content: &str, q: &str) -> String {
    let lc = content.to_lowercase();
    let lq = q.to_lowercase();
    let pos = lc.find(&lq).unwrap_or(0);
    // lowercase can shift byte offsets for some scripts; fall back to the start.
    let pos = if content.is_char_boundary(pos) { pos } else { 0 };
    let start = content[..pos].char_indices().rev().nth(80).map(|(i, _)| i).unwrap_or(0);
    let rest = &content[start..];
    let end = rest.char_indices().nth(220).map(|(i, _)| i).unwrap_or(rest.len());
    let s = &rest[..end];
    format!("{}{}{}", if start > 0 { "…" } else { "" }, s.replace('\n', " "), if end < rest.len() { "…" } else { "" })
}

pub async fn search(State(st): State<AppState>, req: Req, Query(q): Query<SearchQuery>) -> HResult {
    let query = q.q.unwrap_or_default().trim().to_string();
    if query.is_empty() {
        return Ok(page(&req, "Search", None, html! { h1 { "Search" } form.inline-form action="/special/search" { input type="search" name="q" autofocus; button { "Search" } } }));
    }
    if q.fulltext.is_none() {
        if let Some(t) = title::normalize(&query) {
            let t2 = t.clone();
            if st.db.run(move |c| db::page_exists(c, &t2)).await? {
                return Ok(redirect(&title::url(&t)));
            }
        }
    }
    let q2 = query.clone();
    let results = st.db.run(move |c| db::search(c, &q2, 100)).await?;
    let body = html! {
        h1 { "Search results" }
        form.inline-form action="/special/search" {
            input type="search" name="q" value=(query);
            input type="hidden" name="fulltext" value="1";
            button { "Search" }
        }
        @if let Some(t) = title::normalize(&query) {
            p { "Create the page " a.new href={ (title::url(&t)) "?action=edit" } { (t) } "?" }
        }
        @if results.is_empty() { p.muted { "No results." } }
        ol.search-results {
            @for (t, content) in &results {
                li { a href=(title::url(t)) { (t) } div.snippet { (snippet(content, &query)) } }
            }
        }
    };
    Ok(page(&req, &format!("Search: {}", query), None, body))
}

// ---------------------------------------------------------------- review

pub async fn queue(State(st): State<AppState>, req: Req) -> HResult {
    require_admin(&req)?;
    let (revs, files) = st.db.run(|c| Ok((db::recent(c, 500, Some("pending"))?, db::pending_files(c)?))).await?;
    let body = html! {
        h1 { "Review queue" }
        h2 { "Page edits" }
        @if revs.is_empty() { p.muted { "Nothing waiting." } } @else {
            table.list {
                thead { tr { th { "Submitted" } th { "Page" } th { "Author" } th { "Summary" } th {} } }
                tbody {
                    @for r in &revs {
                        tr {
                            td { (fmt_time(r.created_at)) }
                            td { a href=(title::url(&r.page_title)) { (r.page_title) } }
                            td { (user_link(&r.author_name)) }
                            td { (r.comment) }
                            td { a.button href={ "/special/review/" (r.id) } { "Review" } }
                        }
                    }
                }
            }
        }
        h2 { "Uploads" }
        @if files.is_empty() { p.muted { "Nothing waiting." } } @else {
            table.list {
                thead { tr { th { "Submitted" } th { "File" } th { "Uploader" } th { "Size" } th {} } }
                tbody {
                    @for f in &files {
                        tr {
                            td { (fmt_time(f.created_at)) }
                            td { (f.name) }
                            td { (user_link(&f.uploader)) }
                            td { (human_size(f.size)) }
                            td { a.button href={ "/special/review-file/" (f.id) } { "Review" } }
                        }
                    }
                }
            }
        }
    };
    Ok(page(&req, "Review queue", None, body))
}

pub async fn review_form(State(st): State<AppState>, req: Req, Path(id): Path<i64>) -> HResult {
    require_admin(&req)?;
    let res = st
        .db
        .run(move |c| {
            let Some(rev) = db::revision(c, id)? else { return Ok(None) };
            let (base_id, base) = diff_base(c, &rev)?;
            let cur_id = db::page(c, &rev.page_title)?.and_then(|p| p.current_rev);
            let cur = db::current_content(c, &rev.page_title)?.unwrap_or_default();
            let html = wiki::render_text(c, &rev.page_title, &rev.content).html;
            Ok(Some((rev, base_id, base, cur_id, cur, html)))
        })
        .await?;
    let Some((rev, base_id, base, cur_id, cur, preview)) = res else {
        return Err(AppError::NotFound("No such revision.".into()));
    };
    let stale = rev.status == "pending" && base_id != cur_id && rev.base_rev.is_some();
    let body = html! {
        h1 { "Review edit to " a href=(title::url(&rev.page_title)) { (rev.page_title) } }
        p { "By " (user_link(&rev.author_name)) " at " (fmt_time(rev.created_at)) " " (status_badge(&rev.status)) }
        @if !rev.comment.is_empty() { p { "Summary: " i { (rev.comment) } } }
        @if stale {
            (notice("warn", html! { "The page has changed since this edit was made. Approving it replaces the current version, so check the second diff below." }))
        }
        h2 { "Changes in this edit" }
        (diff_table(&base, &rev.content))
        @if stale {
            h2 { "Current page → this edit" }
            (diff_table(&cur, &rev.content))
        }
        @if rev.status == "pending" {
            form.review method="post" action={ "/special/review/" (rev.id) } {
                input type="hidden" name="csrf" value=(req.csrf);
                label { "Note to the author (optional) " input type="text" name="note" maxlength="500"; }
                div.buttons {
                    button.approve type="submit" name="decision" value="approve" { "Approve" }
                    button.deny type="submit" name="decision" value="deny" { "Deny" }
                }
            }
        } @else {
            (notice("info", html! { "This edit was already " (rev.status) "." @if !rev.review_note.is_empty() { " Note: " (rev.review_note) } }))
        }
        h2 { "Preview" }
        div.preview { div.wiki-content { (raw(&preview)) } }
    };
    Ok(page(&req, "Review edit", None, body))
}

#[derive(Deserialize)]
pub struct ReviewForm {
    csrf: String,
    decision: String,
    #[serde(default)]
    note: String,
}

pub async fn review(State(st): State<AppState>, req: Req, Path(id): Path<i64>, Form(f): Form<ReviewForm>) -> HResult {
    let admin = require_admin(&req)?;
    req.check_csrf(&f.csrf)?;
    let approve = match f.decision.as_str() {
        "approve" => true,
        "deny" => false,
        _ => return Err(AppError::BadRequest("Unknown decision.".into())),
    };
    let note: String = f.note.trim().chars().take(500).collect();
    st.db.run(move |c| db::review_revision(c, id, admin.id, approve, &note)).await?;
    Ok(redirect("/special/queue"))
}

pub async fn review_file_form(State(st): State<AppState>, req: Req, Path(id): Path<i64>) -> HResult {
    require_admin(&req)?;
    let Some(f) = st.db.run(move |c| db::file_by_id(c, id)).await? else {
        return Err(AppError::NotFound("No such upload.".into()));
    };
    let name2 = f.name.clone();
    let existing = st.db.run(move |c| db::file_by_name(c, &name2)).await?;
    let prev_url = format!("/special/pending-file/{}", f.id);
    let body = html! {
        h1 { "Review upload: " (f.name) }
        p { "Uploaded by " (user_link(&f.uploader)) " at " (fmt_time(f.created_at)) " · " (f.mime) " · " (human_size(f.size)) " " (status_badge(&f.status)) }
        @if existing.is_some() {
            (notice("warn", html! { "A file with this name already exists. Approving replaces it. " a href=(title::url(&format!("File:{}", f.name))) { "See the current file" } }))
        }
        div.filepage {
            @if f.mime.starts_with("image/") { a href=(prev_url) { img.file-preview src=(prev_url) alt=(f.name); } }
            @else if f.mime.starts_with("video/") { video.file-preview controls src=(prev_url) {} }
            @else if f.mime.starts_with("audio/") { audio controls src=(prev_url) {} }
            @else { a href=(prev_url) { "Download" } }
        }
        @if !f.description.is_empty() { h2 { "Description" } pre.wrap { (f.description) } }
        @if f.status == "pending" {
            form.review method="post" action={ "/special/review-file/" (f.id) } {
                input type="hidden" name="csrf" value=(req.csrf);
                div.buttons {
                    button.approve type="submit" name="decision" value="approve" { "Approve" }
                    button.deny type="submit" name="decision" value="deny" { "Deny" }
                }
            }
        }
    };
    Ok(page(&req, "Review upload", None, body))
}

pub async fn review_file(State(st): State<AppState>, req: Req, Path(id): Path<i64>, Form(f): Form<ReviewForm>) -> HResult {
    let admin = require_admin(&req)?;
    req.check_csrf(&f.csrf)?;
    let approve = f.decision == "approve";
    let dir = st.db.data_dir.clone();
    st.db
        .run(move |c| {
            let Some(file) = db::file_by_id(c, id)? else { return Ok(()) };
            if file.status != "pending" {
                return Ok(());
            }
            let pending = dir.join("pending").join(id.to_string());
            if approve {
                let dest = dir.join("images").join(images::disk_name(&file.name));
                std::fs::rename(&pending, &dest)?;
            } else {
                let _ = std::fs::remove_file(&pending);
            }
            db::review_file(c, id, admin.id, approve)?;
            if approve {
                let page_title = format!("File:{}", file.name);
                if !db::page_exists(c, &page_title)? && !file.description.trim().is_empty() {
                    db::insert_revision(c, &page_title, file.description.trim(), None, &file.uploader, "File description", true, None, db::now(), None)?;
                }
            }
            Ok(())
        })
        .await?;
    Ok(redirect("/special/queue"))
}

pub async fn pending_file(State(st): State<AppState>, req: Req, Path(id): Path<i64>) -> HResult {
    require_admin(&req)?;
    let Some(f) = st.db.run(move |c| db::file_by_id(c, id)).await? else {
        return Err(AppError::NotFound("No such upload.".into()));
    };
    let path = st.db.pending_dir().join(id.to_string());
    let bytes = tokio::fs::read(&path).await.map_err(|_| AppError::NotFound("File is gone.".into()))?;
    file_response(bytes, &f.mime, "private, no-store")
}

// ---------------------------------------------------------------- users

pub async fn users(State(st): State<AppState>, req: Req) -> HResult {
    require_admin(&req)?;
    let list = st.db.run(|c| db::list_users(c)).await?;
    let me = req.user.as_ref().map(|u| u.id).unwrap_or(0);
    let body = html! {
        h1 { "Users" }
        p.muted { "Admins can approve or deny edits and uploads, and their own edits go live right away." }
        table.list {
            thead { tr { th { "User" } th { "Joined" } th { "Role" } th {} } }
            tbody {
                @for (u, created) in &list {
                    tr {
                        td { (user_link(&u.username)) }
                        td { (fmt_time(*created)) }
                        td { @if u.is_admin { span.status.approved { "admin" } } @else { "user" } }
                        td {
                            @if u.id != me {
                                form.inline method="post" action="/special/users" {
                                    input type="hidden" name="csrf" value=(req.csrf);
                                    input type="hidden" name="username" value=(u.username);
                                    @if u.is_admin {
                                        button.secondary type="submit" name="action" value="demote" { "Remove admin" }
                                    } @else {
                                        button type="submit" name="action" value="promote" { "Make admin" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    };
    Ok(page(&req, "Users", None, body))
}

#[derive(Deserialize)]
pub struct UserAction {
    csrf: String,
    username: String,
    action: String,
}

pub async fn users_post(State(st): State<AppState>, req: Req, Form(f): Form<UserAction>) -> HResult {
    let admin = require_admin(&req)?;
    req.check_csrf(&f.csrf)?;
    if f.username.eq_ignore_ascii_case(&admin.username) {
        return Err(AppError::BadRequest("You can't change your own role here.".into()));
    }
    let promote = match f.action.as_str() {
        "promote" => true,
        "demote" => false,
        _ => return Err(AppError::BadRequest("Unknown action.".into())),
    };
    st.db.run(move |c| db::set_admin(c, &f.username, promote)).await?;
    Ok(redirect("/special/users"))
}

// ---------------------------------------------------------------- uploads & images

#[derive(Deserialize, Default)]
pub struct UploadQuery {
    name: Option<String>,
}

fn upload_page(req: &Req, name: &str, err: Option<&str>) -> Response {
    page(req, "Upload file", None, html! {
        h1 { "Upload a file" }
        @if let Some(e) = err { (notice("error", html! { (e) })) }
        @if !req.is_admin() { (notice("info", html! { "Uploads are reviewed by an admin before they appear on the wiki." })) }
        form.upload method="post" action="/special/upload" enctype="multipart/form-data" {
            input type="hidden" name="csrf" value=(req.csrf);
            label { "File " input type="file" name="file" required; }
            label { "Name on the wiki (optional) " input type="text" name="name" value=(name) placeholder="Defaults to the file's name"; }
            label { "Description (wikitext) " textarea name="description" rows="6" {} }
            p.muted { "Allowed: " (images::ALLOWED_EXT.join(", ")) ". Max 50 MB." }
            button type="submit" { @if req.is_admin() { "Upload" } @else { "Submit for review" } }
        }
    })
}

pub async fn upload_form(req: Req, Query(q): Query<UploadQuery>) -> Response {
    if let Err(r) = require_user(&req, "/special/upload") {
        return r;
    }
    upload_page(&req, q.name.as_deref().unwrap_or(""), None)
}

pub async fn upload(State(st): State<AppState>, req: Req, mut mp: Multipart) -> HResult {
    let user = match require_user(&req, "/special/upload") {
        Ok(u) => u,
        Err(r) => return Ok(r),
    };
    let mut csrf = String::new();
    let mut name = String::new();
    let mut desc = String::new();
    let mut fname = String::new();
    let mut bytes: Option<Vec<u8>> = None;
    while let Some(field) = mp.next_field().await.map_err(|e| AppError::BadRequest(format!("Upload failed: {}", e)))? {
        match field.name().unwrap_or("") {
            "csrf" => csrf = field.text().await.unwrap_or_default(),
            "name" => name = field.text().await.unwrap_or_default(),
            "description" => desc = field.text().await.unwrap_or_default(),
            "file" => {
                fname = field.file_name().unwrap_or("").to_string();
                let b = field.bytes().await.map_err(|e| AppError::BadRequest(format!("Upload failed: {}", e)))?;
                bytes = Some(b.to_vec());
            }
            _ => {}
        }
    }
    req.check_csrf(&csrf)?;
    let raw_name = if name.trim().is_empty() { fname.clone() } else { name.trim().to_string() };
    let Some(norm) = title::normalize(&format!("File:{}", raw_name)) else {
        return Ok(upload_page(&req, &name, Some("That file name isn't valid.")));
    };
    let wiki_name = norm.trim_start_matches("File:").to_string();
    let Some(bytes) = bytes.filter(|b| !b.is_empty()) else {
        return Ok(upload_page(&req, &name, Some("Choose a file to upload.")));
    };
    if !images::allowed(&wiki_name) {
        return Ok(upload_page(&req, &name, Some("That file type isn't allowed.")));
    }
    if bytes.len() > 50 * 1024 * 1024 {
        return Ok(upload_page(&req, &name, Some("That file is larger than 50 MB.")));
    }
    let mime = images::mime_for(&wiki_name);
    let approved = user.is_admin;
    let dir = st.db.data_dir.clone();
    let desc = desc.replace("\r\n", "\n");
    let n2 = wiki_name.clone();
    let size = bytes.len() as i64;
    let sha = {
        use sha1::Digest;
        hex::encode(sha1::Sha1::digest(&bytes))
    };
    st.db
        .run(move |c| {
            if approved {
                std::fs::write(dir.join("images").join(images::disk_name(&n2)), &bytes)?;
                db::insert_file(c, &n2, &mime, size, &sha, Some(user.id), &user.username, &desc, true)?;
                let page_title = format!("File:{}", n2);
                if !db::page_exists(c, &page_title)? && !desc.trim().is_empty() {
                    db::insert_revision(c, &page_title, desc.trim(), Some(user.id), &user.username, "File description", true, None, db::now(), None)?;
                }
            } else {
                let id = db::insert_file(c, &n2, &mime, size, &sha, Some(user.id), &user.username, &desc, false)?;
                std::fs::write(dir.join("pending").join(id.to_string()), &bytes)?;
            }
            Ok(())
        })
        .await?;
    if approved {
        Ok(redirect(&title::url(&format!("File:{}", wiki_name))))
    } else {
        Ok(page(&req, "Upload submitted", None, html! {
            h1 { "Upload submitted" }
            p { "Thanks! " b { (wiki_name) } " will appear on the wiki once an admin approves it." }
            p { a href="/special/upload" { "Upload another file" } }
        }))
    }
}

fn file_response(bytes: Vec<u8>, mime: &str, cache: &'static str) -> HResult {
    let mut r = bytes.into_response();
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_str(mime).unwrap_or(HeaderValue::from_static("application/octet-stream")));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    // Uploaded SVGs and the like must never run script on our origin.
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; img-src data:; sandbox"));
    Ok(r)
}

#[derive(Deserialize, Default)]
pub struct ImageQuery {
    w: Option<u32>,
}

pub async fn image(State(st): State<AppState>, Path(name): Path<String>, Query(q): Query<ImageQuery>) -> HResult {
    let Some(norm) = title::normalize(&format!("File:{}", name)) else {
        return Err(AppError::NotFound("No such file.".into()));
    };
    let wiki_name = norm.trim_start_matches("File:").to_string();
    let n2 = wiki_name.clone();
    let Some(f) = st.db.run(move |c| db::file_by_name(c, &n2)).await? else {
        return Err(AppError::NotFound("No such file.".into()));
    };
    let dir = st.db.data_dir.clone();
    let w = q.w.unwrap_or(0);
    // Snap requested widths to a few sizes so the thumbnail cache stays small.
    let w = match w {
        0 => 0,
        1..=120 => 120,
        121..=180 => 180,
        181..=250 => 250,
        251..=320 => 320,
        321..=480 => 480,
        481..=800 => 800,
        _ => 0,
    };
    let path = tokio::task::spawn_blocking(move || {
        if w > 0 {
            images::thumbnail(&dir, &wiki_name, w).unwrap_or_else(|e| {
                tracing::warn!("thumbnail failed for {}: {}", wiki_name, e);
                dir.join("images").join(images::disk_name(&wiki_name))
            })
        } else {
            dir.join("images").join(images::disk_name(&wiki_name))
        }
    })
    .await?;
    let bytes = tokio::fs::read(&path).await.map_err(|_| AppError::NotFound("File is missing on disk.".into()))?;
    file_response(bytes, &f.mime, "public, max-age=86400")
}

