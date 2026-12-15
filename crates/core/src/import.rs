//! Import ("downloader"): web pages and files become a draft the user reviews before saving.
//! Nothing is written to the vault until the user saves; originals (PDF/DOCX/...) are always kept.

use crate::auth::{Caller, Role};
use crate::extract::{self, Candidate};
use crate::fetch;
use crate::server::{Bk, Book, AppState, err};
use crate::vault::{self, VaultPath};
use anyhow::{Result, anyhow};
use axum::Json;
use axum::extract::{Multipart, Path as AxPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

type St = State<Arc<AppState>>;
type Res = Result<Response, Response>;

#[derive(Clone, Serialize)]
struct LogStep {
    ms: u64,
    step: String,
    detail: String,
    ok: bool,
}

enum Status {
    Running,
    Ready(serde_json::Value),
    /// (message, reason for the UI: "offline", "gone", "blocked" or "")
    Failed(String, &'static str),
    /// a phone's import that needs someone at the Mac (`open`)
    Waiting(String),
}

/// Why an import stopped, for the import screen to offer the right next step.
pub struct Fail {
    message: String,
    reason: &'static str,
}

impl From<String> for Fail {
    fn from(message: String) -> Self {
        Fail { message, reason: "" }
    }
}

impl From<&str> for Fail {
    fn from(m: &str) -> Self {
        m.to_string().into()
    }
}

/// Jobs waiting for the Mac live a day; the rest half an hour.
fn lifetime(j: &Job) -> Duration {
    Duration::from_secs(if matches!(j.status, Status::Waiting(_)) { 24 * 3600 } else { 1800 })
}

pub struct Job {
    created: Instant,
    source_url: Option<String>,
    images: Vec<Candidate>,
    /// fetched or embedded image bytes by candidate index: (bytes, extension)
    bytes: HashMap<usize, (Vec<u8>, &'static str)>,
    /// original upload kept alongside the note: (file name, bytes)
    original: Option<(String, Vec<u8>)>,
    /// original already in the vault (PDF converted from the viewer)
    original_path: Option<String>,
    /// the cookbook it was started in, the only one it may be saved to
    book: String,
    status: Status,
    log: Vec<LogStep>,
}

impl Job {
    fn new(book: &Book, source_url: Option<String>, original_path: Option<String>) -> Self {
        Job { created: Instant::now(), source_url, images: vec![], bytes: HashMap::new(), original: None, original_path, book: book.id.clone(), status: Status::Running, log: vec![] }
    }
}

pub struct Jobs {
    map: Mutex<HashMap<String, Job>>,
    fetches: tokio::sync::Semaphore,
}

impl Jobs {
    pub fn new() -> Self {
        Self { map: Default::default(), fetches: tokio::sync::Semaphore::new(6) }
    }
    fn insert(&self, job: Job) -> String {
        let id = crate::auth::random_token()[..16].to_string();
        let mut m = self.map.lock().unwrap();
        m.retain(|_, j| j.created.elapsed() < lifetime(j));
        while m.len() >= 40 {
            // waiting jobs go last
            let oldest = m.iter().min_by_key(|(_, j)| (matches!(j.status, Status::Waiting(_)), j.created)).map(|(k, _)| k.clone()).unwrap();
            m.remove(&oldest);
        }
        m.insert(id.clone(), job);
        id
    }
}

/// Appends timed steps to a job's log (shown in the import screen, for debugging).
#[derive(Clone)]
struct Log {
    s: Arc<AppState>,
    b: Arc<Book>,
    id: String,
    t0: Instant,
}

impl Log {
    fn step(&self, step: &str, detail: impl Into<String>, ok: bool) {
        if let Some(j) = self.s.ext.jobs.map.lock().unwrap().get_mut(&self.id) {
            j.log.push(LogStep { ms: self.t0.elapsed().as_millis() as u64, step: step.into(), detail: detail.into(), ok });
        }
    }

    /// The address the recipe is credited to (`source`), when the page turned out to be elsewhere.
    fn set_source(&self, u: &url::Url) {
        if let Some(j) = self.s.ext.jobs.map.lock().unwrap().get_mut(&self.id) {
            j.source_url = Some(u.to_string());
        }
    }
}

/// What a finished import hands to the review screen.
struct Prepared {
    draft: extract::Draft,
    bytes: HashMap<usize, (Vec<u8>, &'static str)>,
    original: Option<(String, Vec<u8>)>,
    original_name: Option<String>,
    /// how a web page was read when not by downloading it: {route, date}
    via: Option<serde_json::Value>,
}

impl From<extract::Draft> for Prepared {
    fn from(draft: extract::Draft) -> Self {
        Prepared { draft, bytes: HashMap::new(), original: None, original_name: None, via: None }
    }
}

/// Start an import in the background; the client polls `GET /api/import/{job}`.
fn spawn<F>(s: &Arc<AppState>, b: &Arc<Book>, job: Job, work: impl FnOnce(Log) -> F) -> String
where
    F: std::future::Future<Output = Result<Prepared, Fail>> + Send + 'static,
{
    let id = s.ext.jobs.insert(job);
    let log = Log { s: s.clone(), b: b.clone(), id: id.clone(), t0: Instant::now() };
    run(work(log.clone()), log);
    id
}

/// Run an import's work and record its outcome on the job.
fn run<F>(fut: F, log: Log)
where
    F: std::future::Future<Output = Result<Prepared, Fail>> + Send + 'static,
{
    tokio::spawn(async move {
        let result = fut.await;
        let s = &log.s;
        match result {
            Ok(p) => {
                for (step, detail, ok) in &p.draft.trace {
                    log.step(step, detail.clone(), *ok);
                }
                let source = s.ext.jobs.map.lock().unwrap().get(&log.id).and_then(|j| j.source_url.clone());
                let mut body = response_json(&log.b, &log.id, &p.draft, source.as_deref(), p.original_name.as_deref());
                body["via"] = json!(p.via);
                let n = body["issues"].as_array().map_or(0, Vec::len);
                log.step("check", format!("{n} thing(s) to check"), n == 0);
                if let Some(j) = s.ext.jobs.map.lock().unwrap().get_mut(&log.id) {
                    j.images = p.draft.images;
                    j.bytes = p.bytes;
                    j.original = p.original;
                    j.status = Status::Ready(body);
                }
            }
            Err(Fail { message, reason: "wait" }) => {
                log.step("waiting", message.clone(), true);
                if let Some(j) = s.ext.jobs.map.lock().unwrap().get_mut(&log.id) {
                    j.status = Status::Waiting(message);
                }
                let _ = s.events.send(IMPORTS_EVENT.into());
            }
            Err(Fail { message, reason }) => {
                log.step("failed", message.clone(), false);
                if let Some(j) = s.ext.jobs.map.lock().unwrap().get_mut(&log.id) {
                    j.status = Status::Failed(message, reason);
                }
            }
        }
    });
}

/// Sent when an import from another device starts waiting for the Mac.
pub const IMPORTS_EVENT: &str = "imports";

pub fn routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/api/import/url", post(import_url))
        .route("/api/import/file", post(import_file))
        .route("/api/import/from-vault", post(import_from_vault))
        .route("/api/import/check", post(check))
        .route("/api/import/{job}/image/{i}", get(image))
        .route("/api/import/{job}/save", post(save))
        .route("/api/import/waiting", get(waiting))
        .route("/api/import/{job}/open", post(open))
        .route("/api/import/{job}", get(status).delete(cancel))
}

async fn status(State(s): St, caller: Caller, AxPath(job): AxPath<String>) -> Res {
    caller.need(Role::Writer)?;
    let m = s.ext.jobs.map.lock().unwrap();
    let j = m.get(&job).ok_or_else(|| err(StatusCode::NOT_FOUND, "this import expired — start it again"))?;
    let mut body = match &j.status {
        Status::Running => json!({ "status": "running" }),
        Status::Failed(e, reason) => json!({ "status": "failed", "error": e, "reason": reason }),
        Status::Waiting(e) => json!({ "status": "waiting", "error": e }),
        Status::Ready(v) => {
            let mut v = v.clone();
            v["status"] = json!("ready");
            v
        }
    };
    body["job"] = json!(job);
    body["log"] = json!(j.log);
    Ok(Json(body).into_response())
}

// ---------- review checks ----------

#[derive(Serialize)]
pub struct Issue {
    level: &'static str,
    message: String,
}

static BOILER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(jump to recipe|print recipe|pin (it|recipe)|rate this recipe|subscribe|newsletter|advertisement|cookie (policy|settings)|leave a comment|watch the video|sign up)\b").unwrap()
});
static HTMLISH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(</?(div|span|p|br|li|ul|script|style)\b[^>]*>|&(amp|nbsp|quot|#\d+);)").unwrap());
static QTY_SHORT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d|[½¼¾⅓⅔⅛])[\d/ ½¼¾⅓⅔⅛.]*\s*(cups?|tbsp|tsp|teaspoons?|tablespoons?|oz|ounces?|lbs?|pounds?|g|kg|ml)?\b").unwrap());

pub fn issues(md: &str) -> Vec<Issue> {
    let p = crate::recipe::parse(md);
    let mut out = vec![];
    let w = |m: &str| Issue { level: "warn", message: m.to_string() };
    if p.title.is_none() {
        out.push(w("No title. Add a line starting with “# ” at the top."));
    }
    if let Some(e) = &p.frontmatter_error {
        out.push(w(&format!("The properties block at the top can’t be read: {e}")));
    }
    match &p.recipe {
        None => out.push(w("No ingredient list found. Put ingredients under a “## Ingredients” heading, one per line starting with “- ”.")),
        Some(r) => {
            let n = r.ingredient_count();
            if n == 0 {
                out.push(w("No ingredient list found. Put ingredients under a “## Ingredients” heading, one per line starting with “- ”."));
            } else if n < 2 {
                out.push(w("Only one ingredient was found — check that each ingredient is on its own line."));
            }
            let steps: Vec<_> = r.steps.iter().flat_map(|g| &g.items).collect();
            if steps.is_empty() {
                out.push(w("No steps found. Put them under a “## Directions” heading as a numbered list."));
            }
            for g in &r.ingredients {
                for it in &g.items {
                    if it.text.chars().count() > 200 {
                        out.push(w(&format!("Line {} looks too long for one ingredient — maybe several ingredients or a step got merged.", it.line + 1)));
                    }
                }
            }
            for s in &steps {
                if QTY_SHORT.is_match(&s.text) && s.text.chars().count() < 45 && !s.text.contains('.') {
                    out.push(w(&format!("Line {} looks like an ingredient inside the steps: “{}”.", s.line + 1, s.text)));
                }
            }
            if let Some(last) = steps.last() {
                let t = last.text.trim_end();
                if t.chars().count() > 40 && !t.ends_with(['.', '!', ')', '?', '"', '”']) {
                    out.push(Issue { level: "info", message: format!("The last step may be cut off: “…{}”.", t.chars().rev().take(30).collect::<Vec<_>>().into_iter().rev().collect::<String>()) });
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    for (i, line) in md.lines().enumerate() {
        let t = line.trim();
        if HTMLISH.is_match(t) {
            out.push(w(&format!("Line {} still contains web-page code: “{}”.", i + 1, t.chars().take(60).collect::<String>())));
        }
        if BOILER.is_match(t) {
            out.push(Issue { level: "info", message: format!("Line {} looks like website clutter: “{}”.", i + 1, t.chars().take(60).collect::<String>()) });
        }
        if t.len() > 12 && !t.starts_with('#') && !t.starts_with("---") && !seen.insert(t.to_lowercase()) {
            out.push(Issue { level: "info", message: format!("Line {} repeats an earlier line.", i + 1) });
        }
    }
    out.truncate(30);
    out
}

#[derive(Deserialize)]
struct CheckBody {
    markdown: String,
}

async fn check(caller: Caller, Json(b): Json<CheckBody>) -> Res {
    caller.need(Role::Writer)?;
    Ok(Json(json!({ "issues": issues(&b.markdown) })).into_response())
}

// ---------- duplicates ----------

pub fn normalize_url(raw: &str) -> String {
    let Ok(mut u) = url::Url::parse(raw.trim()) else { return raw.trim().to_lowercase() };
    let keep: Vec<(String, String)> = u
        .query_pairs()
        .filter(|(k, _)| !(k.starts_with("utm_") || ["gclid", "fbclid", "mc_cid", "mc_eid", "ref", "_ga"].contains(&k.as_ref())))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    u.set_fragment(None);
    if keep.is_empty() {
        u.set_query(None);
    } else {
        u.query_pairs_mut().clear().extend_pairs(keep);
    }
    let host = u.host_str().unwrap_or("").trim_start_matches("www.").to_lowercase();
    format!("{host}{}{}", u.path().trim_end_matches('/'), u.query().map(|q| format!("?{q}")).unwrap_or_default())
}

fn duplicate_of(state: &Book, source: &str, title: &str) -> Option<String> {
    let n = normalize_url(source);
    let idx = state.index.read().unwrap().clone();
    idx.files
        .values()
        .find(|e| e.frontmatter.as_ref().and_then(|f| f.get("source")).and_then(|s| s.as_str()).is_some_and(|s| normalize_url(s) == n))
        .or_else(|| (!title.is_empty()).then(|| idx.files.values().find(|e| e.kind == vault::FileKind::Note && e.title.eq_ignore_ascii_case(title))).flatten())
        .map(|e| e.path.as_str().to_string())
}

// ---------- URL ----------

#[derive(Deserialize)]
struct UrlBody {
    url: String,
    /// run one route only: "person" (open the page at the Mac); any route for testing, from the Mac
    only: Option<String>,
}

fn response_json(state: &Book, id: &str, d: &extract::Draft, source: Option<&str>, original_name: Option<&str>) -> serde_json::Value {
    let dup = source.and_then(|u| duplicate_of(state, u, &d.title)).or_else(|| duplicate_of(state, "", &d.title));
    let images: Vec<_> = d.images.iter().enumerate().map(|(i, c)| json!({ "i": i, "alt": c.alt, "kind": c.kind, "step": c.step, "url": c.url })).collect();
    json!({
        "job": id,
        "title": d.title,
        "markdown": d.markdown,
        "source_text": d.source_text,
        "method": d.method,
        "images": images,
        "issues": issues(&d.markdown),
        "duplicate": dup,
        "original": original_name,
    })
}

fn started(id: String) -> Res {
    Ok((StatusCode::ACCEPTED, Json(json!({ "job": id }))).into_response())
}

const PAGE_ACCEPT: &str = "text/html,application/xhtml+xml;q=0.9,*/*;q=0.8";
/// web pages, and the files an address can point at (PDFs), alike
const PAGE_MAX: usize = 25 * 1024 * 1024;
const ROUTES: [&str; 4] = ["http", "browser", "archive", "person"];

async fn import_url(State(s): St, Bk(bk): Bk, caller: Caller, Json(b): Json<UrlBody>) -> Res {
    caller.need(Role::Writer)?;
    let u = fetch::check_url(&b.url).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let at_mac = caller.0 == Role::Admin;
    if b.only.as_deref().is_some_and(|o| !ROUTES.contains(&o) || !at_mac) {
        return Err(err(StatusCode::BAD_REQUEST, "only the Mac can choose how a page is read"));
    }
    let st = s.clone();
    let id = spawn(&s, &bk, Job::new(&bk, Some(u.to_string()), None), move |log| web(st, u, log, at_mac, b.only));
    started(id)
}

/// Imports from other devices waiting for someone at the Mac.
async fn waiting(State(s): St, caller: Caller) -> Res {
    caller.need(Role::Admin)?;
    let m = s.ext.jobs.map.lock().unwrap();
    let mut list: Vec<_> = m
        .iter()
        .filter(|(_, j)| matches!(j.status, Status::Waiting(_)))
        .map(|(id, j)| (j.created, json!({ "job": id, "url": j.source_url, "book": j.book })))
        .collect();
    list.sort_by_key(|(t, _)| *t);
    Ok(Json(json!(list.into_iter().map(|(_, v)| v).collect::<Vec<_>>())).into_response())
}

/// Open a waiting import's page at the Mac; the device that started it sees the result.
async fn open(State(s): St, caller: Caller, AxPath(job): AxPath<String>) -> Res {
    caller.need(Role::Admin)?;
    let (url, book) = {
        let mut m = s.ext.jobs.map.lock().unwrap();
        let j = m.get_mut(&job).ok_or_else(|| err(StatusCode::NOT_FOUND, "this import was cancelled"))?;
        if !matches!(j.status, Status::Waiting(_)) {
            return Err(err(StatusCode::CONFLICT, "this import isn't waiting any more"));
        }
        j.status = Status::Running;
        j.created = Instant::now();
        (j.source_url.clone().unwrap_or_default(), j.book.clone())
    };
    let u = fetch::check_url(&url).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let b = s.book(&book).ok_or_else(|| err(StatusCode::NOT_FOUND, "that cookbook isn't open"))?;
    let log = Log { s: s.clone(), b, id: job, t0: Instant::now() };
    run(web(s.clone(), u, log.clone(), true, Some("person".into())), log);
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// A page some route got, read into a draft.
struct Seen {
    d: extract::Draft,
    html: String,
    route: &'static str,
    /// the archive's capture date
    date: Option<String>,
}

impl Seen {
    fn prepared(mut self) -> Prepared {
        let title = if self.d.title.is_empty() { "Recipe".to_string() } else { self.d.title.clone() };
        // the page's own recipe data is kept as the original; a page read some other way than a plain
        // download, without recipe data, keeps its HTML, since it may not be reachable again
        let original = match self.d.json.take() {
            Some(v) => Some((format!("{title}.json"), serde_json::to_vec_pretty(&v).unwrap_or_default())),
            None if tier(&self.d) < 2 && self.route != "http" => Some((format!("{title}.html"), std::mem::take(&mut self.html).into_bytes())),
            None => None,
        };
        let via = (self.route != "http").then(|| json!({ "route": self.route, "date": self.date }));
        Prepared { original_name: original.as_ref().map(|(n, _)| n.clone()), original, via, ..self.d.into() }
    }
}

/// 2: the site's recipe data, 1: the page's own recipe sections, 0: the page's text.
fn tier(d: &extract::Draft) -> u8 {
    match d.method.as_str() {
        "page" => 0,
        "sections" => 1,
        _ => 2,
    }
}

fn counts(d: &extract::Draft) -> (usize, usize) {
    crate::recipe::parse(&d.markdown).recipe.map_or((0, 0), |r| (r.ingredient_count(), r.steps.iter().map(|g| g.items.len()).sum()))
}

/// Good enough to stop looking: the site's recipe data, with ingredients and steps.
fn usable(d: &extract::Draft) -> bool {
    let (i, n) = counts(d);
    tier(d) == 2 && i > 0 && n > 0
}

/// The page itself, not something standing in front of it (a check, a sign-in, a consent screen),
/// which are short.
fn substantial(d: &extract::Draft) -> bool {
    usable(d) || d.source_text.chars().count() >= 1500
}

/// Stop with this page's recipe if it's usable; otherwise keep it if it's the best so far.
fn consider(seen: Seen, best: &mut Option<Seen>, log: &Log) -> Option<Prepared> {
    if usable(&seen.d) {
        return Some(seen.prepared());
    }
    let (i, n) = counts(&seen.d);
    let what = match tier(&seen.d) {
        2 => format!("recipe data, but {i} ingredient(s) and {n} step(s)"),
        1 => "no recipe data; Ingredients and Directions found in the text".to_string(),
        _ => format!("no recipe in this page ({} characters of text)", seen.d.source_text.chars().count()),
    };
    log.step(seen.route, what, false);
    let score = |d: &extract::Draft| (tier(d), counts(d).0 + counts(d).1);
    if best.as_ref().is_none_or(|b| score(&seen.d) >= score(&b.d)) {
        *best = Some(seen);
    }
    None
}

/// A web address into a recipe, without AI. Routes in order of cost: the download (the app's own
/// client, then the Mac's curl), the Mac's built-in browser (for pages that turn downloads away or
/// build the recipe with scripts), the Internet Archive's copy (when nothing live came back), then a
/// person at the Mac. The first route with a usable recipe wins; otherwise the best page seen.
async fn web(s: Arc<AppState>, u: url::Url, log: Log, at_mac: bool, only: Option<String>) -> Result<Prepared, Fail> {
    let want = |r: &str| only.as_deref().is_none_or(|o| o == r) && !fetch::skipped(r);
    if matches!(only.as_deref(), Some("browser" | "person")) && s.shell.is_none() {
        return Err("The built-in browser comes with the desktop app.".into());
    }
    let host = u.host_str().unwrap_or("the site").trim_start_matches("www.").to_string();
    let mut best: Option<Seen> = None;
    // a real page came back from the site itself
    let mut live = false;
    let mut failed: Option<anyhow::Error> = None;

    if want("http") {
        match fetch::get(&u, None, PAGE_MAX, PAGE_ACCEPT).await {
            Ok(page) => {
                let redirected = if page.url != u { format!(" → {}", page.url) } else { String::new() };
                let by = if page.client == "curl" { " (the Mac's curl; the app's own download was turned away)" } else { "" };
                log.step("fetch", format!("{} KB, {}{redirected}{by}", page.bytes.len() / 1024, if page.content_type.is_empty() { "no content type" } else { &page.content_type }), true);
                if page.url != u {
                    log.set_source(&page.url);
                }
                if let Some(ext) = file_ext(&page) {
                    return from_url_file(page, &ext, &log).await;
                }
                let ct = page.content_type.to_lowercase();
                if !ct.is_empty() && !ct.contains("html") && !ct.contains("xml") {
                    return Err(format!("That address is a file ({}), not a recipe page. Download it and import it as a file instead.", ct.split(';').next().unwrap_or("")).into());
                }
                let html = String::from_utf8_lossy(&page.bytes).into_owned();
                let d = read(&page.url, &html, None, &log).await?;
                live |= substantial(&d);
                if let Some(p) = consider(Seen { d, html, route: "http", date: None }, &mut best, &log) {
                    return Ok(p);
                }
            }
            Err(e) => {
                // a private address, a file too large: no other route may or can do better
                if fetch::failure(&e).is_none() && !fetch::unknown_host(&e) {
                    return Err(format!("{e:#}").into());
                }
                log.step("fetch", format!("{e:#}"), false);
                failed = Some(e);
            }
        }
    }
    let gone = failed.as_ref().is_some_and(fetch::gone);
    let unknown = failed.as_ref().is_some_and(fetch::unknown_host);
    if unknown {
        return Err(Fail { message: format!("{} could not be found. Check the address, and that this computer is online.", u.host_str().unwrap_or("The site")), reason: "offline" });
    }
    let shell = s.shell.clone();

    if want("browser") && !gone && shell.is_some() {
        log.step("browser", "reading the page in the Mac's built-in browser", true);
        match capture(&shell, &u, false).await {
            Ok((url, html, json)) => {
                let d = read(&url, &html, json, &log).await?;
                live |= substantial(&d);
                if let Some(p) = consider(Seen { d, html, route: "browser", date: None }, &mut best, &log) {
                    log.set_source(&url);
                    return Ok(p);
                }
            }
            Err(e) => log.step("browser", e, false),
        }
    }

    if want("archive") && !live {
        match fetch::archived(&u).await {
            Ok((copy, ts)) => match fetch::get(&copy, None, PAGE_MAX, PAGE_ACCEPT).await {
                Ok(f) => {
                    let date = fetch::capture_date(&ts);
                    log.step("archive", format!("the Internet Archive's copy from {date}"), true);
                    let html = String::from_utf8_lossy(&f.bytes).into_owned();
                    // read as the real page, so links and pictures point at the site
                    let d = read(&u, &html, None, &log).await?;
                    if let Some(p) = consider(Seen { d, html, route: "archive", date: Some(date) }, &mut best, &log) {
                        return Ok(p);
                    }
                }
                Err(e) => log.step("archive", format!("{e:#}"), false),
            },
            Err(e) => log.step("archive", format!("{e:#}"), false),
        }
    }

    // nothing but stand-ins and page text: a person can get past what stands in front of the page
    let stuck = !live && best.as_ref().is_none_or(|b| tier(&b.d) == 0) && !gone;
    let asked = only.as_deref() == Some("person");
    if shell.is_some() && (asked || (only.is_none() && stuck && !fetch::skipped("person"))) {
        if !at_mac {
            return Err(Fail { message: "Waiting for someone at the Mac to open the page".into(), reason: "wait" });
        }
        log.step("person", "waiting for you in the import window", true);
        match capture(&shell, &u, true).await {
            // what a person chose to import is what they get
            Ok((url, html, json)) => {
                let d = read(&url, &html, json, &log).await?;
                log.set_source(&url);
                return Ok(Seen { d, html, route: "person", date: None }.prepared());
            }
            Err(e) => log.step("person", e, false),
        }
    }

    if let Some(b) = best {
        return Ok(b.prepared());
    }
    Err(match failed.as_ref().and_then(fetch::failure) {
        Some(fetch::Failure::Status(c @ (404 | 410))) => Fail { message: format!("There's no page at this address any more ({host} answered {c}), and the Internet Archive has no copy of it."), reason: "gone" },
        Some(fetch::Failure::Unreachable(why)) => Fail { message: format!("Could not reach {host} ({why}). Check that this computer is online, then try again."), reason: "offline" },
        Some(_) => Fail { message: format!("{host} turned away every way the app has of reading the page."), reason: "blocked" },
        None => Fail { message: format!("{host} couldn't be read this way."), reason: "" },
    })
}

/// The Mac's built-in browser: the page's final address (still a public web address), its HTML and
/// the recipe data it links to.
async fn capture(shell: &Option<Arc<dyn crate::server::Shell>>, u: &url::Url, person: bool) -> Result<(url::Url, String, Option<serde_json::Value>), String> {
    let sh = shell.clone().ok_or("the built-in browser comes with the desktop app")?;
    let addr = u.to_string();
    let c = tokio::task::spawn_blocking(move || sh.page(&addr, person)).await.map_err(|e| e.to_string())??;
    // the page may have moved anywhere: its address must still be one the importer may read
    let to = fetch::check_url(&c.url).map_err(|e| format!("the page moved to an address that can't be imported from ({e})"))?;
    fetch::resolve_public(to.host_str().unwrap_or(""), to.port_or_known_default().unwrap_or(443)).await.map_err(|e| format!("{e:#}"))?;
    Ok((to, c.html, c.json))
}

/// A page into a draft: its WP Recipe Maker data when it has a card (from the route, else fetched),
/// then `extract::from_html`.
async fn read(url: &url::Url, html: &str, json: Option<serde_json::Value>, log: &Log) -> Result<extract::Draft, Fail> {
    let rest = match json.and_then(wprm_recipe) {
        Some(v) => {
            log.step("wprm-rest", "recipe data read by the page itself", true);
            Some(v)
        }
        None => match extract::wprm_id(html) {
            Some(rid) => wprm_rest(url, rid, log).await,
            None => None,
        },
    };
    let (h, u) = (html.to_string(), url.clone());
    Ok(tokio::task::spawn_blocking(move || extract::from_html(&h, Some(&u), rest.as_ref())).await.map_err(|e| e.to_string())?)
}

/// The `recipe` object of a WP Recipe Maker answer, if it holds one.
fn wprm_recipe(v: serde_json::Value) -> Option<serde_json::Value> {
    v["recipe"]["name"].as_str().is_some_and(|n| !n.trim().is_empty()).then(|| v["recipe"].clone())
}

/// What a downloaded address is when it is a file rather than a page: the file importer's extension.
fn file_ext(f: &fetch::Fetched) -> Option<String> {
    if f.bytes.starts_with(b"%PDF") {
        return Some("pdf".into());
    }
    let ct = f.content_type.split(';').next().unwrap_or("").trim().to_lowercase();
    let by_type = match ct.as_str() {
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/msword" => "doc",
        "application/rtf" | "text/rtf" => "rtf",
        "application/vnd.oasis.opendocument.text" => "odt",
        "application/x-webarchive" => "webarchive",
        "multipart/related" | "message/rfc822" | "application/x-mimearchive" => "mhtml",
        "" | "application/octet-stream" | "binary/octet-stream" => {
            let e = ext_of(f.url.path());
            return FILE_EXTS.contains(&e.as_str()).then_some(e).filter(|e| e != "html" && e != "htm");
        }
        _ => "",
    };
    (!by_type.is_empty()).then(|| by_type.to_string())
}

/// An address that is a file (a PDF, a Word document): read by the file importer, kept as the original.
async fn from_url_file(f: fetch::Fetched, ext: &str, log: &Log) -> Result<Prepared, Fail> {
    let last = f.url.path_segments().and_then(|mut s| s.next_back()).filter(|n| !n.is_empty()).unwrap_or("Download");
    let last = percent_encoding::percent_decode_str(last).decode_utf8_lossy().into_owned();
    let name = if ext_of(&last) == ext { clean_name(&last) } else { format!("{}.{ext}", clean_name(&last)) };
    log.step("file", format!("the address is a file: {name}"), true);
    let (mut d, bytes) = from_file(&name, ext, &f.bytes, None, log).await?;
    d.markdown = set_frontmatter(&d.markdown, "source", f.url.as_str());
    Ok(Prepared { draft: d, bytes, original: Some((name.clone(), f.bytes)), original_name: Some(name), via: None })
}

/// WP Recipe Maker sites expose the full recipe (equipment, nutrition, groups) as JSON.
async fn wprm_rest(page: &url::Url, rid: u64, log: &Log) -> Option<serde_json::Value> {
    let api = page.join(&format!("/wp-json/wp/v2/wprm_recipe/{rid}")).ok()?;
    match fetch::get(&api, Some(page.as_str()), 2 * 1024 * 1024, "application/json").await {
        Ok(f) => match serde_json::from_slice::<serde_json::Value>(&f.bytes) {
            Ok(v) if wprm_recipe(v.clone()).is_some() => {
                log.step("wprm-rest", format!("recipe {rid} from {}", api.path()), true);
                wprm_recipe(v)
            }
            Ok(_) => {
                log.step("wprm-rest", format!("recipe {rid}: the site's answer has no recipe data"), false);
                None
            }
            Err(_) => {
                log.step("wprm-rest", format!("recipe {rid}: the site did not answer with JSON"), false);
                None
            }
        },
        Err(e) => {
            log.step("wprm-rest", format!("recipe {rid}: {e:#}"), false);
            None
        }
    }
}

/// Thumbnail proxy: only serves images the server itself listed for this job.
async fn image(State(s): St, caller: Caller, AxPath((job, i)): AxPath<(String, usize)>) -> Res {
    caller.need(Role::Writer)?;
    let (cand, cached, referer) = {
        let m = s.ext.jobs.map.lock().unwrap();
        let j = m.get(&job).ok_or_else(|| err(StatusCode::NOT_FOUND, "import expired"))?;
        (j.images.get(i).cloned(), j.bytes.get(&i).cloned(), j.source_url.clone())
    };
    let (bytes, ext) = match cached {
        Some(c) => c,
        None => {
            let c = cand.ok_or_else(|| err(StatusCode::NOT_FOUND, "no such image"))?;
            let u = fetch::check_url(&c.url).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
            let _permit = s.ext.jobs.fetches.acquire().await.unwrap();
            let f = fetch::get(&u, referer.as_deref(), 15 * 1024 * 1024, "image/avif,image/webp,image/*;q=0.8")
                .await
                .map_err(|e| err(StatusCode::BAD_GATEWAY, e))?;
            let (_, ext) = fetch::image_type(&f.bytes).ok_or_else(|| err(StatusCode::UNSUPPORTED_MEDIA_TYPE, "not an image"))?;
            let mut m = s.ext.jobs.map.lock().unwrap();
            if let Some(j) = m.get_mut(&job) {
                let total: usize = j.bytes.values().map(|b| b.0.len()).sum();
                if total + f.bytes.len() < 100 * 1024 * 1024 {
                    j.bytes.insert(i, (f.bytes.clone(), ext));
                }
            }
            (f.bytes, ext)
        }
    };
    let mime = fetch::image_type(&bytes).map(|t| t.0).unwrap_or("application/octet-stream");
    let _ = ext;
    Ok(([(header::CONTENT_TYPE, mime), (header::CACHE_CONTROL, "private, max-age=1800")], bytes).into_response())
}

async fn cancel(State(s): St, caller: Caller, AxPath(job): AxPath<String>) -> Res {
    caller.need(Role::Writer)?;
    s.ext.jobs.map.lock().unwrap().remove(&job);
    Ok(StatusCode::NO_CONTENT.into_response())
}

// ---------- save ----------

#[derive(Deserialize)]
struct SaveBody {
    folder: String,
    name: String,
    markdown: String,
    #[serde(default)]
    images: Vec<usize>,
    cover: Option<usize>,
}

fn slug(s: &str) -> String {
    let s: String = s.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    let s = s.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    if s.is_empty() { "recipe".into() } else { s.chars().take(60).collect() }
}

fn md_path(p: &str) -> String {
    if p.contains([' ', '(', ')']) { format!("</{p}>") } else { format!("/{p}") }
}

/// Insert or replace a frontmatter key in markdown text.
fn set_frontmatter(md: &str, key: &str, value: &str) -> String {
    let line = format!("{key}: {}", serde_json::to_string(value).unwrap());
    if let Some((yaml, start, _)) = crate::recipe::split_frontmatter(md) {
        let mut lines: Vec<String> = yaml.lines().filter(|l| !l.starts_with(&format!("{key}:"))).map(str::to_string).collect();
        lines.push(line);
        format!("---\n{}\n---\n{}", lines.join("\n"), &md[start..])
    } else {
        format!("---\n{line}\n---\n\n{md}")
    }
}

fn clean_name(s: &str) -> String {
    let n: String = s.trim().chars().map(|c| if matches!(c, '/' | '\\' | ':') || c.is_control() { '-' } else { c }).collect();
    let n = n.trim_start_matches('.').trim().to_string();
    if n.is_empty() { "Untitled".into() } else { n.chars().take(120).collect() }
}

fn note_path(state: &Book, folder: &str, name: &str) -> Result<VaultPath> {
    let name = clean_name(name);
    let rel = if folder.trim_matches('/').is_empty() { format!("{name}.md") } else { format!("{}/{name}.md", folder.trim_matches('/')) };
    let p = VaultPath::parse(&rel)?;
    if let Some(parent) = p.parent() {
        let dir = VaultPath::parse(parent)?;
        vault::resolve(&state.root, &dir, false)?; // parent chain must be safe
        std::fs::create_dir_all(state.root.join(parent))?;
    }
    Ok(vault::unique(&state.root, &p))
}

/// A file converted from inside the vault moves under attachments/originals, so it stops being its own entry.
fn move_to_originals(state: &Book, p: &str) -> Result<VaultPath> {
    let src = VaultPath::parse(p)?;
    if p.starts_with(&format!("{}/", vault::ORIGINALS)) {
        return Ok(src);
    }
    std::fs::create_dir_all(state.root.join(vault::ORIGINALS))?;
    let dst = vault::unique(&state.root, &VaultPath::parse(&format!("{}/{}", vault::ORIGINALS, src.name()))?);
    std::fs::rename(vault::resolve(&state.root, &src, true)?, vault::resolve(&state.root, &dst, false)?)?;
    Ok(dst)
}

fn save_attachment(state: &Book, name: &str, bytes: &[u8]) -> Result<VaultPath> {
    std::fs::create_dir_all(state.root.join(vault::ORIGINALS))?;
    let p = vault::unique(&state.root, &VaultPath::parse(&format!("{}/{}", vault::ATTACHMENTS, name))?);
    let abs = vault::resolve(&state.root, &p, false)?;
    vault::atomic_write(&abs, bytes)?;
    Ok(p)
}

async fn save(State(s): St, Bk(bk): Bk, caller: Caller, AxPath(job): AxPath<String>, Json(b): Json<SaveBody>) -> Res {
    caller.need(Role::Writer)?;
    let bad = |e: anyhow::Error| err(StatusCode::BAD_REQUEST, format!("{e:#}"));
    let started_in = s.ext.jobs.map.lock().unwrap().get(&job).map(|j| j.book.clone());
    if started_in.is_some_and(|id| id != bk.id) {
        return Err(err(StatusCode::CONFLICT, "this import was started in another cookbook"));
    }
    let path = note_path(&bk, &b.folder, &b.name).map_err(bad)?;
    let mut md = b.markdown.replace("\r\n", "\n");
    let title = crate::recipe::parse(&md).title.unwrap_or_else(|| b.name.clone());
    let slug = slug(&title);

    // images: fetch any not yet cached, save into attachments/
    let wanted: Vec<usize> = b.cover.into_iter().chain(b.images.iter().copied().filter(|i| Some(*i) != b.cover)).collect();
    let mut saved: Vec<(usize, VaultPath)> = vec![];
    for i in wanted {
        let (cand, cached, referer) = {
            let m = s.ext.jobs.map.lock().unwrap();
            let j = m.get(&job).ok_or_else(|| err(StatusCode::NOT_FOUND, "this import expired — start it again"))?;
            (j.images.get(i).cloned(), j.bytes.get(&i).cloned(), j.source_url.clone())
        };
        let (bytes, ext) = match cached {
            Some(c) => c,
            None => {
                let Some(c) = cand else { continue };
                let Ok(u) = fetch::check_url(&c.url) else { continue };
                match fetch::get(&u, referer.as_deref(), 15 * 1024 * 1024, "image/*").await {
                    Ok(f) => match fetch::image_type(&f.bytes) {
                        Some((_, ext)) => (f.bytes, ext),
                        None => continue,
                    },
                    Err(_) => continue,
                }
            }
        };
        let n = saved.len() + 1;
        let name = if n == 1 { format!("{slug}.{ext}") } else { format!("{slug}-{n}.{ext}") };
        let p = save_attachment(&bk, &name, &bytes).map_err(bad)?;
        saved.push((i, p));
    }
    if let Some((_, cover)) = saved.iter().find(|(i, _)| Some(*i) == b.cover) {
        let line = format!("![{}]({})", title.replace([']', '['], ""), md_path(cover.as_str()));
        md = match md.lines().position(|l| l.starts_with("# ")) {
            Some(h) => {
                let mut lines: Vec<&str> = md.lines().collect();
                lines.insert(h + 1, "");
                lines.insert(h + 2, &line);
                lines.join("\n") + "\n"
            }
            None => format!("{line}\n\n{md}"),
        };
    }
    let others: Vec<String> = saved.iter().filter(|(i, _)| Some(*i) != b.cover).map(|(_, p)| format!("![]({})", md_path(p.as_str()))).collect();
    if !others.is_empty() {
        md = format!("{}\n\n## Photos\n\n{}\n", md.trim_end(), others.join("\n\n"));
    }

    // originals are always kept next to the recipe
    let (original, original_path) = {
        let mut m = s.ext.jobs.map.lock().unwrap();
        m.get_mut(&job).map(|j| (j.original.take(), j.original_path.clone())).unwrap_or((None, None))
    };
    if let Some((name, bytes)) = original {
        let p = save_attachment(&bk, &format!("originals/{}", clean_name(&name)), &bytes).map_err(bad)?;
        md = set_frontmatter(&md, "original", &format!("/{}", p.as_str()));
    } else if let Some(p) = original_path {
        let p = move_to_originals(&bk, &p).map_err(bad)?;
        md = set_frontmatter(&md, "original", &format!("/{}", p.as_str()));
    }

    let abs = vault::resolve(&bk.root, &path, false).map_err(bad)?;
    vault::atomic_write(&abs, md.as_bytes()).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    s.ext.jobs.map.lock().unwrap().remove(&job);
    let _ = tokio::task::spawn_blocking(move || bk.rescan()).await;
    Ok(Json(json!({ "path": path })).into_response())
}

// ---------- files ----------

/// PDF text with a panic guard (pdf parsers can panic on odd files) and a size cap.
pub fn pdf_text(bytes: &[u8]) -> Option<String> {
    if bytes.len() > 25 * 1024 * 1024 {
        return None;
    }
    let b = bytes.to_vec();
    std::panic::catch_unwind(move || pdf_extract::extract_text_from_mem(&b).ok())
        .ok()
        .flatten()
        .map(|t| t.replace('\u{0}', ""))
        .filter(|t| t.trim().len() > 20)
}

async fn pdf_text_async(bytes: Vec<u8>) -> Option<String> {
    let h = tokio::task::spawn_blocking(move || pdf_text(&bytes));
    tokio::time::timeout(Duration::from_secs(30), h).await.ok().and_then(Result::ok).flatten()
}

fn textutil_html(bytes: &[u8], ext: &str) -> Result<String> {
    let dir = std::env::temp_dir().join(format!("recipes-import-{}", crate::auth::random_token()[..8].to_string()));
    std::fs::create_dir_all(&dir)?;
    let f = dir.join(format!("in.{ext}"));
    std::fs::write(&f, bytes)?;
    let out = std::process::Command::new("/usr/bin/textutil").args(["-convert", "html", "-stdout"]).arg(&f).output();
    let _ = std::fs::remove_dir_all(&dir);
    let out = out?;
    if !out.status.success() {
        return Err(anyhow!("macOS could not read that document"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[derive(Default)]
struct Upload {
    name: String,
    bytes: Vec<u8>,
    /// the file is already in the vault (converted from its page): it isn't copied, it moves on save
    vault_path: String,
    mode: String,
    html: Option<String>,
    folder: String,
    title: String,
    tags: String,
}

async fn read_upload(mut mp: Multipart) -> Result<Upload> {
    let mut u = Upload::default();
    while let Some(f) = mp.next_field().await? {
        match f.name().unwrap_or("") {
            "file" => {
                u.name = f.file_name().unwrap_or("document").to_string();
                u.bytes = f.bytes().await?.to_vec();
            }
            "mode" => u.mode = f.text().await?,
            "html" => u.html = Some(f.text().await?),
            "folder" => u.folder = f.text().await?,
            "title" => u.title = f.text().await?,
            "tags" => u.tags = f.text().await?,
            "vault_path" => u.vault_path = f.text().await?,
            _ => {}
        }
    }
    if u.bytes.is_empty() {
        return Err(anyhow!("no file received"));
    }
    Ok(u)
}

fn ext_of(name: &str) -> String {
    name.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default()
}

async fn import_file(State(s): St, Bk(bk): Bk, caller: Caller, mp: Multipart) -> Res {
    caller.need(Role::Writer)?;
    let bad = |e: anyhow::Error| err(StatusCode::BAD_REQUEST, format!("{e:#}"));
    let u = read_upload(mp).await.map_err(bad)?;
    let ext = ext_of(&u.name);
    let stem = u.name.rsplit_once('.').map_or(u.name.as_str(), |(s, _)| s).to_string();
    if ext == "docx" && u.mode != "keep" && u.html.is_none() {
        return Err(err(StatusCode::BAD_REQUEST, "missing converted document"));
    }

    if u.mode == "keep" {
        // view-only recipe: the original file plus a small note that points at it
        let is_img = fetch::image_type(&u.bytes).is_some();
        if ext != "pdf" && !is_img {
            return Err(err(StatusCode::BAD_REQUEST, "only PDFs and photos can be kept as view-only recipes"));
        }
        let title = if u.title.trim().is_empty() { stem.clone() } else { u.title.trim().to_string() };
        let path = note_path(&bk, &u.folder, &title).map_err(bad)?;
        let orig = save_attachment(&bk, &format!("originals/{}", clean_name(&u.name)), &u.bytes).map_err(bad)?;
        let tags: Vec<String> = u.tags.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
        let mut md = String::from("---\n");
        if !tags.is_empty() {
            md.push_str(&format!("tags: [{}]\n", tags.iter().map(|t| serde_json::to_string(t).unwrap()).collect::<Vec<_>>().join(", ")));
        }
        md.push_str(&format!("original: {}\n---\n\n# {title}\n\n", serde_json::to_string(&format!("/{}", orig.as_str())).unwrap()));
        if is_img {
            md.push_str(&format!("![{title}]({})\n", md_path(orig.as_str())));
        } else {
            md.push_str(&format!("[{}]({})\n", orig.name(), md_path(orig.as_str())));
        }
        let abs = vault::resolve(&bk.root, &path, false).map_err(bad)?;
        vault::atomic_write(&abs, md.as_bytes()).map_err(bad)?;
        let _ = tokio::task::spawn_blocking(move || bk.rescan()).await;
        return Ok(Json(json!({ "path": path })).into_response());
    }

    if !FILE_EXTS.contains(&ext.as_str()) {
        return Err(err(StatusCode::UNSUPPORTED_MEDIA_TYPE, "supported files: PDF, Word (.docx/.doc), RTF, saved web pages (.html, .webarchive, .mhtml), text and Markdown"));
    }
    let in_vault = if u.vault_path.is_empty() {
        None
    } else {
        let p = VaultPath::parse(&u.vault_path).map_err(bad)?;
        vault::resolve(&bk.root, &p, true).map_err(|e| err(StatusCode::NOT_FOUND, e))?;
        Some(p.as_str().to_string())
    };
    let id = spawn(&s, &bk, Job::new(&bk, None, in_vault.clone()), move |log| async move {
        log.step("file", format!("{} ({} KB)", u.name, u.bytes.len() / 1024), true);
        let (d, bytes) = from_file(&u.name, &ext, &u.bytes, u.html.clone(), &log).await?;
        // every converted file is kept; pasted text is named after its recipe
        let name = if u.name == "Pasted text.txt" && !d.title.is_empty() { format!("{}.txt", d.title) } else { u.name };
        let original = in_vault.is_none().then(|| (name.clone(), u.bytes));
        Ok(Prepared { draft: d, bytes, original_name: Some(name), original, via: None })
    });
    started(id)
}

/// The files the importer reads.
const FILE_EXTS: [&str; 15] = ["pdf", "docx", "doc", "rtf", "odt", "wordml", "html", "htm", "webarchive", "mhtml", "mht", "txt", "md", "markdown", "text"];

/// A file into a draft, with the pictures embedded in it (by candidate index). `html`: a .docx the
/// browser already converted (mammoth keeps more than macOS does).
async fn from_file(name: &str, ext: &str, bytes: &[u8], html: Option<String>, log: &Log) -> Result<(extract::Draft, HashMap<usize, (Vec<u8>, &'static str)>), Fail> {
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s).to_string();
    let mut embedded: Vec<(String, Vec<u8>)> = vec![];
    let draft = match ext {
        "pdf" => {
            let text = pdf_text_async(bytes.to_vec())
                .await
                .ok_or("No text could be read from this PDF (it may be a scan). Keep it as a view-only PDF instead.")?;
            log.step("pdf-text", format!("{} characters", text.chars().count()), true);
            let md = extract::tidy_text(&text);
            draft(md, text)
        }
        "docx" if html.is_some() => {
            let html = html.unwrap_or_default();
            let (md, imgs) = extract::from_document_html(&html, &stem);
            log.step("docx", format!("{} characters of HTML from Word, {} embedded picture(s)", html.len(), imgs.len()), true);
            embedded = imgs;
            draft(md, extract::clean(&html))
        }
        "html" | "htm" | "webarchive" | "mhtml" | "mht" => {
            let (html, from) = match ext {
                "html" | "htm" => {
                    let h = String::from_utf8_lossy(bytes).into_owned();
                    let a = extract::page_address(&h);
                    (h, a)
                }
                _ => extract::saved_page(bytes, ext).ok_or("This saved page can't be read. Save it again, or as “Page Source” or “Web Page, HTML only”.")?,
            };
            // read as the page it was saved from, so its address is the recipe's source
            match from.and_then(|a| fetch::check_url(&a).ok()) {
                Some(u) => {
                    log.step("saved-page", format!("saved from {u}"), true);
                    log.set_source(&u);
                    read(&u, &html, None, log).await?
                }
                None => tokio::task::spawn_blocking(move || extract::from_html(&html, None, None)).await.map_err(|e| e.to_string())?,
            }
        }
        "txt" | "md" | "markdown" | "text" => {
            let t = String::from_utf8_lossy(bytes).into_owned();
            let structured = t.contains("\n## ") || t.starts_with("# ");
            log.step("text", if structured { "already Markdown with headings; kept as is" } else { "plain text; headings and bullets added" }, true);
            let md = if structured { t.clone() } else { extract::tidy_text(&t) };
            draft(md, t)
        }
        _ => {
            let (b, e) = (bytes.to_vec(), ext.to_string());
            let html = tokio::task::spawn_blocking(move || textutil_html(&b, &e)).await.map_err(|e| e.to_string())?.map_err(|e| format!("{e:#}"))?;
            let (md, imgs) = extract::from_document_html(&html, &stem);
            log.step("textutil", format!("macOS converted the document ({} characters, {} picture(s))", html.len(), imgs.len()), true);
            embedded = imgs;
            draft(md, extract::clean(&html))
        }
    };
    let mut d = draft;
    let mut found = HashMap::new();
    for (mime, b) in embedded {
        if let Some((_, ext)) = fetch::image_type(&b) {
            found.insert(d.images.len(), (b, ext));
            d.images.push(Candidate { url: String::new(), alt: mime, kind: "document".into(), step: None });
        }
    }
    Ok((d, found))
}

fn draft(markdown: String, source_text: String) -> extract::Draft {
    let title = crate::recipe::parse(&markdown).title.unwrap_or_default();
    extract::Draft { title, markdown, source_text, images: vec![], method: "document".into(), trace: vec![], json: None }
}

#[derive(Deserialize)]
struct FromVault {
    path: String,
}

/// "Convert to editable recipe" for a PDF already in the vault: on save it moves under attachments/originals.
async fn import_from_vault(State(s): St, Bk(bk): Bk, caller: Caller, Json(b): Json<FromVault>) -> Res {
    caller.need(Role::Writer)?;
    let p = VaultPath::parse(&b.path).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let abs = vault::resolve(&bk.root, &p, true).map_err(|e| err(StatusCode::NOT_FOUND, e))?;
    if p.ext() != "pdf" {
        return Err(err(StatusCode::BAD_REQUEST, "only PDFs can be converted"));
    }
    let bytes = tokio::fs::read(&abs).await.map_err(|e| err(StatusCode::NOT_FOUND, e))?;
    let name = p.name().to_string();
    let id = spawn(&s, &bk, Job::new(&bk, None, Some(p.as_str().to_string())), move |log| async move {
        let text = pdf_text_async(bytes).await.ok_or("No text could be read from this PDF (it may be a scan).")?;
        log.step("pdf-text", format!("{} characters", text.chars().count()), true);
        Ok(Prepared { original_name: Some(name), ..draft(extract::tidy_text(&text), text).into() })
    });
    started(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_normalisation() {
        assert_eq!(normalize_url("https://www.Example.com/r/pie/?utm_source=x&gclid=1#c"), "example.com/r/pie");
        assert_eq!(normalize_url("https://example.com/r?id=4&utm_medium=y"), "example.com/r?id=4");
    }

    #[test]
    fn issue_checks() {
        let good = "# Pie\n\n## Ingredients\n\n- 1 cup flour\n- 2 eggs\n\n## Directions\n\n1. Mix.\n2. Bake.\n";
        assert!(issues(good).iter().all(|i| i.level != "warn"), "{:?}", issues(good).iter().map(|i| &i.message).collect::<Vec<_>>());
        let bad = "Some text\n\n<div>Jump to Recipe</div>\n";
        let msgs: Vec<String> = issues(bad).into_iter().map(|i| i.message).collect();
        assert!(msgs.iter().any(|m| m.contains("No title")));
        assert!(msgs.iter().any(|m| m.contains("No ingredient list")));
        assert!(msgs.iter().any(|m| m.contains("web-page code")));
        assert!(msgs.iter().any(|m| m.contains("clutter")));
    }

    fn d(method: &str, markdown: &str, text_len: usize) -> extract::Draft {
        extract::Draft { title: "T".into(), markdown: markdown.into(), source_text: "x".repeat(text_len), images: vec![], method: method.into(), trace: vec![], json: None }
    }

    #[test]
    fn drafts_are_judged_by_their_recipe() {
        let full = "# T\n\n## Ingredients\n\n- 1 cup flour\n- 2 eggs\n\n## Directions\n\n1. Mix.\n2. Bake.\n";
        let stub = "# T\n\nA recipe card with nothing in it.\n";
        assert!(usable(&d("json-ld", full, 0)));
        // recipe data without ingredients (a stub) is not enough to stop looking
        assert!(!usable(&d("json-ld", stub, 0)));
        // the page's own sections are good, but a route with recipe data may still do better
        assert!(!usable(&d("sections", full, 0)));
        assert!(!usable(&d("page", full, 0)));
        // a short page is something in front of the page (a check, a sign-in), not the page
        assert!(!substantial(&d("page", stub, 300)));
        assert!(substantial(&d("page", stub, 5000)));
        assert!(substantial(&d("json-ld", full, 0)));
        // the HTML is kept when a page without recipe data came by another route than a download
        let html = "<html>page</html>".to_string();
        let p = Seen { d: d("page", stub, 0), html: html.clone(), route: "archive", date: Some("1 May 2026".into()) }.prepared();
        assert_eq!(p.original_name.as_deref(), Some("T.html"));
        assert_eq!(p.via, Some(json!({ "route": "archive", "date": "1 May 2026" })));
        let p = Seen { d: d("page", stub, 0), html, route: "http", date: None }.prepared();
        assert!(p.original.is_none() && p.via.is_none());
    }

    #[test]
    fn addresses_that_are_files() {
        let f = |ct: &str, path: &str, bytes: &[u8]| fetch::Fetched { url: url::Url::parse(&format!("https://x.com{path}")).unwrap(), content_type: ct.into(), bytes: bytes.to_vec(), client: "app" };
        assert_eq!(file_ext(&f("text/html; charset=utf-8", "/pie", b"<html>")), None);
        assert_eq!(file_ext(&f("application/pdf", "/pie", b"x")).as_deref(), Some("pdf"));
        assert_eq!(file_ext(&f("application/octet-stream", "/pie.pdf", b"%PDF-1.7")).as_deref(), Some("pdf"));
        assert_eq!(file_ext(&f("binary/octet-stream", "/card.docx", b"PK")).as_deref(), Some("docx"));
        assert_eq!(file_ext(&f("", "/page.html", b"<html>")), None);
        assert_eq!(file_ext(&f("text/plain", "/r.txt", b"Pie")).as_deref(), Some("txt"));
        assert_eq!(file_ext(&f("image/jpeg", "/pie.jpg", b"\xff\xd8")), None);
    }

    #[test]
    fn frontmatter_insert() {
        assert_eq!(set_frontmatter("# T\n", "original", "/a b.pdf"), "---\noriginal: \"/a b.pdf\"\n---\n\n# T\n");
        assert_eq!(set_frontmatter("---\nyield: 2\n---\n# T\n", "original", "/x.pdf"), "---\nyield: 2\noriginal: \"/x.pdf\"\n---\n# T\n");
    }
}
