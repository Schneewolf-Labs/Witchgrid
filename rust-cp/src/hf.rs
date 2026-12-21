//! HuggingFace discovery and pulls, following v0.9.7 `cp/cp.hml`
//! (`hf_get`, `handle_hf_search`, `handle_hf_files`, `valid_hf_repo`,
//! `valid_pull_alias`, `valid_hf_file`, `hf_host_ok`, `raster_ext_ok`,
//! `readme_first_image`, `resolve_card_image`, `card_summary`,
//! `handle_hf_card`, `valid_hf_author`, `handle_hf_discover`,
//! `default_alias_for_hf`, `handle_pull_hf`).
//!
//! HF is reached by executing `curl` from `PATH` with the release argv
//! (`-sSL --max-time 30 -w "\n%{http_code}" <url>`), without a shell and
//! without any auth header or token: v0.9.7 sends none. As observed on the
//! release binary, only curl's stdout is captured (stderr is not part of
//! the output). The body is everything before the last newline, the status
//! is the trimmed text after it (0 when it is not a number).
//!
//! Safety difference: v0.9.7 buffers curl's output without a limit. Rust
//! stops reading at [`MAX_CURL_OUTPUT`], kills curl and reports a curl
//! failure.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::Arc;

use rusqlite::types::Value as Sql;

use crate::App;
use crate::db::iso_now;
use crate::hjson::{self, HValue};
use crate::hrt;
use crate::http::{Reply, Req};
use crate::hval::{HResult, Internal, bind};
use crate::registry::lookup_agent;
use crate::rpc;
use crate::settings::setting_get;

pub const HF_API_BASE: &str = "https://huggingface.co/api";

/// Upper bound on curl's captured stdout (the release has none).
pub const MAX_CURL_OUTPUT: usize = 64 * 1024 * 1024;

pub const ALIAS_ERROR: &str = "invalid alias: single segment of [A-Za-z0-9._-], no '..'";

/// `hf_get`'s result: `{status_code, body}`.
#[derive(Debug, PartialEq, Eq)]
pub struct CurlReply {
    pub status: i64,
    pub body: String,
}

/// The argv `hf_get` passes to `exec_argv` (after `curl`).
pub fn curl_args(url: &str) -> [&str; 6] {
    ["-sSL", "--max-time", "30", "-w", "\n%{http_code}", url]
}

/// Split curl's output at its last newline: body before, status after.
pub fn parse_curl_output(out: &str) -> CurlReply {
    match out.rfind('\n') {
        None => CurlReply {
            status: 0,
            body: out.to_owned(),
        },
        Some(nl) => {
            let code = hrt::trim(&out[nl + 1..]);
            CurlReply {
                status: parse_status(code),
                body: out[..nl].to_owned(),
            }
        }
    }
}

/// `i32(code_str)` with the release's `catch → 0`.
fn parse_status(code: &str) -> i64 {
    crate::hval::to_i64(&serde_json::Value::String(code.to_owned()))
        .ok()
        .filter(|c| i32::try_from(*c).is_ok())
        .unwrap_or(0)
}

/// Run curl and capture at most [`MAX_CURL_OUTPUT`] bytes of stdout.
fn run_curl(url: &str, search_path: Option<&str>) -> Result<(i32, String), String> {
    let mut command = Command::new("curl");
    if let Some(path) = search_path {
        command.env("PATH", path);
    }
    let spawned = command
        .args(curl_args(url))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            // The release's `exec_argv` forks and the child exits 127 when
            // the exec fails (missing, not executable, bad interpreter, a
            // directory), with no output: the route reports `curl exit
            // 127: ` (rust-cp difference 20, matched). The cause goes to
            // the log only.
            eprintln!("[hf] could not run curl: {e}");
            return Ok((127, String::new()));
        }
    };
    let mut out = Vec::new();
    let mut too_big = false;
    if let Some(stdout) = child.stdout.take() {
        let limit = u64::try_from(MAX_CURL_OUTPUT).unwrap_or(u64::MAX) + 1;
        if let Err(e) = stdout.take(limit).read_to_end(&mut out) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("could not read curl output: {e}"));
        }
        too_big = out.len() > MAX_CURL_OUTPUT;
    }
    if too_big {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!(
            "curl output exceeds {} MiB",
            MAX_CURL_OUTPUT / (1024 * 1024)
        ));
    }
    let status = child
        .wait()
        .map_err(|e| format!("could not wait for curl: {e}"))?;
    // A signal-terminated curl has no exit code; report it as -1.
    let code = status.code().unwrap_or(-1);
    Ok((code, String::from_utf8_lossy(&out).into_owned()))
}

