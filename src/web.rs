//! HTTP plumbing: shared state, the per-request context extractor, layout,
//! errors and the router.

use crate::{db, handlers};
use axum::{
    extract::{DefaultBodyLimit, FromRequestParts},
    http::{header, request::Parts, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Router,
};
use maud::{html, Markup, PreEscaped, DOCTYPE};
use std::sync::Arc;

pub const SESSION_TTL: i64 = 60 * 60 * 24 * 30;

pub struct Config {
    pub secure_cookies: bool,
    pub allow_signup: bool,
}

#[derive(Clone)]
pub struct AppState {
    pub db: db::Db,
    pub cfg: Arc<Config>,
}

#[derive(Clone, Default)]
pub struct Site {
    pub name: String,
    pub main_page: String,
    pub license_text: String,
    pub license_url: String,
    pub source_url: String,
}

/// Everything a handler needs to know about the visitor.
pub struct Req {
    pub user: Option<db::User>,
    pub csrf: String,
    pub token: Option<String>,
    pub pending: i64,
    pub site: Site,
}

impl Req {
    pub fn is_admin(&self) -> bool {
        self.user.as_ref().map(|u| u.is_admin).unwrap_or(false)
    }
    pub fn check_csrf(&self, token: &str) -> Result<(), AppError> {
        if self.user.is_none() || token.is_empty() || token != self.csrf {
            return Err(AppError::Forbidden("Your session expired. Go back, reload the page and try again.".into()));
        }
        Ok(())
    }
}

pub fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get_all(header::COOKIE).iter().find_map(|v| {
        v.to_str().ok()?.split(';').find_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == name).then(|| v.to_string())
        })
    })
}

impl FromRequestParts<AppState> for Req {
    type Rejection = AppError;
    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let token = cookie(&parts.headers, "sid").filter(|t| t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit()));
        let tk = token.clone();
        let (user, site, pending) = st
            .db
            .run(move |c| {
                let user = match &tk {
                    Some(t) => db::session_user(c, t)?,
                    None => None,
                };
                let g = |k: &str| db::get_setting(c, k).map(|v| v.unwrap_or_default());
                let mut site = Site {
                    name: g("sitename")?,
                    main_page: g("mainpage")?,
                    license_text: g("license_text")?,
                    license_url: g("license_url")?,
                    source_url: g("source_url")?,
                };
                if site.name.is_empty() {
                    site.name = "2b2t Wiki".into();
                }
                if site.main_page.is_empty() {
                    site.main_page = "Main Page".into();
                }
                let pending = match &user {
                    Some((u, _)) if u.is_admin => db::pending_count(c)?,
                    _ => 0,
                };
                Ok((user, site, pending))
            })
            .await?;
        let (user, csrf) = match user {
            Some((u, c)) => (Some(u), c),
            None => (None, String::new()),
        };
        Ok(Req { user, csrf, token, pending, site })
    }
}

// ---------------------------------------------------------------- errors

pub enum AppError {
    Internal(anyhow::Error),
    NotFound(String),
    Forbidden(String),
    BadRequest(String),
}

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(e: E) -> Self {
        AppError::Internal(e.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (code, msg) = match self {
            AppError::Internal(e) => {
                tracing::error!("internal error: {:#}", e);
                (StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong on our side.".to_string())
            }
            AppError::NotFound(m) => (StatusCode::NOT_FOUND, m),
            AppError::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            AppError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
        };
        let body = html! {
            (DOCTYPE)
            html lang="en" { head { meta charset="utf-8"; title { "Error" } link rel="stylesheet" href="/static/style.css"; }
            body.error-page { main.content { h1 { (code.as_u16()) " " (code.canonical_reason().unwrap_or("")) } p { (msg) } p { a href="/" { "Back to the main page" } } } } }
        };
        (code, Html(body.into_string())).into_response()
    }
}

pub type HResult = Result<Response, AppError>;

// ---------------------------------------------------------------- layout

pub fn fmt_time(ts: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(ts)
        .ok()
        .and_then(|t| t.format(&time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]")).ok())
        .map(|s| format!("{} UTC", s))
        .unwrap_or_default()
}

pub struct Tabs<'a> {
    pub title: &'a str,
    pub active: &'a str,
}

pub fn page(req: &Req, doc_title: &str, tabs: Option<Tabs>, body: Markup) -> Response {
    let site = &req.site;
    let full_title = if doc_title.is_empty() { site.name.clone() } else { format!("{} - {}", doc_title, site.name) };
    let m = html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="color-scheme" content="dark";
                title { (full_title) }
                link rel="stylesheet" href="/static/site.css";
                link rel="stylesheet" href="/static/style.css";
            }
            body {
                header.topbar {
                    a.brand href="/" { span.logo { "2b2t" } " " span.brand-rest { "Wiki" } }
                    form.search action="/special/search" method="get" {
                        input type="search" name="q" placeholder={ "Search " (site.name) } aria-label="Search";
                    }
                    nav.user {
                        @if let Some(u) = &req.user {
                            @if u.is_admin {
                                a.queue href="/special/queue" { "Review queue" @if req.pending > 0 { " " span.badge { (req.pending) } } }
                                a href="/special/users" { "Users" }
                            }
                            a href=(format!("/special/contributions/{}", crate::title::encode_path(&u.username))) { (u.username) }
                            form.inline action="/special/logout" method="post" {
                                input type="hidden" name="csrf" value=(req.csrf);
                                button.linkbtn type="submit" { "Log out" }
                            }
                        } @else {
                            a href="/special/login" { "Log in" }
                            a href="/special/signup" { "Sign up" }
                        }
                    }
                }
                div.layout {
                    aside.sidebar {
                        ul {
                            li { a href=(crate::title::url(&site.main_page)) { "Main page" } }
                            li { a href="/special/recent" { "Recent changes" } }
                            li { a href="/special/random" { "Random page" } }
                            li { a href="/special/allpages" { "All pages" } }
                            li { a href="/special/files" { "Files" } }
                            li { a href="/special/upload" { "Upload file" } }
                        }
                    }
                    main.content {
                        @if let Some(t) = &tabs {
                            nav.tabs {
                                a class=(if t.active == "read" { "active" } else { "" }) href=(crate::title::url(t.title)) { "Read" }
                                a class=(if t.active == "edit" { "active" } else { "" }) href={ (crate::title::url(t.title)) "?action=edit" } { "Edit" }
                                a class=(if t.active == "history" { "active" } else { "" }) href={ (crate::title::url(t.title)) "?action=history" } { "History" }
                            }
                        }
                        (body)
                    }
                }
                footer.footer {
                    @if !site.license_text.is_empty() {
                        p { "Content is available under "
                            @if !site.license_url.is_empty() { a rel="license" href=(site.license_url) { (site.license_text) } } @else { (site.license_text) }
                            " unless otherwise noted." }
                    }
                    @if !site.source_url.is_empty() {
                        p { "Originally imported from " a href=(site.source_url) { (site.source_url) } "." }
                    }
                    p.muted { "2b2twiki.xera.ca" }
                }
            }
        }
    };
    Html(m.into_string()).into_response()
}

