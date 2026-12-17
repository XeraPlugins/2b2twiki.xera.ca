//! SQLite storage. All access goes through a small r2d2 pool and runs on
//! tokio's blocking threads via [`Db::run`].

use anyhow::{Context, Result};
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};

pub type Conn = r2d2::PooledConnection<SqliteConnectionManager>;

#[derive(Clone)]
pub struct Db {
    pool: Pool<SqliteConnectionManager>,
    pub data_dir: PathBuf,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS users (
    id            INTEGER PRIMARY KEY,
    username      TEXT NOT NULL UNIQUE COLLATE NOCASE,
    password_hash TEXT NOT NULL,
    is_admin      INTEGER NOT NULL DEFAULT 0,
    created_at    INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    token      TEXT PRIMARY KEY,
    user_id    INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    csrf       TEXT NOT NULL,
    expires_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS pages (
    title           TEXT PRIMARY KEY,
    current_rev     INTEGER,
    imported_rev    INTEGER,
    imported_html   TEXT,
    html_cache      TEXT
);
CREATE TABLE IF NOT EXISTS revisions (
    id            INTEGER PRIMARY KEY,
    page_title    TEXT NOT NULL,
    content       TEXT NOT NULL,
    author_id     INTEGER REFERENCES users(id),
    author_name   TEXT NOT NULL,
    comment       TEXT NOT NULL DEFAULT '',
    created_at    INTEGER NOT NULL,
    status        TEXT NOT NULL CHECK (status IN ('approved','pending','denied')),
    base_rev      INTEGER,
    reviewer_id   INTEGER REFERENCES users(id),
    reviewed_at   INTEGER,
    review_note   TEXT NOT NULL DEFAULT '',
    source_revid  INTEGER
);
CREATE INDEX IF NOT EXISTS rev_page   ON revisions(page_title, id);
CREATE INDEX IF NOT EXISTS rev_status ON revisions(status, id);
CREATE INDEX IF NOT EXISTS rev_time   ON revisions(created_at);
CREATE TABLE IF NOT EXISTS page_categories (
    page_title TEXT NOT NULL,
    category   TEXT NOT NULL,
    PRIMARY KEY (page_title, category)
);
CREATE INDEX IF NOT EXISTS cat_idx ON page_categories(category);
CREATE TABLE IF NOT EXISTS files (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL,
    mime        TEXT NOT NULL,
    size        INTEGER NOT NULL,
    sha1        TEXT NOT NULL DEFAULT '',
    uploader_id INTEGER REFERENCES users(id),
    uploader    TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    status      TEXT NOT NULL CHECK (status IN ('approved','pending','denied')),
    created_at  INTEGER NOT NULL,
    reviewer_id INTEGER REFERENCES users(id),
    reviewed_at INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS files_live ON files(name) WHERE status = 'approved';
CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#;

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

impl Db {
    pub fn open(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir.join("images"))?;
        std::fs::create_dir_all(data_dir.join("pending"))?;
        let manager = SqliteConnectionManager::file(data_dir.join("wiki.db")).with_init(|c| {
            c.execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=10000;",
            )
        });
        let pool = Pool::builder().max_size(8).build(manager)?;
        pool.get()?.execute_batch(SCHEMA).context("creating schema")?;
        Ok(Self { pool, data_dir: data_dir.to_path_buf() })
    }

    pub fn conn(&self) -> Result<Conn> {
        Ok(self.pool.get()?)
    }

    /// Run blocking database work off the async executor.
    pub async fn run<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Conn) -> Result<T> + Send + 'static,
    {
        let pool = self.pool.clone();
        tokio::task::spawn_blocking(move || {
            let mut c = pool.get()?;
            f(&mut c)
        })
        .await?
    }

    pub fn images_dir(&self) -> PathBuf {
        self.data_dir.join("images")
    }
    pub fn pending_dir(&self) -> PathBuf {
        self.data_dir.join("pending")
    }
}

// ---------------------------------------------------------------- models

#[derive(Clone, Debug)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub is_admin: bool,
}

