//! Import every page and file from a MediaWiki site (2b2t.miraheze.org) through
//! its public API. Safe to re-run: unchanged pages and files are skipped, and
//! pages that were edited locally are never overwritten.

use crate::{db, images, title, wiki};
use anyhow::{anyhow, bail, Context, Result};
use futures::StreamExt;
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub struct Options {
    pub api: String,
    pub images: bool,
    pub html: bool,
    pub concurrency: usize,
    pub delay_ms: u64,
    pub namespaces: Option<Vec<i64>>,
    pub force: bool,
}

struct Api {
    client: reqwest::Client,
    url: String,
    delay: Duration,
}

impl Api {
    async fn get(&self, params: &[(&str, String)]) -> Result<Value> {
        let mut q: Vec<(&str, String)> = params.to_vec();
        q.push(("format", "json".into()));
        q.push(("formatversion", "2".into()));
        q.push(("maxlag", "5".into()));
        let mut wait = Duration::from_secs(2);
        for attempt in 0..8 {
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            let res = self.client.get(&self.url).query(&q).send().await;
            match res {
                Ok(r) if r.status().is_success() => {
                    let v: Value = r.json().await.context("decoding API response")?;
                    if let Some(e) = v.get("error") {
                        let code = e.get("code").and_then(Value::as_str).unwrap_or("");
                        if code == "maxlag" || code == "ratelimited" {
                            tokio::time::sleep(wait).await;
                            wait = (wait * 2).min(Duration::from_secs(60));
                            continue;
                        }
                        bail!("API error: {}", e);
                    }
                    return Ok(v);
                }
                Ok(r) => {
                    let st = r.status();
                    if st.as_u16() == 429 || st.is_server_error() {
                        tracing::warn!("HTTP {} (attempt {}), backing off {:?}", st, attempt + 1, wait);
                        tokio::time::sleep(wait).await;
                        wait = (wait * 2).min(Duration::from_secs(60));
                        continue;
                    }
                    bail!("HTTP {} from {}", st, self.url);
                }
                Err(e) => {
                    tracing::warn!("request failed (attempt {}): {}", attempt + 1, e);
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(Duration::from_secs(60));
                }
            }
        }
        Err(anyhow!("giving up after repeated failures"))
    }
}

fn parse_ts(s: &str) -> i64 {
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .map(|t| t.unix_timestamp())
        .unwrap_or_else(|_| db::now())
}

fn store_title(t: &str) -> String {
    title::normalize(t).unwrap_or_else(|| t.to_string())
}