/// `hf_get(url)`: an `Err` is the release's thrown text.
pub async fn hf_get(app: &App, url: &str) -> Result<CurlReply, String> {
    let url = url.to_owned();
    let search_path = app.config.curl_search_path.clone();
    let (code, out) = tokio::task::spawn_blocking(move || run_curl(&url, search_path.as_deref()))
        .await
        .map_err(|e| format!("curl task failed: {e}"))??;
    if code != 0 {
        return Err(format!("curl exit {code}: {out}"));
    }
    Ok(parse_curl_output(&out))
}

/// `@stdlib/http.url_encode`: unreserved `A-Za-z0-9-_.~` kept, every other
/// UTF-8 byte as `%XX` (upper case), space included.
pub fn url_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn repo_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.')
}

/// `valid_hf_repo` for a string: `org/name`, one slash, no dot-only parts.
pub fn valid_hf_repo_text(repo: &str) -> bool {
    let n = hrt::len(repo);
    if n == 0 || n > 120 || repo.starts_with('-') {
        return false;
    }
    if !repo.chars().all(repo_char) || repo.matches('/').count() != 1 {
        return false;
    }
    let Some((org, name)) = repo.split_once('/') else {
        return false;
    };
    !(org.is_empty() || name.is_empty() || matches!(org, "." | "..") || matches!(name, "." | ".."))
}

