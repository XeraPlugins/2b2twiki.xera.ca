mod auth;
mod db;
mod handlers;
mod images;
mod import;
mod render;
mod title;
mod web;
mod wiki;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "wiki", version, about = "2b2twiki.xera.ca - a Rust wiki with admin-approved edits")]
struct Cli {
    /// Directory holding wiki.db, images/ and pending uploads.
    #[arg(long, env = "WIKI_DATA", default_value = "./data", global = true)]
    data: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the web server.
    Serve {
        #[arg(long, env = "WIKI_BIND", default_value = "127.0.0.1:8080")]
        bind: String,
        /// Mark the session cookie Secure (set this when served over HTTPS).
        #[arg(long, env = "WIKI_SECURE_COOKIES")]
        secure_cookies: bool,
        /// Turn off self-service sign-ups.
        #[arg(long, env = "WIKI_NO_SIGNUP")]
        no_signup: bool,
    },
    /// Import every page and file from a MediaWiki site (2b2t.miraheze.org by default).
    Import {
        #[arg(long, default_value = "https://2b2t.miraheze.org/w/api.php")]
        api: String,
        /// Skip downloading images and other files.
        #[arg(long)]
        no_images: bool,
        /// Skip fetching the source wiki's rendered HTML (pages are then rendered locally).
        #[arg(long)]
        no_html: bool,
        /// Parallel requests.
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
        /// Pause before each API request, in milliseconds.
        #[arg(long, default_value_t = 100)]
        delay_ms: u64,
        /// Only these namespace ids (comma separated), e.g. 0,6,10,14.
        #[arg(long, value_delimiter = ',')]
        namespaces: Option<Vec<i64>>,
        /// Re-import pages even when the source revision hasn't changed.
        #[arg(long)]
        force: bool,
    },
    /// Manage accounts.
    User {
        #[command(subcommand)]
        cmd: UserCmd,
    },
    /// Set a site setting (sitename, mainpage, license_text, license_url, source_url).
    Set { key: String, value: String },
    /// Drop all cached page HTML so pages are re-rendered.
    ClearCache,
}

#[derive(Subcommand)]
enum UserCmd {
    /// Create an account. Prompts for the password unless --password is given.
    Create {
        name: String,
        #[arg(long)]
        admin: bool,
        #[arg(long)]
        password: Option<String>,
    },
    /// Make a user an admin.
    Promote { name: String },
    /// Remove a user's admin rights.
    Demote { name: String },
    /// Reset a password.
    Passwd {
        name: String,
        #[arg(long)]
        password: Option<String>,
    },
    /// List accounts.
    List,
}

fn read_password(given: Option<String>) -> Result<String> {
    let pw = match given {
        Some(p) => p,
        None => {
            let a = rpassword::prompt_password("Password: ")?;
            let b = rpassword::prompt_password("Repeat password: ")?;
            if a != b {
                bail!("passwords don't match");
            }
            a
        }
    };
    if pw.chars().count() < 8 {
        bail!("use at least 8 characters");
    }
    Ok(pw)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,tower_http=warn".into()),
        )
        .init();
    let cli = Cli::parse();
    let db = db::Db::open(&cli.data).with_context(|| format!("opening data directory {}", cli.data.display()))?;

    match cli.cmd {
        Cmd::Serve { bind, secure_cookies, no_signup } => {
            let st = web::AppState {
                db,
                cfg: Arc::new(web::Config { secure_cookies, allow_signup: !no_signup }),
            };
            let app = web::router(st);
            let listener = tokio::net::TcpListener::bind(&bind).await.with_context(|| format!("binding {}", bind))?;
            tracing::info!("listening on http://{}", bind);
            axum::serve(listener, app.into_make_service())
                .with_graceful_shutdown(async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await?;
        }
        Cmd::Import { api, no_images, no_html, concurrency, delay_ms, namespaces, force } => {
            import::run(
                db,
                import::Options { api, images: !no_images, html: !no_html, concurrency, delay_ms, namespaces, force },
            )
            .await?;
        }
        Cmd::User { cmd } => {
            let c = db.conn()?;
            match cmd {
                UserCmd::Create { name, admin, password } => {
                    auth::validate_username(&name).map_err(anyhow::Error::msg)?;
                    if db::user_by_name(&c, &name)?.is_some() {
                        bail!("user {} already exists", name);
                    }
                    let pw = read_password(password)?;
                    db::create_user(&c, &name, &auth::hash_password(&pw)?, admin)?;
                    println!("Created {}{}", name, if admin { " (admin)" } else { "" });
                }
                UserCmd::Promote { name } => {
                    if !db::set_admin(&c, &name, true)? {
                        bail!("no user named {}", name);
                    }
                    println!("{} is now an admin", name);
                }
                UserCmd::Demote { name } => {
                    if !db::set_admin(&c, &name, false)? {
                        bail!("no user named {}", name);
                    }
                    println!("{} is no longer an admin", name);
                }
                UserCmd::Passwd { name, password } => {
                    let pw = read_password(password)?;
                    if !db::set_password(&c, &name, &auth::hash_password(&pw)?)? {
                        bail!("no user named {}", name);
                    }
                    c.execute("DELETE FROM sessions WHERE user_id=(SELECT id FROM users WHERE username=?1)", [&name])?;
                    println!("Password changed for {}", name);
                }
                UserCmd::List => {
                    for (u, _) in db::list_users(&c)? {
                        println!("{}{}", u.username, if u.is_admin { "  (admin)" } else { "" });
                    }
                    println!("{} users", db::count_users(&c)?);
                }
            }
        }
        Cmd::Set { key, value } => {
            let allowed = ["sitename", "mainpage", "license_text", "license_url", "source_url"];
            if !allowed.contains(&key.as_str()) {
                bail!("unknown setting; use one of {}", allowed.join(", "));
            }
            let value = if key == "mainpage" { title::normalize(&value).unwrap_or(value) } else { value };
            let c = db.conn()?;
            db::set_setting(&c, &key, &value)?;
            println!("{} = {}", key, value);
        }
        Cmd::ClearCache => {
            db.conn()?.execute("UPDATE pages SET html_cache=NULL", [])?;
            println!("Page cache cleared");
        }
    }
    Ok(())
}
