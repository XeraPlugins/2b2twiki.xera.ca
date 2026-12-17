# 2b2twiki.xera.ca

A self-hosted wiki written in Rust that replaces [2b2t.miraheze.org](https://2b2t.miraheze.org). Every page and image is imported from the old wiki. Anyone can sign up and propose edits, but an edit only goes live after an admin approves it.

- **One binary**: Axum web server with SQLite (bundled) and images stored on disk, no other services needed.
- **Edits need approval**: user edits and uploads wait in a review queue, where admins see a diff and a rendered preview, then approve or deny them. Admins' own edits go live immediately.
- **Full import**: the `import` command copies every namespace, every page's latest revision, the old wiki's rendered HTML, categories and all files through the MediaWiki API. You can re-run it any time: unchanged pages and files are skipped, and pages edited locally are never overwritten.
- **Wikitext renderer**: templates with parameters, parser functions (`#if`, `#ifeq`, `#switch`, `#expr`, `#ifexist`, `#tag` and others), links, files and thumbnails, galleries, tables, lists, headings with a table of contents, `<ref>`, `<nowiki>`, `<pre>`, `<syntaxhighlight>`. Output is sanitized, so edits can't inject scripts.
- **Dark theme** by default, with on-demand image thumbnails, search, recent changes, history and diffs, categories, random page, and user management.

## How imported pages are shown

The old wiki uses Lua modules (`{{#invoke:...}}`), which this renderer doesn't run. So the importer also saves Miraheze's own rendered HTML for each page, with image and link URLs rewritten to this site. That HTML is shown until someone edits the page here. After the first local edit, the page is rendered by the built-in renderer. Templates that need Lua will show a "Lua module not supported" note and should be rewritten as normal wikitext templates.

## Quick start

```sh
cargo build --release
./target/release/wiki import                      # pull everything from 2b2t.miraheze.org into ./data
./target/release/wiki user create YourName --admin
./target/release/wiki serve --bind 127.0.0.1:8080 --secure-cookies
```

Put it behind your reverse proxy (Caddy or nginx) for HTTPS. `--secure-cookies` should be on whenever the site is served over HTTPS.

### Import options

```
wiki import [--api https://2b2t.miraheze.org/w/api.php] [--concurrency 4] [--delay-ms 100]
            [--no-images] [--no-html] [--namespaces 0,6,10,14] [--force]
```

The import is polite to Miraheze by default (4 parallel requests, a 100 ms pause before each, and it backs off on `maxlag` and 429). Only the latest revision of each page is imported. Old revisions stay on Miraheze.

### Managing users

- `wiki user create NAME [--admin]` creates an account and prompts for the password.
- `wiki user promote NAME` and `wiki user demote NAME` grant and remove admin.
- `wiki user passwd NAME` resets a password and signs that user out everywhere.
- `wiki user list` lists accounts.

Admins can also promote or demote users from **Users** in the top bar.

### Other commands

- `wiki set sitename "2b2t Wiki"` changes a site setting. The settings are `sitename`, `mainpage`, `license_text`, `license_url` and `source_url`.
- `wiki clear-cache` re-renders every page on next view.
- `wiki serve --no-signup` closes self-service sign-ups.

Every command takes `--data DIR` (or `WIKI_DATA`), which defaults to `./data`. The data folder holds `wiki.db`, `images/`, `thumbs/` and `pending/`. To back up the site, copy that folder.

## Deploying

A systemd unit is in [`deploy/wiki.service`](deploy/wiki.service). For the reverse proxy there's an nginx config in [`deploy/nginx.conf`](deploy/nginx.conf), with Let's Encrypt certs, a rate limit on login and an image cache, plus a Caddy example in [`deploy/Caddyfile`](deploy/Caddyfile). There is also a [`Dockerfile`](Dockerfile):

```sh
docker build -t 2b2twiki .
docker run -v $PWD/data:/data 2b2twiki wiki import
docker run -v $PWD/data:/data -p 8080:8080 2b2twiki
```

## Licence

Code: MIT. Imported wiki content keeps the licence of the source wiki, which the importer reads from its site info and shows in the footer.
