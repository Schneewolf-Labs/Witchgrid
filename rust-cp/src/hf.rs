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
//!
//! Fixed release defects (rust-cp/PARITY.md "Fixed release defects"):
//! - C74 #51: `POST /api/hf/card` writes `hf_card_cache` only for a card
//!   whose fetches succeeded ([`card_fetch_ok`]); a card built from a failed
//!   fetch is kept in memory ([`FailedCards`]) for `Tuning::hf_card_retry`.
//! - C74 #52: card metadata that is not an object is read as `{}`, `tags`
//!   that is not an array as absent, and non-string tags are skipped, so
//!   the card is a 200 instead of a 500.
//! - C74 #53: a non-200 HF answer to search, files and discover is the same
//!   `502 {"error": "<label> <status>", "body": <upstream body>}`, the body
//!   cut to [`MAX_ERROR_BODY`] bytes on a UTF-8 boundary.

use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::types::Value as Sql;

use crate::App;
use crate::db::iso_now;
use crate::hjson::{self, HValue};
use crate::hrt;
use crate::http::{Reply, Req};
use crate::hval::{HResult, Internal};
use crate::rpc;
use crate::settings::setting_get;

pub const HF_API_BASE: &str = "https://huggingface.co/api";

/// Upper bound on curl's captured stdout (the release has none).
pub const MAX_CURL_OUTPUT: usize = 64 * 1024 * 1024;

/// Upstream bodies quoted in a non-200 error reply are cut to this many
/// bytes (C74, #53; the release quotes all of it for search and files and
/// none of it for discover).
pub const MAX_ERROR_BODY: usize = 4096;

/// At most this many failed cards are kept in memory (C74, #51).
pub const FAILED_CARD_SLOTS: usize = 256;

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

/// `body` cut to at most [`MAX_ERROR_BODY`] bytes, on a char boundary.
pub fn bounded_body(body: &str) -> &str {
    if body.len() <= MAX_ERROR_BODY {
        return body;
    }
    let mut end = MAX_ERROR_BODY;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[..end]
}

/// A non-200 HF answer: the same shape on search, files and discover (C74,
/// #53): `502 {"error": "<label> <status>", "body": <bounded body>}`.
fn upstream_error(label: &str, reply: &CurlReply) -> Reply {
    let fields = vec![
        (
            "error".to_owned(),
            HValue::Str(format!("{label} {}", reply.status)),
        ),
        (
            "body".to_owned(),
            HValue::Str(bounded_body(&reply.body).to_owned()),
        ),
    ];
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
        return Ok(upstream_error("HF search", &reply));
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
        return Ok(upstream_error("HF tree", &reply));
    }
    Ok(
        match hjson::parse_str(&reply.body).and_then(|raw| shape_files(&raw)) {
            Ok(ggufs) => Reply::json(200, ggufs.stringify()),
            Err(e) => unreachable(&e),
        },
    )
}

/// The card's `(license, display tags)` from the repo metadata. C74 (#52):
/// metadata that is not an object, or `tags` that is not an array, has no
/// tags, and tags that are not strings are skipped (v0.9.7 answers 500 to
/// the first two, iterates a string's characters and stringifies the rest).
pub fn card_tags(meta: &HValue) -> (String, Vec<HValue>) {
    let mut license = String::new();
    let mut disp_tags = Vec::new();
    let Some(HValue::Arr(tags)) = meta_field(meta, "tags") else {
        return (license, disp_tags);
    };
    for t in tags {
        let HValue::Str(ts) = t else {
            continue;
        };
        if let Some(rest) = ts.strip_prefix("license:") {
            license = rest.to_owned();
        } else if disp_tags.len() < 8 {
            disp_tags.push(HValue::Str(ts.clone()));
        }
    }
    (license, disp_tags)
}

/// `meta?.key`, with metadata that is not an object read as `{}` (C74).
fn meta_field<'a>(meta: &'a HValue, key: &str) -> Option<&'a HValue> {
    match meta {
        HValue::Obj(_) => meta.field(key),
        _ => None,
    }
}