#[derive(Clone, Debug)]
pub struct Revision {
    pub id: i64,
    pub page_title: String,
    pub content: String,
    pub author_name: String,
    pub comment: String,
    pub created_at: i64,
    pub status: String,
    pub base_rev: Option<i64>,
    pub review_note: String,
}

const REV_COLS: &str =
    "id, page_title, content, author_name, comment, created_at, status, base_rev, review_note";

fn rev_from_row(r: &rusqlite::Row) -> rusqlite::Result<Revision> {
    Ok(Revision {
        id: r.get(0)?,
        page_title: r.get(1)?,
        content: r.get(2)?,
        author_name: r.get(3)?,
        comment: r.get(4)?,
        created_at: r.get(5)?,
        status: r.get(6)?,
        base_rev: r.get(7)?,
        review_note: r.get(8)?,
    })
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct PageRow {
    pub title: String,
    pub current_rev: Option<i64>,
    pub imported_rev: Option<i64>,
    pub imported_html: Option<String>,
    pub html_cache: Option<String>,
}

#[derive(Clone, Debug)]
pub struct FileRow {
    pub id: i64,
    pub name: String,
    pub mime: String,
    pub size: i64,
    pub uploader: String,
    pub description: String,
    pub status: String,
    pub created_at: i64,
}

fn file_from_row(r: &rusqlite::Row) -> rusqlite::Result<FileRow> {
    Ok(FileRow {
        id: r.get(0)?,
        name: r.get(1)?,
        mime: r.get(2)?,
        size: r.get(3)?,
        uploader: r.get(4)?,
        description: r.get(5)?,
        status: r.get(6)?,
        created_at: r.get(7)?,
    })
}
const FILE_COLS: &str = "id, name, mime, size, uploader, description, status, created_at";

// ---------------------------------------------------------------- settings

pub fn get_setting(c: &Connection, key: &str) -> Result<Option<String>> {
    Ok(c.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0))
        .optional()?)
}