pub fn notice(kind: &str, content: Markup) -> Markup {
    html! { div class={ "notice " (kind) } { (content) } }
}

pub fn raw(s: &str) -> PreEscaped<String> {
    PreEscaped(s.to_string())
}

pub fn session_cookie(st: &AppState, token: &str, max_age: i64) -> HeaderValue {
    let secure = if st.cfg.secure_cookies { "; Secure" } else { "" };
    HeaderValue::from_str(&format!("sid={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}{}", token, max_age, secure)).unwrap()
}

// ---------------------------------------------------------------- router

pub fn router(st: AppState) -> Router {
    Router::new()
        .route("/", get(handlers::root))
        .route("/wiki", get(handlers::root))
        .route("/wiki/", get(handlers::root))
        .route("/wiki/{*title}", get(handlers::wiki_get).post(handlers::wiki_post))
        .route("/special/login", get(handlers::login_form).post(handlers::login))
        .route("/special/signup", get(handlers::signup_form).post(handlers::signup))
        .route("/special/logout", post(handlers::logout))
        .route("/special/recent", get(handlers::recent))
        .route("/special/allpages", get(handlers::all_pages))
        .route("/special/files", get(handlers::files))
        .route("/special/random", get(handlers::random))
        .route("/special/search", get(handlers::search))
        .route("/special/contributions/{user}", get(handlers::contributions))
        .route("/special/queue", get(handlers::queue))
        .route("/special/review/{id}", get(handlers::review_form).post(handlers::review))
        .route("/special/review-file/{id}", get(handlers::review_file_form).post(handlers::review_file))
        .route("/special/pending-file/{id}", get(handlers::pending_file))
        .route("/special/users", get(handlers::users).post(handlers::users_post))
        .route(
            "/special/upload",
            get(handlers::upload_form).post(handlers::upload).layer(DefaultBodyLimit::max(64 * 1024 * 1024)),
        )
        .route("/images/{*name}", get(handlers::image))
        .route("/static/style.css", get(handlers::style_css))
        .route("/static/site.css", get(handlers::site_css))
        .route("/robots.txt", get(handlers::robots))
        .fallback(handlers::not_found)
        .layer(DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(tower_http::compression::CompressionLayer::new())
        .layer(axum::middleware::from_fn(security_headers))
        .with_state(st)
}

async fn security_headers(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.entry(header::X_CONTENT_TYPE_OPTIONS).or_insert(HeaderValue::from_static("nosniff"));
    h.entry(header::REFERRER_POLICY).or_insert(HeaderValue::from_static("strict-origin-when-cross-origin"));
    h.entry(header::X_FRAME_OPTIONS).or_insert(HeaderValue::from_static("SAMEORIGIN"));
    h.entry(header::CONTENT_SECURITY_POLICY).or_insert(HeaderValue::from_static(
        "default-src 'self'; img-src 'self' data:; media-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'none'; object-src 'none'; frame-ancestors 'self'; form-action 'self'; base-uri 'self'",
    ));
    res
}