/// Build the card from the repo metadata (`{}` when unavailable) and the
/// README (when it answered 200). Never fails (C74, #52).
pub fn build_card(repo: &str, meta: &HValue, readme: Option<&str>) -> HValue {
    let (license, disp_tags) = card_tags(meta);
    let (image, summary) = match readme {
        Some(body) => (
            resolve_card_image(&readme_first_image(body), repo),
            card_summary(body),
        ),
        None => (String::new(), String::new()),
    };
    HValue::Obj(vec![
        ("id".into(), HValue::Str(repo.to_owned())),
        ("downloads".into(), or_int(meta_field(meta, "downloads"), 0)),
        ("likes".into(), or_int(meta_field(meta, "likes"), 0)),
        (
            "pipeline_tag".into(),
            or_null(meta_field(meta, "pipeline_tag")),
        ),
        ("license".into(), HValue::Str(license)),
        ("tags".into(), HValue::Arr(disp_tags)),
        ("summary".into(), HValue::Str(summary)),
        ("image".into(), HValue::Str(image)),
    ])
}

/// The metadata fetch: `Some(meta)` when it succeeded (curl exit 0, HTTP
/// 200, a body that parses as JSON, whatever its type), `None` when it
/// failed (curl/transport error, any other status, an unparsable body).
pub fn card_meta(fetch: &Result<CurlReply, String>) -> Option<HValue> {
    match fetch {
        Ok(reply) if reply.status == 200 => hjson::parse_str(&reply.body).ok(),
        _ => None,
    }
}

/// The README fetch: `Some(Some(body))` on HTTP 200, `Some(None)` on 404
/// (the repo has no README: a valid card without summary or image),
/// `None` when it failed (curl/transport error, any other status).
pub fn card_readme(fetch: Result<CurlReply, String>) -> Option<Option<String>> {
    match fetch {
        Ok(reply) if reply.status == 200 => Some(Some(reply.body)),
        Ok(reply) if reply.status == 404 => Some(None),
        _ => None,
    }
}

/// Whether a card may be written to `hf_card_cache` (C74, #51): both
/// fetches succeeded ([`card_meta`], [`card_readme`]).
pub fn card_fetch_ok(meta: &Option<HValue>, readme: &Option<Option<String>>) -> bool {
    meta.is_some() && readme.is_some()
}

/// Cards built from a failed fetch, by repo, served from memory until
/// their retry time so an HF outage is not asked again on every view
/// (C74, #51). Bounded at [`FAILED_CARD_SLOTS`]; never written to the DB,
/// so a v0.9.7 CP rolled back onto the database never sees them.
#[derive(Default)]
pub struct FailedCards(Mutex<HashMap<String, (Instant, String)>>);