pub fn set_setting(c: &Connection, key: &str, value: &str) -> Result<()> {
    c.execute(
        "INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    )?;
    Ok(())
}

// ---------------------------------------------------------------- users

pub fn user_by_name(c: &Connection, name: &str) -> Result<Option<(User, String)>> {
    Ok(c.query_row(
        "SELECT id, username, is_admin, password_hash FROM users WHERE username=?1",
        [name],
        |r| {
            Ok((
                User { id: r.get(0)?, username: r.get(1)?, is_admin: r.get::<_, i64>(2)? != 0 },
                r.get::<_, String>(3)?,
            ))
        },
    )
    .optional()?)
}

pub fn create_user(c: &Connection, name: &str, hash: &str, admin: bool) -> Result<i64> {
    c.execute(
        "INSERT INTO users(username,password_hash,is_admin,created_at) VALUES(?1,?2,?3,?4)",
        params![name, hash, admin as i64, now()],
    )?;
    Ok(c.last_insert_rowid())
}

pub fn set_admin(c: &Connection, name: &str, admin: bool) -> Result<bool> {
    Ok(c.execute("UPDATE users SET is_admin=?1 WHERE username=?2", params![admin as i64, name])? > 0)
}

pub fn set_password(c: &Connection, name: &str, hash: &str) -> Result<bool> {
    Ok(c.execute("UPDATE users SET password_hash=?1 WHERE username=?2", params![hash, name])? > 0)
}

pub fn list_users(c: &Connection) -> Result<Vec<(User, i64)>> {
    let mut st = c.prepare("SELECT id, username, is_admin, created_at FROM users ORDER BY username")?;
    let rows = st
        .query_map([], |r| {
            Ok((
                User { id: r.get(0)?, username: r.get(1)?, is_admin: r.get::<_, i64>(2)? != 0 },
                r.get(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

pub fn count_users(c: &Connection) -> Result<i64> {
    Ok(c.query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0))?)
}

// ---------------------------------------------------------------- sessions

pub fn create_session(c: &Connection, user_id: i64, token: &str, csrf: &str, ttl: i64) -> Result<()> {
    c.execute("DELETE FROM sessions WHERE expires_at < ?1", [now()])?;
    c.execute(
        "INSERT INTO sessions(token,user_id,csrf,expires_at) VALUES(?1,?2,?3,?4)",
        params![token, user_id, csrf, now() + ttl],
    )?;
    Ok(())
}

pub fn session_user(c: &Connection, token: &str) -> Result<Option<(User, String)>> {
    Ok(c.query_row(
        "SELECT u.id, u.username, u.is_admin, s.csrf FROM sessions s JOIN users u ON u.id=s.user_id
         WHERE s.token=?1 AND s.expires_at > ?2",
        params![token, now()],
        |r| {
            Ok((
                User { id: r.get(0)?, username: r.get(1)?, is_admin: r.get::<_, i64>(2)? != 0 },
                r.get(3)?,
            ))
        },
    )
    .optional()?)
}

pub fn delete_session(c: &Connection, token: &str) -> Result<()> {
    c.execute("DELETE FROM sessions WHERE token=?1", [token])?;
    Ok(())
}

// ---------------------------------------------------------------- pages

pub fn page(c: &Connection, title: &str) -> Result<Option<PageRow>> {
    Ok(c.query_row(
        "SELECT title, current_rev, imported_rev, imported_html, html_cache FROM pages WHERE title=?1",
        [title],
        |r| {
            Ok(PageRow {
                title: r.get(0)?,
                current_rev: r.get(1)?,
                imported_rev: r.get(2)?,
                imported_html: r.get(3)?,
                html_cache: r.get(4)?,
            })
        },
    )
    .optional()?)
}

pub fn page_exists(c: &Connection, title: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT 1 FROM pages WHERE title=?1 AND current_rev IS NOT NULL",
        [title],
        |_| Ok(()),
    )
    .optional()?
    .is_some())
}

pub fn current_content(c: &Connection, title: &str) -> Result<Option<String>> {
    Ok(c.query_row(
        "SELECT r.content FROM pages p JOIN revisions r ON r.id=p.current_rev WHERE p.title=?1",
        [title],
        |r| r.get(0),
    )
    .optional()?)
}

pub fn revision(c: &Connection, id: i64) -> Result<Option<Revision>> {
    Ok(c.query_row(&format!("SELECT {REV_COLS} FROM revisions WHERE id=?1"), [id], rev_from_row)
        .optional()?)
}

pub fn history(c: &Connection, title: &str) -> Result<Vec<Revision>> {
    let mut st = c.prepare(&format!(
        "SELECT {REV_COLS} FROM revisions WHERE page_title=?1 ORDER BY id DESC LIMIT 500"
    ))?;
    let v = st.query_map([title], rev_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

pub fn recent(c: &Connection, limit: i64, status: Option<&str>) -> Result<Vec<Revision>> {
    let (sql, has) = match status {
        Some(_) => (
            format!("SELECT {REV_COLS} FROM revisions WHERE status=?1 AND source_revid IS NULL ORDER BY id DESC LIMIT ?2"),
            true,
        ),
        None => (
            format!("SELECT {REV_COLS} FROM revisions WHERE source_revid IS NULL ORDER BY id DESC LIMIT ?1"),
            false,
        ),
    };
    let mut st = c.prepare(&sql)?;
    let v = if has {
        st.query_map(params![status.unwrap(), limit], rev_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        st.query_map(params![limit], rev_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    Ok(v)
}

pub fn contributions(c: &Connection, user: &str) -> Result<Vec<Revision>> {
    let mut st = c.prepare(&format!(
        "SELECT {REV_COLS} FROM revisions WHERE author_name=?1 AND source_revid IS NULL ORDER BY id DESC LIMIT 500"
    ))?;
    let v = st.query_map([user], rev_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

pub fn pending_for_page(c: &Connection, title: &str) -> Result<i64> {
    Ok(c.query_row(
        "SELECT COUNT(*) FROM revisions WHERE page_title=?1 AND status='pending'",
        [title],
        |r| r.get(0),
    )?)
}

pub fn pending_count(c: &Connection) -> Result<i64> {
    let a: i64 = c.query_row("SELECT COUNT(*) FROM revisions WHERE status='pending'", [], |r| r.get(0))?;
    let b: i64 = c.query_row("SELECT COUNT(*) FROM files WHERE status='pending'", [], |r| r.get(0))?;
    Ok(a + b)
}

/// Insert a new revision. Approved revisions become the page's current one.
#[allow(clippy::too_many_arguments)]
pub fn insert_revision(
    c: &Connection,
    title: &str,
    content: &str,
    author_id: Option<i64>,
    author_name: &str,
    comment: &str,
    approved: bool,
    base_rev: Option<i64>,
    created_at: i64,
    source_revid: Option<i64>,
) -> Result<i64> {
    let status = if approved { "approved" } else { "pending" };
    c.execute(
        "INSERT INTO revisions(page_title,content,author_id,author_name,comment,created_at,status,base_rev,source_revid)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![title, content, author_id, author_name, comment, created_at, status, base_rev, source_revid],
    )?;
    let id = c.last_insert_rowid();
    c.execute("INSERT OR IGNORE INTO pages(title) VALUES(?1)", [title])?;
    if approved {
        make_current(c, title, id)?;
    }
    Ok(id)
}

/// Point a page at a revision and invalidate render caches that could depend on it.
pub fn make_current(c: &Connection, title: &str, rev: i64) -> Result<()> {
    let was_new = !page_exists(c, title)?;
    c.execute("UPDATE pages SET current_rev=?1, html_cache=NULL WHERE title=?2", params![rev, title])?;
    // New pages turn red links blue, templates affect every transcluding page.
    if was_new || title.starts_with("Template:") || title.starts_with("MediaWiki:") {
        c.execute("UPDATE pages SET html_cache=NULL", [])?;
    }
    Ok(())
}

pub fn review_revision(c: &mut Connection, id: i64, reviewer: i64, approve: bool, note: &str) -> Result<Option<Revision>> {
    let tx = c.transaction()?;
    let rev = match tx
        .query_row(&format!("SELECT {REV_COLS} FROM revisions WHERE id=?1 AND status='pending'"), [id], rev_from_row)
        .optional()?
    {
        Some(r) => r,
        None => return Ok(None),
    };
    tx.execute(
        "UPDATE revisions SET status=?1, reviewer_id=?2, reviewed_at=?3, review_note=?4 WHERE id=?5",
        params![if approve { "approved" } else { "denied" }, reviewer, now(), note, id],
    )?;
    if approve {
        make_current(&tx, &rev.page_title, id)?;
    }
    tx.commit()?;
    Ok(Some(rev))
}

pub fn set_page_html_cache(c: &Connection, title: &str, html: &str) -> Result<()> {
    c.execute("UPDATE pages SET html_cache=?1 WHERE title=?2", params![html, title])?;
    Ok(())
}

pub fn set_categories(c: &Connection, title: &str, cats: &[String]) -> Result<()> {
    c.execute("DELETE FROM page_categories WHERE page_title=?1", [title])?;
    for cat in cats {
        c.execute(
            "INSERT OR IGNORE INTO page_categories(page_title,category) VALUES(?1,?2)",
            params![title, cat],
        )?;
    }
    Ok(())
}

pub fn categories_of(c: &Connection, title: &str) -> Result<Vec<String>> {
    let mut st = c.prepare("SELECT category FROM page_categories WHERE page_title=?1 ORDER BY category")?;
    let v = st.query_map([title], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(v)
}

pub fn category_members(c: &Connection, cat: &str) -> Result<Vec<String>> {
    let mut st = c.prepare("SELECT page_title FROM page_categories WHERE category=?1 ORDER BY page_title")?;
    let v = st.query_map([cat], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(v)
}

pub fn all_pages(c: &Connection, prefix: &str, from: &str, limit: i64) -> Result<Vec<String>> {
    let mut st = c.prepare(
        "SELECT title FROM pages WHERE current_rev IS NOT NULL AND title LIKE ?1 ESCAPE '\\' AND title >= ?2
         ORDER BY title LIMIT ?3",
    )?;
    let like = format!("{}%", prefix.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
    let v = st
        .query_map(params![like, from, limit], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(v)
}

pub fn random_page(c: &Connection) -> Result<Option<String>> {
    Ok(c.query_row(
        "SELECT p.title FROM pages p JOIN revisions r ON r.id=p.current_rev
         WHERE p.title NOT LIKE '%:%' AND r.content NOT LIKE '#REDIRECT%' ORDER BY RANDOM() LIMIT 1",
        [],
        |r| r.get(0),
    )
    .optional()?)
}

pub fn search(c: &Connection, q: &str, limit: i64) -> Result<Vec<(String, String)>> {
    let like = format!("%{}%", q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
    let mut st = c.prepare(
        "SELECT p.title, r.content, (p.title LIKE ?1 ESCAPE '\\') AS t FROM pages p JOIN revisions r ON r.id=p.current_rev
         WHERE p.title LIKE ?1 ESCAPE '\\' OR r.content LIKE ?1 ESCAPE '\\'
         ORDER BY t DESC, length(p.title) LIMIT ?2",
    )?;
    let v = st
        .query_map(params![like, limit], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

// ---------------------------------------------------------------- files

pub fn file_by_name(c: &Connection, name: &str) -> Result<Option<FileRow>> {
    Ok(c.query_row(
        &format!("SELECT {FILE_COLS} FROM files WHERE name=?1 AND status='approved'"),
        [name],
        file_from_row,
    )
    .optional()?)
}

pub fn file_by_id(c: &Connection, id: i64) -> Result<Option<FileRow>> {
    Ok(c.query_row(&format!("SELECT {FILE_COLS} FROM files WHERE id=?1"), [id], file_from_row)
        .optional()?)
}

pub fn file_exists(c: &Connection, name: &str) -> Result<bool> {
    Ok(c.query_row("SELECT 1 FROM files WHERE name=?1 AND status='approved'", [name], |_| Ok(()))
        .optional()?
        .is_some())
}

pub fn pending_files(c: &Connection) -> Result<Vec<FileRow>> {
    let mut st = c.prepare(&format!("SELECT {FILE_COLS} FROM files WHERE status='pending' ORDER BY id"))?;
    let v = st.query_map([], file_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

pub fn list_files(c: &Connection, limit: i64, offset: i64) -> Result<Vec<FileRow>> {
    let mut st = c.prepare(&format!(
        "SELECT {FILE_COLS} FROM files WHERE status='approved' ORDER BY name LIMIT ?1 OFFSET ?2"
    ))?;
    let v = st.query_map(params![limit, offset], file_from_row)?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

#[allow(clippy::too_many_arguments)]
pub fn insert_file(
    c: &Connection,
    name: &str,
    mime: &str,
    size: i64,
    sha1: &str,
    uploader_id: Option<i64>,
    uploader: &str,
    description: &str,
    approved: bool,
) -> Result<i64> {
    if approved {
        // Replace any previous approved version of this file name.
        c.execute("UPDATE files SET status='denied' WHERE name=?1 AND status='approved'", [name])?;
    }
    c.execute(
        "INSERT INTO files(name,mime,size,sha1,uploader_id,uploader,description,status,created_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![name, mime, size, sha1, uploader_id, uploader, description,
                if approved { "approved" } else { "pending" }, now()],
    )?;
    if approved {
        c.execute("UPDATE pages SET html_cache=NULL", [])?;
    }
    Ok(c.last_insert_rowid())
}

pub fn review_file(c: &mut Connection, id: i64, reviewer: i64, approve: bool) -> Result<Option<FileRow>> {
    let tx = c.transaction()?;
    let f = match tx
        .query_row(&format!("SELECT {FILE_COLS} FROM files WHERE id=?1 AND status='pending'"), [id], file_from_row)
        .optional()?
    {
        Some(f) => f,
        None => return Ok(None),
    };
    if approve {
        tx.execute("UPDATE files SET status='denied' WHERE name=?1 AND status='approved'", [&f.name])?;
    }
    tx.execute(
        "UPDATE files SET status=?1, reviewer_id=?2, reviewed_at=?3 WHERE id=?4",
        params![if approve { "approved" } else { "denied" }, reviewer, now(), id],
    )?;
    if approve {
        tx.execute("UPDATE pages SET html_cache=NULL", [])?;
    }
    tx.commit()?;
    Ok(Some(f))
}