/// `valid_pull_alias` for a string: one safe filename segment.
pub fn valid_pull_alias_text(alias: &str) -> bool {
    let n = hrt::len(alias);
    n > 0
        && n <= 128
        && !alias.contains('/')
        && !alias.contains("..")
        && !alias.starts_with('-')
        && alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// `valid_hf_file` for a string: a repo-relative path, no `..`.
pub fn valid_hf_file_text(file: &str) -> bool {
    let n = hrt::len(file);
    n > 0
        && n <= 256
        && !file.starts_with('-')
        && !file.contains("..")
        && file.chars().all(repo_char)
}

/// `valid_hf_author` for a string.
pub fn valid_hf_author_text(author: &str) -> bool {
    let n = hrt::len(author);
    n > 0
        && n <= 60
        && author
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub fn valid_pull_alias(alias: Option<&HValue>) -> HResult<bool> {
    hrt::validate_text(alias, valid_pull_alias_text).map_err(Internal)
}

fn valid_hf_repo(repo: Option<&HValue>) -> HResult<bool> {
    hrt::validate_text(repo, valid_hf_repo_text).map_err(Internal)
}

/// `hf_host_ok`: `https://` on `huggingface.co` or a subdomain of it.
///
/// Rust difference 35 (review r31 #9): the release ends the authority only
/// at `/` (then the host at `:`), so `https://evil.com#.huggingface.co/a.png`,
/// `https://huggingface.co:pw@evil.com/a.png` and
/// `https://evil.com\.huggingface.co/a.png` passed although a browser loads
/// them from `evil.com`. Here the authority ends at the first `/`, `?` or
/// `#`, and one holding `@` (userinfo) or `\` (which browsers read as `/`)
/// is refused.
pub fn hf_host_ok(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.contains(['@', '\\']) {
        return false;
    }
    let host = authority.split(':').next().unwrap_or(authority);
    host == "huggingface.co" || (host.len() > 15 && host.ends_with(".huggingface.co"))
}

/// `raster_ext_ok`: png, jpg, jpeg, webp or gif before any query string.
pub fn raster_ext_ok(url: &str) -> bool {
    let lower = hrt::to_lower(url);
    let path = lower.split('?').next().unwrap_or(&lower);
    [".png", ".jpg", ".jpeg", ".webp", ".gif"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

/// `readme_first_image`: the first markdown `![](url)` or HTML
/// `<img src="…">`, whichever starts earlier.
pub fn readme_first_image(readme: &str) -> String {
    let mut md = String::new();
    let a = hrt::find(readme, "![");
    if a >= 0 {
        let r = hrt::rest(readme, a);
        let op = hrt::find(&r, "](");
        if op >= 0 {
            let after = hrt::rest(&r, op + 2);
            let cp = hrt::find(&after, ")");
            let sp = hrt::find(&after, " ");
            let mut e = cp;
            if sp >= 0 && (cp < 0 || sp < cp) {
                e = sp;
            }
            if e > 0 {
                md = hrt::trim(&hrt::substr(&after, 0, e)).to_owned();
            }
        }
    }
    let mut html = String::new();
    let b = hrt::find(readme, "<img");
    if b >= 0 {
        let r = hrt::rest(readme, b);
        let s = hrt::find(&r, "src=");
        if s >= 0 {
            let after = hrt::rest(&r, s + 4);
            let q = hrt::substr(&after, 0, 1);
            if q == "\"" || q == "'" {
                let inner = hrt::rest(&after, 1);
                let eq = hrt::find(&inner, &q);
                if eq > 0 {
                    html = hrt::trim(&hrt::substr(&inner, 0, eq)).to_owned();
                }
            }
        }
    }
    if !md.is_empty() && !html.is_empty() {
        return if a <= b { md } else { html };
    }
    if !md.is_empty() { md } else { html }
}

/// `resolve_card_image`: relative paths resolve into the repo; only HF
/// hosts and raster extensions survive.
pub fn resolve_card_image(raw: &str, repo: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let url = if raw.starts_with("http") {
        raw.to_owned()
    } else {
        let rel = raw.strip_prefix('/').unwrap_or(raw);
        format!("https://huggingface.co/{repo}/resolve/main/{rel}")
    };
    if hf_host_ok(&url) && raster_ext_ok(&url) {
        url
    } else {
        String::new()
    }
}

/// `card_summary`: the first prose line of at least 40 characters after
/// any front matter, tags stripped, capped at 280 characters.
pub fn card_summary(readme: &str) -> String {
    let mut body = readme.to_owned();
    if let Some(after) = readme.strip_prefix("---") {
        let end = hrt::find(after, "\n---");
        if end >= 0 {
            body = hrt::rest(after, end + 4);
        }
    }
    let mut pick = "";
    for line in body.split('\n') {
        let t = hrt::trim(line);
        if hrt::len(t) < 40 {
            continue;
        }
        if t.starts_with(['#', '!', '[', '<', '|', '-', '`', '>', '*']) {
            continue;
        }
        pick = t;
        break;
    }
    let mut out = String::new();
    let mut depth = 0u64;
    for c in pick.chars() {
        if c == '<' {
            depth += 1;
        } else if c == '>' {
            depth = depth.saturating_sub(1);
        } else if depth == 0 {
            out.push(c);
        }
    }
    let out = hrt::trim(&out).to_owned();
    if hrt::len(&out) > 280 {
        return format!("{}...", hrt::substr(&out, 0, 277));
    }
    out
}

/// `default_alias_for_hf`: basename minus `.gguf` and any
/// `-00001-of-…` shard suffix, lower-cased.
pub fn default_alias_for_hf(file: &str) -> String {
    let mut base = file.rsplit('/').next().unwrap_or(file);
    if let Some(stripped) = base.strip_suffix(".gguf") {
        base = stripped;
    }
    let shard = hrt::find(base, "-00001-of-");
    let base = if shard > 0 {
        hrt::substr(base, 0, shard)
    } else {
        base.to_owned()
    };
    hrt::to_lower(&base)
}

pub fn error(status: u16, text: &str) -> Reply {
    Reply::json(
        status,
        HValue::Obj(vec![("error".into(), HValue::Str(text.to_owned()))]).stringify(),
    )
}

fn unreachable(e: &str) -> Reply {
    error(502, &format!("HF unreachable: {e}"))
}

fn upstream_error(label: &str, reply: &CurlReply, with_body: bool) -> Reply {
    let mut fields = vec![(
        "error".to_owned(),
        HValue::Str(format!("{label} {}", reply.status)),
    )];
    if with_body {
        fields.push(("body".into(), HValue::Str(reply.body.clone())));
    }
    Reply::json(502, HValue::Obj(fields).stringify())
}

fn parse_payload(req: &Req) -> HResult<HValue> {
    hjson::parse_str(&req.body).map_err(Internal)
}

fn or_int(value: Option<&HValue>, default: i64) -> HValue {
    value.cloned().unwrap_or(HValue::Int(default))
}

fn or_null(value: Option<&HValue>) -> HValue {
    value.cloned().unwrap_or(HValue::Null)
}

/// Slim a search listing: `{id, downloads, likes, updated}` per entry.
pub fn shape_search(raw: &HValue) -> Result<HValue, String> {
    let mut slim = Vec::new();
    for m in hrt::for_in(raw)? {
        slim.push(HValue::Obj(vec![
            ("id".into(), or_null(m.opt("id")?)),
            ("downloads".into(), or_int(m.opt("downloads")?, 0)),
            ("likes".into(), or_int(m.opt("likes")?, 0)),
            ("updated".into(), or_null(m.opt("lastModified")?)),
        ]));
    }
    Ok(HValue::Arr(slim))
}

/// `POST /api/hf/search {q}`.
pub async fn search(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let payload = parse_payload(req)?;
    let q = hrt::opt(&payload, "q").map_err(Internal)?;
    let q = match q {
        None => return Ok(error(400, "q required")),
        Some(HValue::Str(text)) if text.is_empty() => return Ok(error(400, "q required")),
        Some(HValue::Str(text)) => text.clone(),
        Some(other) => return Err(Internal(hrt::method_error("url_encode", other))),
    };
    let url = format!(
        "{HF_API_BASE}/models?search={}&filter=gguf&limit=20",
        url_encode(&q)
    );
    let reply = match hf_get(app, &url).await {
        Ok(reply) => reply,
        Err(e) => return Ok(unreachable(&e)),
    };
    if reply.status != 200 {
        return Ok(upstream_error("HF search", &reply, true));
    }
    Ok(
        match hjson::parse_str(&reply.body).and_then(|raw| shape_search(&raw)) {
            Ok(slim) => Reply::json(200, slim.stringify()),
            Err(e) => unreachable(&e),
        },
    )
}

/// `.gguf` files of a tree listing: `{path, size, sharded}`.
pub fn shape_files(raw: &HValue) -> Result<HValue, String> {
    let mut ggufs = Vec::new();
    for e in hrt::for_in(raw)? {
        if e.opt("type")? != Some(&HValue::Str("file".into())) {
            continue;
        }
        let Some(path) = e.opt("path")? else {
            continue;
        };
        let HValue::Str(path_text) = path else {
            return Err(hrt::method_error("ends_with", path));
        };
        if !path_text.ends_with(".gguf") {
            continue;
        }
        ggufs.push(HValue::Obj(vec![
            ("path".into(), path.clone()),
            ("size".into(), or_int(e.opt("size")?, 0)),
            ("sharded".into(), HValue::Bool(path_text.contains("-of-"))),
        ]));
    }
    Ok(HValue::Arr(ggufs))
}

/// `POST /api/hf/files {repo}`.
pub async fn files(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let payload = parse_payload(req)?;
    let repo = hrt::opt(&payload, "repo").map_err(Internal)?;
    if repo.is_none() || repo == Some(&HValue::Str(String::new())) {
        return Ok(error(400, "repo required"));
    }
    if !valid_hf_repo(repo)? {
        return Ok(error(400, "invalid repo (expected org/name)"));
    }
    let repo = repo.and_then(HValue::as_str).unwrap_or_default();
    let url = format!("{HF_API_BASE}/models/{repo}/tree/main?recursive=true");
    let reply = match hf_get(app, &url).await {
        Ok(reply) => reply,
        Err(e) => return Ok(unreachable(&e)),
    };
    if reply.status != 200 {
        return Ok(upstream_error("HF tree", &reply, true));
    }
    Ok(
        match hjson::parse_str(&reply.body).and_then(|raw| shape_files(&raw)) {
            Ok(ggufs) => Reply::json(200, ggufs.stringify()),
            Err(e) => unreachable(&e),
        },
    )
}

/// The card's `(license, display tags)` from the repo metadata. This runs
/// before the README fetch, as in the release, so metadata that throws
/// here (a non-object, non-iterable tags) answers 500 without fetching it.
pub fn card_tags(meta: &HValue) -> Result<(String, Vec<HValue>), String> {
    let tags = hrt::opt(meta, "tags")?
        .cloned()
        .unwrap_or(HValue::Arr(Vec::new()));
    let mut license = String::new();
    let mut disp_tags = Vec::new();
    for t in hrt::for_in(&tags)? {
        let ts = t.concat_text();
        if let Some(rest) = ts.strip_prefix("license:") {
            license = rest.to_owned();
        } else if disp_tags.len() < 8 {
            disp_tags.push(HValue::Str(ts));
        }
    }
    Ok((license, disp_tags))
}

/// Build the card from the repo metadata (`{}` when unavailable) and the
/// README (when it answered 200). An `Err` is a release throw (500).
pub fn build_card(repo: &str, meta: &HValue, readme: Option<&str>) -> Result<HValue, String> {
    let (license, disp_tags) = card_tags(meta)?;
    let (image, summary) = match readme {
        Some(body) => (
            resolve_card_image(&readme_first_image(body), repo),
            card_summary(body),
        ),
        None => (String::new(), String::new()),
    };
    Ok(HValue::Obj(vec![
        ("id".into(), HValue::Str(repo.to_owned())),
        ("downloads".into(), or_int(hrt::opt(meta, "downloads")?, 0)),
        ("likes".into(), or_int(hrt::opt(meta, "likes")?, 0)),
        (
            "pipeline_tag".into(),
            or_null(hrt::opt(meta, "pipeline_tag")?),
        ),
        ("license".into(), HValue::Str(license)),
        ("tags".into(), HValue::Arr(disp_tags)),
        ("summary".into(), HValue::Str(summary)),
        ("image".into(), HValue::Str(image)),
    ]))
}

/// `POST /api/hf/card {repo}`: served from `hf_card_cache` when fetched
/// within 14 days, else scraped and cached.
pub async fn card(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let payload = parse_payload(req)?;
    let repo = hrt::opt(&payload, "repo").map_err(Internal)?;
    if !valid_hf_repo(repo)? {
        return Ok(error(400, "invalid repo"));
    }
    let repo = repo.and_then(HValue::as_str).unwrap_or_default().to_owned();
    let cached: Option<Sql> = app
        .db()
        .query_row(
            "select card_json from hf_card_cache where repo = ? \
             and fetched_at > datetime('now', '-14 days')",
            [&repo],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    if let Some(cell) = cached {
        let text = crate::hval::concat(&crate::hval::from_sql(cell));
        return Ok(Reply::json(200, text).header("content-type", "application/json"));
    }
    let mut meta = HValue::Obj(Vec::new());
    if let Ok(reply) = hf_get(app, &format!("{HF_API_BASE}/models/{repo}")).await
        && reply.status == 200
        && let Ok(parsed) = hjson::parse_str(&reply.body)
    {
        meta = parsed;
    }
    card_tags(&meta).map_err(Internal)?;
    let readme = match hf_get(
        app,
        &format!("https://huggingface.co/{repo}/raw/main/README.md"),
    )
    .await
    {
        Ok(reply) if reply.status == 200 => Some(reply.body),
        _ => None,
    };
    let card = build_card(&repo, &meta, readme.as_deref())
        .map_err(Internal)?
        .stringify();
    let db = app.db();
    db.execute(
        "insert into hf_card_cache (repo, card_json, fetched_at) values (?, ?, ?) \
         on conflict(repo) do update set card_json=excluded.card_json, fetched_at=excluded.fetched_at",
        (&repo, &card, iso_now(&db)?),
    )?;
    Ok(Reply::json(200, card).header("content-type", "application/json"))
}

/// The discover URL for a request's `sort` (allowlisted) and author.
pub fn discover_url(sort_in: &HValue, author: Option<&str>) -> String {
    let sort = match sort_in.as_str() {
        Some("newest") => "createdAt",
        Some("likes") => "likes",
        Some("downloads") => "downloads",
        _ => "trendingScore",
    };
    let mut url = format!("{HF_API_BASE}/models?filter=gguf&sort={sort}&direction=-1&limit=24");
    if let Some(author) = author {
        url.push_str("&author=");
        url.push_str(author);
    }
    url
}

/// The trusted-author set from the comma-separated setting.
pub fn trusted_set(csv: &str) -> Vec<String> {
    csv.split(',')
        .map(|a| hrt::to_lower(hrt::trim(a)))
        .filter(|a| !a.is_empty())
        .collect()
}

/// Shape a discover listing, marking trusted authors.
pub fn shape_discover(raw: &HValue, trusted: &[String]) -> Result<HValue, String> {
    let mut out = Vec::new();
    for m in hrt::for_in(raw)? {
        let id = or_null(m.opt("id")?);
        let id = match id {
            HValue::Null => HValue::Str(String::new()),
            other => other,
        };
        let HValue::Str(id_text) = &id else {
            return Err(hrt::method_error("find", &id));
        };
        let sl = hrt::find(id_text, "/");
        let author = if sl > 0 {
            hrt::substr(id_text, 0, sl)
        } else {
            String::new()
        };
        let is_trusted = trusted.contains(&hrt::to_lower(&author));
        out.push(HValue::Obj(vec![
            ("id".into(), id.clone()),
            ("author".into(), HValue::Str(author)),
            ("downloads".into(), or_int(m.opt("downloads")?, 0)),
            ("likes".into(), or_int(m.opt("likes")?, 0)),
            ("updated".into(), or_null(m.opt("lastModified")?)),
            ("trusted".into(), HValue::Bool(is_trusted)),
        ]));
    }
    Ok(HValue::Arr(out))
}

/// `POST /api/hf/discover {sort?, author?}`.
pub async fn discover(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let payload = parse_payload(req)?;
    let sort_in = hrt::opt(&payload, "sort")
        .map_err(Internal)?
        .cloned()
        .unwrap_or(HValue::Str("trending".into()));
    let author = hrt::opt(&payload, "author").map_err(Internal)?;
    let author = match author {
        None => None,
        Some(HValue::Str(text)) if text.is_empty() => None,
        Some(value) => {
            if !hrt::validate_text(Some(value), valid_hf_author_text).map_err(Internal)? {
                return Ok(error(400, "invalid author"));
            }
            value.as_str()
        }
    };
    let url = discover_url(&sort_in, author);
    let trusted = trusted_set(&setting_get(&app.db(), "hf_trusted_authors", "")?);
    let reply = match hf_get(app, &url).await {
        Ok(reply) => reply,
        Err(e) => return Ok(unreachable(&e)),
    };
    if reply.status != 200 {
        return Ok(upstream_error("HF discover", &reply, false));
    }
    Ok(
        match hjson::parse_str(&reply.body).and_then(|raw| shape_discover(&raw, &trusted)) {
            Ok(out) => Reply::json(200, out.stringify()),
            Err(e) => unreachable(&e),
        },
    )
}

/// Tag a 2xx `/models/pull` reply with the request's fields, or pass the
/// status and body through; a reply that cannot be tagged is the release's
/// caught throw (`502 target agent unreachable`).
pub fn tag_pull_reply(response: crate::client::Response, tags: Vec<(&str, HValue)>) -> Reply {
    if !rpc::is_2xx(&response) {
        return Reply::json(response.status, response.body);
    }
    let tagged = hjson::parse_str(&response.body).and_then(|mut body| {
        for (key, value) in tags {
            body.set(key, value)?;
        }
        Ok(body)
    });
    match tagged {
        Ok(body) => Reply::json(response.status, body.stringify()),
        Err(e) => target_unreachable(&e),
    }
}

pub fn target_unreachable(e: &str) -> Reply {
    error(502, &format!("target agent unreachable: {e}"))
}

pub fn no_target_agent(target: &HValue) -> Reply {
    error(
        404,
        &format!("no agent for target_node: {}", target.concat_text()),
    )
}

pub fn agent_for(app: &App, node: &HValue) -> HResult<Option<String>> {
    lookup_agent(&app.db(), &bind(&node.to_serde())?)
}

/// `POST /models/pull_hf {repo, file, target_node, alias?}`.
pub async fn pull_hf(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let payload = parse_payload(req)?;
    let field = |key: &str| hrt::opt(&payload, key).map_err(Internal);
    let (repo, file, target_node) = (field("repo")?, field("file")?, field("target_node")?);
    let (Some(repo), Some(file), Some(target_node)) = (repo, file, target_node) else {
        return Ok(error(400, "repo + file + target_node required"));
    };
    if !valid_hf_repo(Some(repo))? {
        return Ok(error(400, "invalid repo (expected org/name)"));
    }
    if !hrt::validate_text(Some(file), valid_hf_file_text).map_err(Internal)? {
        return Ok(error(400, "invalid file path"));
    }
    let file_text = file.as_str().unwrap_or_default();
    let alias = match field("alias")? {
        None => HValue::Str(default_alias_for_hf(file_text)),
        Some(HValue::Str(text)) if text.is_empty() => HValue::Str(default_alias_for_hf(file_text)),
        Some(other) => other.clone(),
    };
    if !valid_pull_alias(Some(&alias))? {
        return Ok(error(400, ALIAS_ERROR));
    }
    let Some(target_url) = agent_for(app, target_node)? else {
        return Ok(no_target_agent(target_node));
    };
    let source = HValue::Obj(vec![
        ("kind".into(), HValue::Str("huggingface".into())),
        ("repo".into(), repo.clone()),
        ("file".into(), file.clone()),
    ]);
    let pull_body = HValue::Obj(vec![
        ("alias".into(), alias.clone()),
        ("source".into(), source.clone()),
    ]);
    Ok(
        match rpc::post_json(app, &format!("{target_url}/models/pull"), &pull_body).await {
            Ok(response) => tag_pull_reply(
                response,
                vec![
                    ("target_node", target_node.clone()),
                    ("alias", alias),
                    ("source", source),
                ],
            ),
            Err(e) => target_unreachable(&e),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_encoding_matches_the_release() {
        assert_eq!(
            url_encode("a b+c&d/é~*!'()_.-%"),
            "a%20b%2Bc%26d%2F%C3%A9~%2A%21%27%28%29_.-%25"
        );
        assert_eq!(
            discover_url(&HValue::Str("newest".into()), Some("TheBloke")),
            "https://huggingface.co/api/models?filter=gguf&sort=createdAt&direction=-1&limit=24&author=TheBloke"
        );
        assert_eq!(
            discover_url(&HValue::Int(5), None),
            "https://huggingface.co/api/models?filter=gguf&sort=trendingScore&direction=-1&limit=24"
        );
        assert_eq!(
            curl_args("u"),
            ["-sSL", "--max-time", "30", "-w", "\n%{http_code}", "u"]
        );
    }

    #[test]
    fn curl_output_split_at_the_last_newline() {
        let p = |s: &str| parse_curl_output(s);
        assert_eq!(
            p("[1]\n200"),
            CurlReply {
                status: 200,
                body: "[1]".into()
            }
        );
        assert_eq!(p("a\nb\n404").body, "a\nb");
        assert_eq!(p("[]").status, 0);
        assert_eq!(p("[]\nabc").status, 0);
        assert_eq!(
            p("[]\n 200 \n"),
            CurlReply {
                status: 0,
                body: "[]\n 200 ".into()
            }
        );
        assert_eq!(p("x\n 503\r").status, 503);
    }

    #[test]
    fn validators() {
        for good in ["org/name", "o/.n", "A-b_c.d/x.y"] {
            assert!(valid_hf_repo_text(good), "{good}");
        }
        for bad in [
            "", "org", "-o/n", "o/..", "o/n/x", "o/n?x", "./n", "/n", "o/", "o/n é",
        ] {
            assert!(!valid_hf_repo_text(bad), "{bad}");
        }
        assert!(!valid_hf_repo_text(&format!("o/{}", "n".repeat(119))));
        for good in ["qwen-7b", "a.b_c", "X"] {
            assert!(valid_pull_alias_text(good), "{good}");
        }
        for bad in ["", "a/b", "a..b", "-a", "a b", "é"] {
            assert!(!valid_pull_alias_text(bad), "{bad}");
        }
        assert!(!valid_pull_alias_text(&"a".repeat(129)));
        assert!(valid_hf_file_text("dir/Q4_K_M.gguf"));
        assert!(
            !valid_hf_file_text("..gguf")
                && !valid_hf_file_text("-x")
                && !valid_hf_file_text("a b")
        );
        assert!(valid_hf_author_text("TheBloke") && !valid_hf_author_text("a b"));
        assert!(!valid_hf_author_text(&"a".repeat(61)));
        assert!(valid_pull_alias(Some(&HValue::Int(5))).is_err());
        assert!(!valid_pull_alias(Some(&HValue::Arr(vec![]))).unwrap());
    }

    #[test]
    fn default_aliases() {
        assert_eq!(default_alias_for_hf("A/B_C-00001-of-00003.gguf"), "b_c");
        assert_eq!(default_alias_for_hf("Q.GGUF"), "q.gguf");
        assert_eq!(default_alias_for_hf("x/.gguf"), "");
        assert_eq!(default_alias_for_hf("-00001-of-2.gguf"), "-00001-of-2");
    }

    #[test]
    fn card_images_and_summaries() {
        let readme = "---\nlicense: mit\n---\n# T\n![logo](https://huggingface.co/o/n/resolve/main/x.PNG?raw=1 \"t\")\n<img src='https://evil.com/a.png'>\n  This <b>model</b> is a fine-tuned quantization with plenty of text to pass forty chars.  \n";
        assert_eq!(
            resolve_card_image(&readme_first_image(readme), "o/n"),
            "https://huggingface.co/o/n/resolve/main/x.PNG?raw=1"
        );
        assert_eq!(
            card_summary(readme),
            "This model is a fine-tuned quantization with plenty of text to pass forty chars."
        );
        let rel = "<img src=\"/assets/pic.jpg\" alt=x>\n![a](rel/b.svg)";
        assert_eq!(
            resolve_card_image(&readme_first_image(rel), "o/m"),
            "https://huggingface.co/o/m/resolve/main/assets/pic.jpg"
        );
        assert_eq!(
            readme_first_image(
                "<img src=\"https://huggingface.co.evil.com/a.png\"> ![x](https://huggingface.co/a.gif)"
            ),
            "https://huggingface.co.evil.com/a.png"
        );
        assert_eq!(
            readme_first_image("<img src=x.png> ![x]( https://h/q.jpeg )"),
            ""
        );
        assert!(hf_host_ok("https://cdn-lfs.huggingface.co:443/a/b.webp"));
        assert!(!hf_host_ok("http://huggingface.co/a.png"));
        assert!(!hf_host_ok("https://.huggingface.co/a.png"));
        assert!(!hf_host_ok("https://huggingface.com/a.png"));
        // Review r31 #9: the authority ends at `/`, `?` or `#`; `@` and `\`
        // are refused.
        for url in [
            "https://evil.com?.huggingface.co/a.png",
            "https://evil.com#.huggingface.co/a.png",
            "https://evil.com?x=.huggingface.co",
            "https://evil.com#huggingface.co",
            "https://huggingface.co@evil.com/a.png",
            "https://huggingface.co:pw@evil.com/a.png",
            "https://x.huggingface.co@evil.com/a.png",
            "https://evil.com@huggingface.co/a.png",
            "https://user:pw@cdn-lfs.huggingface.co/a.png",
            "https://evil.com\\.huggingface.co/a.png",
            "https://huggingface.co\\@evil.com/a.png",
            "https://evil.com\\@huggingface.co/a.png",
        ] {
            assert!(!hf_host_ok(url), "{url}");
            assert_eq!(resolve_card_image(url, "o/n"), "", "{url}");
        }
        for url in [
            "https://huggingface.co/o/n/resolve/main/x.png",
            "https://huggingface.co?raw=1",
            "https://huggingface.co#frag",
            "https://huggingface.co:443/a.png",
            "https://cdn-lfs.huggingface.co/a/b.webp?x=@y#z",
            "https://cas-bridge.xethub.huggingface.co/a.gif",
            "https://huggingface.co/o/n/resolve/main/a@b.png",
        ] {
            assert!(hf_host_ok(url), "{url}");
        }
        assert_eq!(
            resolve_card_image("/a@b.png", "o/n"),
            "https://huggingface.co/o/n/resolve/main/a@b.png"
        );
        let long = format!(" \u{a0}{}\n", "ü".repeat(300));
        let summary = card_summary(&long);
        assert_eq!(hrt::len(&summary), 280);
        assert!(summary.starts_with('\u{a0}') && summary.ends_with("ü..."));
        assert_eq!(
            card_summary("a<b www> visible text >> that is long enough to be picked ok"),
            "a visible text  that is long enough to be picked ok"
        );
        assert_eq!(card_summary("\x0b".to_owned().as_str()), "");
    }

    #[test]
    fn listings_are_shaped_like_the_release() {
        let raw = hjson::parse_str(
            r#"[{"id":"a/b","downloads":5,"likes":1,"lastModified":"2024"},{"id":"c/d"},null]"#,
        )
        .unwrap();
        assert_eq!(
            shape_search(&raw).unwrap().stringify(),
            r#"[{"id":"a/b","downloads":5,"likes":1,"updated":"2024"},{"id":"c/d","downloads":0,"likes":0,"updated":null},{"id":null,"downloads":0,"likes":0,"updated":null}]"#
        );
        assert_eq!(
            shape_search(&hjson::parse_str("[1]").unwrap()).unwrap_err(),
            "Property access requires object (trying to get 'id' from type i32)"
        );
        let tree = hjson::parse_str(
            r#"[{"type":"file","path":"a/Q4-00001-of-00002.gguf","size":10},{"type":"directory","path":"x.gguf"},{"type":"file","path":"b.GGUF"},{"type":"file","path":"c.gguf"},{"type":"file"}]"#,
        )
        .unwrap();
        assert_eq!(
            shape_files(&tree).unwrap().stringify(),
            r#"[{"path":"a/Q4-00001-of-00002.gguf","size":10,"sharded":true},{"path":"c.gguf","size":0,"sharded":false}]"#
        );
        let trusted = trusted_set(" Other , ,x,ÉCOLE");
        assert_eq!(trusted, ["other", "x", "École"]);
        let found = hjson::parse_str(r#"[{"id":"OTHER/a"},{"id":"/y"},{}]"#).unwrap();
        assert_eq!(
            shape_discover(&found, &trusted).unwrap().stringify(),
            r#"[{"id":"OTHER/a","author":"OTHER","downloads":0,"likes":0,"updated":null,"trusted":true},{"id":"/y","author":"","downloads":0,"likes":0,"updated":null,"trusted":false},{"id":"","author":"","downloads":0,"likes":0,"updated":null,"trusted":false}]"#
        );
        assert_eq!(
            shape_discover(&hjson::parse_str(r#"[{"id":5}]"#).unwrap(), &trusted).unwrap_err(),
            "Cannot call method 'find' on non-object (type: i32)"
        );
    }

    #[test]
    fn cards_from_metadata() {
        let meta = hjson::parse_str(
            r#"{"downloads":12,"likes":3,"pipeline_tag":"text-generation","tags":["gguf","license:apache-2.0","a","b",5,"c","d","e","f","g","h"]}"#,
        )
        .unwrap();
        assert_eq!(
            build_card("o/n", &meta, None).unwrap().stringify(),
            r#"{"id":"o/n","downloads":12,"likes":3,"pipeline_tag":"text-generation","license":"apache-2.0","tags":["gguf","a","b","5","c","d","e","f"],"summary":"","image":""}"#
        );
        let runes = hjson::parse_str(r#"{"tags":"xy"}"#).unwrap();
        assert!(
            build_card("o/m", &runes, None)
                .unwrap()
                .stringify()
                .contains(r#""tags":["x","y"]"#)
        );
        assert!(build_card("o/a", &hjson::parse_str("[1]").unwrap(), None).is_err());
        assert!(build_card("o/a", &hjson::parse_str(r#"{"tags":5}"#).unwrap(), None).is_err());
        assert!(build_card("o/a", &HValue::Null, None).is_ok());
    }
}