impl FailedCards {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Instant, String)>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The card kept for `repo`, if its retry time has not come.
    pub fn get(&self, repo: &str) -> Option<String> {
        let mut map = self.map();
        match map.get(repo) {
            Some((until, card)) if Instant::now() < *until => Some(card.clone()),
            Some(_) => {
                map.remove(repo);
                None
            }
            None => None,
        }
    }

    /// Keep `card` for `repo` for `retry` (not at all when it is zero).
    pub fn put(&self, repo: &str, card: &str, retry: Duration) {
        if retry.is_zero() {
            return;
        }
        let now = Instant::now();
        let mut map = self.map();
        if !map.contains_key(repo) && map.len() >= FAILED_CARD_SLOTS {
            map.retain(|_, (until, _)| now < *until);
            while map.len() >= FAILED_CARD_SLOTS {
                let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, (until, _))| *until)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                map.remove(&oldest);
            }
        }
        map.insert(repo.to_owned(), (now + retry, card.to_owned()));
    }

    pub fn forget(&self, repo: &str) {
        self.map().remove(repo);
    }

    pub fn len(&self) -> usize {
        self.map().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// `POST /api/hf/card {repo}`: served from `hf_card_cache` when fetched
/// within 14 days, else scraped. Only a card whose fetches succeeded is
/// written to the cache (C74, #51). After a failed fetch the answer is the
/// stale row when there is one (left unchanged), else the card v0.9.7
/// builds from the failure; either is kept in [`FailedCards`] only.
pub async fn card(app: &Arc<App>, req: &Req) -> HResult<Reply> {
    let payload = parse_payload(req)?;
    let repo = hrt::opt(&payload, "repo").map_err(Internal)?;
    if !valid_hf_repo(repo)? {
        return Ok(error(400, "invalid repo"));
    }
    let repo = repo.and_then(HValue::as_str).unwrap_or_default().to_owned();
    // The row whatever its age, and whether it is fresh (v0.9.7's test).
    let cached: Option<(Sql, bool)> = app
        .db()
        .query_row(
            "select card_json, coalesce(fetched_at > datetime('now', '-14 days'), 0) \
             from hf_card_cache where repo = ?",
            [&repo],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? != 0)),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let cached =
        cached.map(|(cell, fresh)| (crate::hval::concat(&crate::hval::from_sql(cell)), fresh));
    if let Some((text, true)) = cached {
        return Ok(Reply::json(200, text).header("content-type", "application/json"));
    }
    if let Some(card) = app.failed_cards.get(&repo) {
        return Ok(Reply::json(200, card).header("content-type", "application/json"));
    }
    let meta = card_meta(&hf_get(app, &format!("{HF_API_BASE}/models/{repo}")).await);
    let readme = card_readme(
        hf_get(
            app,
            &format!("https://huggingface.co/{repo}/raw/main/README.md"),
        )
        .await,
    );
    let empty = HValue::Obj(Vec::new());
    let card = build_card(
        &repo,
        meta.as_ref().unwrap_or(&empty),
        readme.as_ref().and_then(Option::as_deref),
    )
    .stringify();
    if card_fetch_ok(&meta, &readme) {
        app.failed_cards.forget(&repo);
        let db = app.db();
        db.execute(
            "insert into hf_card_cache (repo, card_json, fetched_at) values (?, ?, ?) \
             on conflict(repo) do update set card_json=excluded.card_json, fetched_at=excluded.fetched_at",
            (&repo, &card, iso_now(&db)?),
        )?;
        return Ok(Reply::json(200, card).header("content-type", "application/json"));
    }
    eprintln!(
        "[hf] card for {repo} not cached: metadata {}, README {}",
        if meta.is_some() { "ok" } else { "failed" },
        if readme.is_some() { "ok" } else { "failed" }
    );
    // A stale row the refetch could not replace is still a better answer
    // than a card built from the failure; the row is left as it was.
    let card = cached.map_or(card, |(stale, _)| stale);
    app.failed_cards.put(&repo, &card, app.tuning.hf_card_retry);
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
        return Ok(upstream_error("HF discover", &reply));
    }
    Ok(
        match hjson::parse_str(&reply.body).and_then(|raw| shape_discover(&raw, &trusted)) {
            Ok(out) => Reply::json(200, out.stringify()),
            Err(e) => unreachable(&e),
        },
    )
}