pub async fn run(db: db::Db, o: Options) -> Result<()> {
    let client = reqwest::Client::builder()
        .user_agent(concat!(
            "2b2twiki.xera.ca-importer/",
            env!("CARGO_PKG_VERSION"),
            " (https://2b2twiki.xera.ca; one-time content mirror)"
        ))
        .timeout(Duration::from_secs(120))
        .build()?;
    let api = Arc::new(Api { client: client.clone(), url: o.api.clone(), delay: Duration::from_millis(o.delay_ms) });

    // ---------------------------------------------------------------- site info
    let si = api
        .get(&[("action", "query".into()), ("meta", "siteinfo".into()), ("siprop", "general|namespaces|rightsinfo".into())])
        .await
        .context("fetching siteinfo (is --api correct?)")?;
    let general = &si["query"]["general"];
    let sitename = general["sitename"].as_str().unwrap_or("2b2t Wiki").to_string();
    let server = general["server"].as_str().unwrap_or("").to_string();
    let origin = if server.starts_with("//") { format!("https:{}", server) } else { server.clone() };
    let mainpage = general["mainpage"].as_str().unwrap_or("Main Page").to_string();
    let rights_text = si["query"]["rightsinfo"]["text"].as_str().unwrap_or("").to_string();
    let rights_url = si["query"]["rightsinfo"]["url"].as_str().unwrap_or("").to_string();
    let base = general["base"].as_str().unwrap_or("").to_string();
    {
        let (sn, mp, rt, ru, b, or) = (sitename.clone(), mainpage.clone(), rights_text, rights_url, base, origin.clone());
        db.run(move |c| {
            db::set_setting(c, "sitename", &sn)?;
            db::set_setting(c, "mainpage", &store_title(&mp))?;
            db::set_setting(c, "license_text", &rt)?;
            db::set_setting(c, "license_url", &ru)?;
            db::set_setting(c, "source_url", &b)?;
            db::set_setting(c, "source_origin", &or)?;
            Ok(())
        })
        .await?;
    }
    let mut namespaces: Vec<(i64, String)> = Vec::new();
    if let Some(ns) = si["query"]["namespaces"].as_object() {
        for (_, v) in ns {
            let id = v["id"].as_i64().unwrap_or(-1);
            if id >= 0 {
                namespaces.push((id, v["name"].as_str().unwrap_or("").to_string()));
            }
        }
    }
    namespaces.sort();
    if let Some(only) = &o.namespaces {
        namespaces.retain(|(id, _)| only.contains(id));
    }
    println!("Importing from {} ({}) - {} namespaces", sitename, o.api, namespaces.len());

    // ---------------------------------------------------------------- pages
    let mut html_todo: Vec<String> = Vec::new();
    let (mut n_new, mut n_same, mut n_local) = (0usize, 0usize, 0usize);
    for (ns, ns_name) in &namespaces {
        let mut cont: Vec<(String, String)> = Vec::new();
        let mut count = 0usize;
        loop {
            let mut params: Vec<(&str, String)> = vec![
                ("action", "query".into()),
                ("generator", "allpages".into()),
                ("gapnamespace", ns.to_string()),
                ("gaplimit", "50".into()),
                ("prop", "revisions".into()),
                ("rvprop", "ids|timestamp|user|comment|content".into()),
                ("rvslots", "main".into()),
            ];
            for (k, v) in &cont {
                params.push((k.as_str(), v.clone()));
            }
            let v = api.get(&params).await?;
            let mut batch = Vec::new();
            if let Some(pages) = v["query"]["pages"].as_array() {
                for p in pages {
                    let t = p["title"].as_str().unwrap_or("").to_string();
                    let Some(r) = p["revisions"].get(0) else { continue };
                    let content = r["slots"]["main"]["content"].as_str();
                    let Some(content) = content else { continue };
                    batch.push((
                        store_title(&t),
                        content.to_string(),
                        r["revid"].as_i64().unwrap_or(0),
                        parse_ts(r["timestamp"].as_str().unwrap_or("")),
                        r["user"].as_str().unwrap_or("Imported").to_string(),
                        r["comment"].as_str().unwrap_or("").to_string(),
                    ));
                }
            }
            count += batch.len();
            let force = o.force;
            let res = db
                .run(move |c| {
                    let tx = c.transaction()?;
                    let mut out = Vec::new();
                    for (t, content, revid, ts, user, comment) in batch {
                        let existing = db::page(&tx, &t)?;
                        if let Some(p) = &existing {
                            if let Some(cur) = p.current_rev {
                                let src: Option<i64> = tx.query_row(
                                    "SELECT source_revid FROM revisions WHERE id=?1",
                                    [cur],
                                    |r| r.get(0),
                                )?;
                                match src {
                                    Some(s) if s == revid && !force => {
                                        out.push((t, 0, p.imported_html.is_none()));
                                        continue;
                                    }
                                    None => {
                                        out.push((t, 2, false));
                                        continue;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        let comment = if comment.is_empty() { "Imported".to_string() } else { comment };
                        let id = db::insert_revision(&tx, &t, &content, None, &user, &comment, true, None, ts, Some(revid))?;
                        tx.execute(
                            "UPDATE pages SET imported_rev=?1, imported_html=NULL WHERE title=?2",
                            rusqlite::params![id, t],
                        )?;
                        out.push((t, 1, true));
                    }
                    tx.commit()?;
                    Ok(out)
                })
                .await?;
            for (t, kind, needs_html) in res {
                match kind {
                    0 => n_same += 1,
                    1 => n_new += 1,
                    _ => {
                        n_local += 1;
                        tracing::info!("kept local edits of {}", t);
                    }
                }
                if needs_html {
                    html_todo.push(t);
                }
            }
            match v.get("continue").and_then(Value::as_object) {
                Some(c) => {
                    cont = c.iter().map(|(k, v)| (k.clone(), v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))).collect();
                }
                None => break,
            }
        }
        println!("  namespace {:>4} {:<18} {} pages", ns, if ns_name.is_empty() { "(main)" } else { ns_name }, count);
    }
    println!("Pages: {} imported/updated, {} unchanged, {} kept local edits", n_new, n_same, n_local);

    // ---------------------------------------------------------------- rendered HTML
    if o.html {
        let todo: Vec<String> = {
            let titles = html_todo;
            db.run(move |c| {
                let mut v = Vec::new();
                for t in titles {
                    let is_code = t.ends_with(".css") || t.ends_with(".js") || t.ends_with(".json")
                        || t.starts_with("MediaWiki:") || t.starts_with("Module:");
                    if is_code {
                        continue;
                    }
                    let content = db::current_content(c, &t)?.unwrap_or_default();
                    if content.trim_start().to_ascii_uppercase().starts_with("#REDIRECT") {
                        continue;
                    }
                    v.push(t);
                }
                Ok(v)
            })
            .await?
        };
        let total = todo.len();
        println!("Fetching rendered HTML for {} pages ...", total);
        let done = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicUsize::new(0));
        futures::stream::iter(todo)
            .map(|t| {
                let api = api.clone();
                let db = db.clone();
                let origin = origin.clone();
                let done = done.clone();
                let failed = failed.clone();
                async move {
                    let r = api
                        .get(&[
                            ("action", "parse".into()),
                            ("page", t.clone()),
                            ("prop", "text|categories".into()),
                            ("disableeditsection", "1".into()),
                            ("disablelimitreport", "1".into()),
                        ])
                        .await;
                    match r {
                        Ok(v) => {
                            let html = v["parse"]["text"].as_str().unwrap_or("").to_string();
                            let cats: Vec<String> = v["parse"]["categories"]
                                .as_array()
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|c| c["category"].as_str())
                                        .map(|c| c.replace('_', " "))
                                        .collect()
                                })
                                .unwrap_or_default();
                            let html = wiki::rewrite_imported(&html, &origin);
                            let t2 = t.clone();
                            let res = db
                                .run(move |c| {
                                    c.execute(
                                        "UPDATE pages SET imported_html=?1 WHERE title=?2 AND imported_rev=current_rev",
                                        rusqlite::params![html, t2],
                                    )?;
                                    db::set_categories(c, &t2, &cats)?;
                                    Ok(())
                                })
                                .await;
                            if let Err(e) = res {
                                failed.fetch_add(1, Ordering::Relaxed);
                                tracing::warn!("storing HTML for {}: {}", t, e);
                            }
                        }
                        Err(e) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                            tracing::warn!("parse {} failed: {}", t, e);
                        }
                    }
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if n % 100 == 0 || n == total {
                        println!("  {}/{} pages rendered", n, total);
                    }
                }
            })
            .buffer_unordered(o.concurrency.max(1))
            .collect::<Vec<_>>()
            .await;
        let f = failed.load(Ordering::Relaxed);
        if f > 0 {
            println!("  {} pages failed; they will be rendered locally. Re-run import to retry.", f);
        }
    }

    // ---------------------------------------------------------------- files
    if o.images {
        let mut cont: Vec<(String, String)> = Vec::new();
        let mut list: Vec<(String, String, i64, String, String, String)> = Vec::new();
        loop {
            let mut params: Vec<(&str, String)> = vec![
                ("action", "query".into()),
                ("list", "allimages".into()),
                ("ailimit", "500".into()),
                ("aiprop", "url|size|mime|sha1|user|comment".into()),
            ];
            for (k, v) in &cont {
                params.push((k.as_str(), v.clone()));
            }
            let v = api.get(&params).await?;
            if let Some(a) = v["query"]["allimages"].as_array() {
                for f in a {
                    let name = f["name"].as_str().unwrap_or("").replace('_', " ");
                    let name = title::normalize(&format!("File:{}", name))
                        .and_then(|t| t.strip_prefix("File:").map(String::from))
                        .unwrap_or(name);
                    list.push((
                        name,
                        f["url"].as_str().unwrap_or("").to_string(),
                        f["size"].as_i64().unwrap_or(0),
                        f["mime"].as_str().unwrap_or("application/octet-stream").to_string(),
                        f["sha1"].as_str().unwrap_or("").to_string(),
                        f["user"].as_str().unwrap_or("Imported").to_string(),
                    ));
                }
            }
            match v.get("continue").and_then(Value::as_object) {
                Some(c) => {
                    cont = c.iter().map(|(k, v)| (k.clone(), v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))).collect();
                }
                None => break,
            }
        }
        let total = list.len();
        println!("Downloading {} files ...", total);
        let done = Arc::new(AtomicUsize::new(0));
        let skipped = Arc::new(AtomicUsize::new(0));
        let failed = Arc::new(AtomicUsize::new(0));
        let images_dir = db.images_dir();
        futures::stream::iter(list)
            .map(|(name, url, size, mime, sha1, user)| {
                let client = client.clone();
                let db = db.clone();
                let images_dir = images_dir.clone();
                let (done, skipped, failed) = (done.clone(), skipped.clone(), failed.clone());
                let url = if url.starts_with("//") { format!("https:{}", url) } else { url };
                let delay = o.delay_ms;
                async move {
                    let path = images_dir.join(images::disk_name(&name));
                    let n2 = name.clone();
                    let s2 = sha1.clone();
                    let known = db
                        .run(move |c| {
                            Ok(c.query_row(
                                "SELECT 1 FROM files WHERE name=?1 AND status='approved' AND sha1=?2",
                                rusqlite::params![n2, s2],
                                |_| Ok(()),
                            )
                            .is_ok())
                        })
                        .await
                        .unwrap_or(false);
                    let on_disk = std::fs::metadata(&path).map(|m| m.len() as i64 == size).unwrap_or(false);
                    if known && on_disk {
                        skipped.fetch_add(1, Ordering::Relaxed);
                    } else {
                        if delay > 0 {
                            tokio::time::sleep(Duration::from_millis(delay)).await;
                        }
                        match download(&client, &url, &path).await {
                            Ok(got_sha1) => {
                                if !sha1.is_empty() && got_sha1 != sha1 {
                                    tracing::warn!("sha1 mismatch for {} (expected {}, got {})", name, sha1, got_sha1);
                                }
                                let res = db
                                    .run(move |c| {
                                        db::insert_file(c, &name, &mime, size, &got_sha1, None, &user, "", true)?;
                                        Ok(())
                                    })
                                    .await;
                                if let Err(e) = res {
                                    failed.fetch_add(1, Ordering::Relaxed);
                                    tracing::warn!("recording file: {}", e);
                                }
                            }
                            Err(e) => {
                                failed.fetch_add(1, Ordering::Relaxed);
                                tracing::warn!("download {} failed: {}", url, e);
                            }
                        }
                    }
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    if n % 100 == 0 || n == total {
                        println!("  {}/{} files", n, total);
                    }
                }
            })
            .buffer_unordered(o.concurrency.max(1))
            .collect::<Vec<_>>()
            .await;
        println!(
            "Files: {} downloaded, {} unchanged, {} failed",
            total - skipped.load(Ordering::Relaxed) - failed.load(Ordering::Relaxed),
            skipped.load(Ordering::Relaxed),
            failed.load(Ordering::Relaxed)
        );
    }

    db.run(|c| {
        c.execute("UPDATE pages SET html_cache=NULL", [])?;
        Ok(())
    })
    .await?;
    println!("Import finished.");
    Ok(())
}

async fn download(client: &reqwest::Client, url: &str, path: &std::path::Path) -> Result<String> {
    let mut wait = Duration::from_secs(2);
    let mut last_err = anyhow!("no attempts");
    for _ in 0..5 {
        match try_download(client, url, path).await {
            Ok(h) => return Ok(h),
            Err(e) => {
                last_err = e;
                tokio::time::sleep(wait).await;
                wait *= 2;
            }
        }
    }
    Err(last_err)
}

async fn try_download(client: &reqwest::Client, url: &str, path: &std::path::Path) -> Result<String> {
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        bail!("HTTP {}", resp.status());
    }
    let tmp = path.with_file_name(format!(
        ".{}.part",
        path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
    ));
    let mut f = tokio::fs::File::create(&tmp).await?;
    let mut hasher = Sha1::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        hasher.update(&chunk);
        f.write_all(&chunk).await?;
    }
    f.flush().await?;
    drop(f);
    tokio::fs::rename(&tmp, path).await?;
    Ok(hex::encode(hasher.finalize()))
}