/// The CP's answer to the target agent's `/models/pull` reply (C75, #55).
/// A non-2xx reply keeps the agent's status and body, relayed as every
/// pass-through ([`crate::proxies::relay`], C80 #22): the agent's JSON or
/// `text/plain` type, else sniffed (JSON or `text/plain`), never e.g. an
/// agent's `text/html` served from the CP's (the dashboard's) origin (C75
/// review; v0.9.7 labels them all `application/json`). A 2xx reply is the agent
/// accepting the pull, whatever its body: a JSON object is passed through
/// with `tags` set on it, as v0.9.7 does; any other body (not JSON, a
/// string, an array, a number, `null`, empty) is wrapped as
/// `{<tags>, "agent_reply": <the JSON value, else the text>}` so nothing
/// the agent said is overwritten. A 204 or 205, which cannot carry the
/// wrapped body, is answered 200.
pub fn tag_pull_reply(response: crate::client::Response, tags: Vec<(&str, HValue)>) -> Reply {
    if !rpc::is_2xx(&response) {
        return crate::proxies::relay(response);
    }
    let parsed = hjson::parse_str(&response.body);
    if let Ok(HValue::Obj(fields)) = parsed {
        let mut body = HValue::Obj(fields);
        for (key, value) in tags {
            // Setting a key on an object cannot fail.
            let _ = body.set(key, value);
        }
        return Reply::json(response.status, body.stringify());
    }
    let agent_reply = parsed.unwrap_or_else(|_| HValue::Str(response.body.clone()));
    let mut fields: Vec<(String, HValue)> = tags
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    fields.push(("agent_reply".into(), agent_reply));
    let status = if matches!(response.status, 204 | 205) {
        200
    } else {
        response.status
    };
    Reply::json(status, HValue::Obj(fields).stringify())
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

/// The agent URL of a distribute or `pull_hf` target, or the reply that
/// refuses it (C75, #55). `target_node` must be a string (400). A node that
/// is unknown or has no agent URL is v0.9.7's 404 `no agent for
/// target_node`. A stale node (no heartbeat within `stale_node_seconds`,
/// the window placement and the fan-outs use) or a `disabled` one is also
/// 404, with the reason. A `draining` node is accepted: draining only stops
/// new spawns (v0.9.7 `handle_patch_node`), and a pull is not one.
pub fn pull_target(app: &App, target: &HValue) -> HResult<Result<String, Reply>> {
    let HValue::Str(node) = target else {
        return Ok(Err(error(400, "target_node must be a string")));
    };
    let stale = app.config.stale_node_seconds;
    let row: Option<(Sql, Sql, Sql)> = app
        .db()
        .query_row(
            "select agent_url, state, last_seen_at > datetime('now', ?) \
             from nodes where node_id = ?",
            (format!("-{stale} seconds"), node),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    let Some((url, state, fresh)) = row else {
        return Ok(Err(no_target_agent(target)));
    };
    if url == Sql::Null {
        return Ok(Err(no_target_agent(target)));
    }
    if fresh != Sql::Integer(1) {
        return Ok(Err(error(
            404,
            &format!("target_node {node} is stale (no heartbeat in the last {stale} s)"),
        )));
    }
    if state == Sql::Text("disabled".into()) {
        return Ok(Err(error(
            404,
            &format!("target_node {node} is disabled (set it active to pull models to it)"),
        )));
    }
    Ok(Ok(crate::hval::concat(&crate::hval::from_sql(url))))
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
    let target_url = match pull_target(app, target_node)? {
        Ok(url) => url,
        Err(reply) => return Ok(reply),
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
    fn pull_replies_pass_objects_wrap_the_rest_and_keep_errors_c75() {
        let reply = |status: u16, body: &str| {
            tag_pull_reply(
                crate::client::Response {
                    status,
                    body: body.into(),
                    content_type: None,
                },
                vec![
                    ("target_node", HValue::Str("t".into())),
                    ("alias", HValue::Str("a".into())),
                ],
            )
        };
        // No reply sets its own content type: the server answers every
        // non-empty one with the default application/json.
        let shown = |r: Reply| {
            assert!(
                !r.headers
                    .iter()
                    .any(|(k, _)| k.eq_ignore_ascii_case("content-type")),
                "{:?}",
                r.headers
            );
            (r.status, r.body)
        };
        // A 2xx object: tagged in place, as in v0.9.7.
        assert_eq!(
            shown(reply(202, r#"{"transfer_id":"t1","alias":"x"}"#)),
            (
                202,
                r#"{"transfer_id":"t1","alias":"a","target_node":"t"}"#.into()
            )
        );
        // Any other 2xx body is the agent accepting: wrapped, nothing overwritten.
        for (status, body, want_status, agent_reply) in [
            (200, "[1,2]", 200, "[1,2]"),
            (200, "[]", 200, "[]"),
            (200, r#""s""#, 200, r#""s""#),
            (200, "5", 200, "5"),
            (200, "null", 200, "null"),
            (200, "not json", 200, r#""not json""#),
            (201, "", 201, r#""""#),
            (204, "", 200, r#""""#),
        ] {
            assert_eq!(
                shown(reply(status, body)),
                (
                    want_status,
                    format!(r#"{{"target_node":"t","alias":"a","agent_reply":{agent_reply}}}"#)
                ),
                "{status} {body}"
            );
        }
        // Non-2xx: the agent's status and body, the type relayed (C80 #22):
        // here no agent type, so sniffed; an HTML type is never relayed.
        let typed = |status: u16, body: &str, declared: Option<&str>| {
            let r = tag_pull_reply(
                crate::client::Response {
                    status,
                    body: body.into(),
                    content_type: declared.map(str::to_owned),
                },
                vec![("target_node", HValue::Str("t".into()))],
            );
            let content_type = r
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map(|(_, v)| v.clone());
            (r.status, r.body, content_type)
        };
        let plain = Some("text/plain; charset=utf-8".to_owned());
        let json = Some("application/json".to_owned());
        for (status, body, declared, want) in [
            (409, "busy", None, plain.clone()),
            (409, "<script>x</script>", Some("text/html"), plain.clone()),
            (500, r#"{"error":"disk full"}"#, None, json.clone()),
            (
                503,
                "down",
                Some("text/plain"),
                Some("text/plain".to_owned()),
            ),
            (409, "busy", Some("application/json"), json.clone()),
            (404, "", Some("application/json"), None),
        ] {
            assert_eq!(
                typed(status, body, declared),
                (status, body.to_owned(), want),
                "{status} {body}"
            );
        }
    }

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
        // C74 (#52): the non-string tag 5 is skipped (v0.9.7: "5").
        assert_eq!(
            build_card("o/n", &meta, None).stringify(),
            r#"{"id":"o/n","downloads":12,"likes":3,"pipeline_tag":"text-generation","license":"apache-2.0","tags":["gguf","a","b","c","d","e","f","g"],"summary":"","image":""}"#
        );
    }

    #[test]
    fn non_object_metadata_and_odd_tags_give_a_card_c74() {
        let empty = r#"{"id":"o/a","downloads":0,"likes":0,"pipeline_tag":null,"license":"","tags":[],"summary":"","image":""}"#;
        // v0.9.7 throws (500) on the first ones and iterates a string's
        // characters; here each is metadata without tags.
        for meta in [
            "[1]",
            "5",
            "\"text\"",
            "true",
            "null",
            r#"{"tags":5}"#,
            r#"{"tags":"xy"}"#,
            r#"{"tags":{"a":"b"}}"#,
            r#"{"tags":null}"#,
            r#"{"tags":[1,2.5,null,true,[],{}]}"#,
        ] {
            let card = build_card("o/a", &hjson::parse_str(meta).unwrap(), None);
            assert_eq!(card.stringify(), empty, "{meta}");
        }
        let meta =
            hjson::parse_str(r#"{"tags":[7,"license:mit",{"x":1},"ok"],"likes":2}"#).unwrap();
        let card = build_card("o/a", &meta, Some("x"));
        assert_eq!(
            card.stringify(),
            r#"{"id":"o/a","downloads":0,"likes":2,"pipeline_tag":null,"license":"mit","tags":["ok"],"summary":"","image":""}"#
        );
        // Only eight display tags, counted after the skipped ones.
        let many = format!(
            r#"{{"tags":[1,{}]}}"#,
            (0..12)
                .map(|i| format!("\"t{i}\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        let (_, tags) = card_tags(&hjson::parse_str(&many).unwrap());
        assert_eq!(tags.len(), 8);
        assert_eq!(tags[0], HValue::Str("t0".into()));
    }

    fn reply(status: i64, body: &str) -> Result<CurlReply, String> {
        Ok(CurlReply {
            status,
            body: body.into(),
        })
    }

    #[test]
    fn card_fetch_outcomes_c74() {
        // Metadata: only a 200 with a JSON body succeeded.
        assert_eq!(
            card_meta(&reply(200, r#"{"likes":1}"#)),
            Some(hjson::parse_str(r#"{"likes":1}"#).unwrap())
        );
        assert_eq!(
            card_meta(&reply(200, "[1]")),
            Some(HValue::Arr(vec![HValue::Int(1)]))
        );
        for failed in [
            reply(200, "oops"),
            reply(200, ""),
            reply(404, "{}"),
            reply(429, "{}"),
            reply(503, "{}"),
            reply(0, "{}"),
            Err("curl exit 7: ".to_owned()),
        ] {
            assert_eq!(card_meta(&failed), None, "{failed:?}");
        }
        // README: 200 is the README, 404 is "none", the rest failed.
        assert_eq!(card_readme(reply(200, "# r")), Some(Some("# r".into())));
        assert_eq!(card_readme(reply(404, "nf")), Some(None));
        for failed in [
            reply(401, ""),
            reply(500, ""),
            reply(0, ""),
            Err("curl exit 28: ".to_owned()),
        ] {
            assert_eq!(card_readme(failed), None);
        }
        let ok = Some(HValue::Obj(Vec::new()));
        assert!(card_fetch_ok(&ok, &Some(None)));
        assert!(card_fetch_ok(&ok, &Some(Some("r".into()))));
        assert!(!card_fetch_ok(&None, &Some(None)));
        assert!(!card_fetch_ok(&ok, &None));
    }

    #[test]
    fn failed_cards_expire_and_are_bounded_c74() {
        let cards = FailedCards::default();
        cards.put("o/a", "{}", Duration::ZERO);
        assert!(cards.is_empty());
        cards.put("o/a", "A", Duration::from_secs(60));
        assert_eq!(cards.get("o/a").as_deref(), Some("A"));
        cards.forget("o/a");
        assert_eq!(cards.get("o/a"), None);
        cards.put("o/gone", "G", Duration::from_nanos(1));
        std::thread::sleep(Duration::from_millis(2));
        assert_eq!(cards.get("o/gone"), None);
        assert!(cards.is_empty());
        for i in 0..FAILED_CARD_SLOTS + 10 {
            cards.put(&format!("o/{i}"), "c", Duration::from_secs(60 + i as u64));
        }
        assert_eq!(cards.len(), FAILED_CARD_SLOTS);
        // The ones due soonest made room.
        assert_eq!(cards.get("o/0"), None);
        assert_eq!(
            cards
                .get(&format!("o/{}", FAILED_CARD_SLOTS + 9))
                .as_deref(),
            Some("c")
        );
    }

    #[test]
    fn upstream_error_bodies_are_bounded_on_a_char_boundary_c74() {
        assert_eq!(bounded_body("short"), "short");
        let exact = "a".repeat(MAX_ERROR_BODY);
        assert_eq!(bounded_body(&exact), exact);
        // 4095 ASCII bytes then a 2-byte char straddling the bound.
        let straddle = format!("{}é{}", "a".repeat(MAX_ERROR_BODY - 1), "b".repeat(100));
        assert_eq!(bounded_body(&straddle), "a".repeat(MAX_ERROR_BODY - 1));
        let wide = "€".repeat(2000);
        let cut = bounded_body(&wide);
        assert!(cut.len() <= MAX_ERROR_BODY && cut.len() > MAX_ERROR_BODY - 3);
        assert!(cut.chars().all(|c| c == '€'));
        for label in ["HF search", "HF tree", "HF discover"] {
            let r = upstream_error(
                label,
                &CurlReply {
                    status: 503,
                    body: wide.clone(),
                },
            );
            let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
            assert_eq!(v["error"], format!("{label} 503"));
            assert_eq!(v["body"], cut);
            assert_eq!(v.as_object().unwrap().len(), 2);
        }
    }
}
