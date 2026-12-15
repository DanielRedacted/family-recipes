//! The import browser: the importer's way of reading a recipe page that turns downloads away or
//! builds its recipe with scripts. A window of its own loads the page in WebKit, hidden, and hands
//! back the HTML once the page holds recipe data or has settled. With `person`, the window is shown
//! with a bar asking someone to do what the site wants (sign in, tick a box) and press Import.
//!
//! The page can't reach the app: the app registers no commands and grants no capabilities, so a
//! loaded page has no IPC. The app reads the page by evaluating a script in it, and the page's
//! "Import this page" button only sets a flag that script reads.

use recipes_core::fetch;
use recipes_core::server::Captured;
use std::sync::mpsc;
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, Instant};
use tauri::utils::config::BackgroundThrottlingPolicy;
use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

pub const LABEL: &str = "import";

/// The knobs: how long a hidden page may take, how long a person has, how often the page is checked.
const HIDDEN_LIMIT: Duration = Duration::from_secs(25);
const PERSON_LIMIT: Duration = Duration::from_secs(600);
const TICK: Duration = Duration::from_millis(400);

/// One import browser at a time.
static BUSY: Mutex<()> = Mutex::new(());

/// Its own website data, apart from the app's window: sign-ins and passed checks last between imports.
/// (macOS 14 and later; earlier versions share the app's.)
const STORE: [u8; 16] = *b"recipes-importer";

pub fn page(app: &AppHandle, url: &str, person: bool) -> Result<Captured, String> {
    let waited = Instant::now();
    let _one = loop {
        match BUSY.try_lock() {
            Ok(g) => break g,
            Err(TryLockError::Poisoned(p)) => break p.into_inner(),
            Err(TryLockError::WouldBlock) if waited.elapsed() < Duration::from_secs(30) => std::thread::sleep(Duration::from_millis(250)),
            Err(TryLockError::WouldBlock) => return Err("the import browser is busy with another page".into()),
        }
    };
    if let Some(old) = app.get_webview_window(LABEL) {
        let _ = old.destroy();
    }
    let target: tauri::Url = url.parse().map_err(|_| "that doesn't look like a web address".to_string())?;
    let mut b = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::External(target))
        .title(if person { "Import a recipe" } else { "Reading a recipe" })
        .inner_size(1040.0, 820.0)
        .visible(person)
        .focused(person)
        .data_store_identifier(STORE)
        // ponytail: a hidden page on macOS 12 and 13 may be throttled; there, a site's check that needs
        // the page to keep running ends in the person route. Move the window off-screen if that's common.
        .background_throttling(BackgroundThrottlingPolicy::Disabled)
        .on_navigation(|u| allowed(u))
        // sign-in pop-ups and new tabs stay closed: the page itself carries on in this window
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .on_download(|_, _| false);
    if person {
        b = b.initialization_script(BAR);
    }
    let w = b.build().map_err(|e| format!("the import browser didn't open: {e}"))?;
    if person {
        let _ = w.set_focus();
    }
    let result = watch(app, &w, person);
    let _ = w.destroy();
    result
}

/// Public web addresses only, as for the importer's downloads.
fn allowed(u: &tauri::Url) -> bool {
    let local = u.host_str().is_some_and(|h| h == "localhost" || h.ends_with(".localhost") || h.ends_with(".local"));
    !local && fetch::check_url(u.as_str()).is_ok()
}

fn watch(app: &AppHandle, w: &WebviewWindow, person: bool) -> Result<Captured, String> {
    let limit = if person { PERSON_LIMIT } else { HIDDEN_LIMIT };
    let began = Instant::now();
    loop {
        std::thread::sleep(TICK);
        if app.get_webview_window(LABEL).is_none() {
            return Err("the import window was closed".into());
        }
        let late = began.elapsed() >= limit;
        if late && person {
            return Err("nobody pressed Import this page in time".into());
        }
        let mode = if late { "force" } else if person { "person" } else { "hidden" };
        let (tx, rx) = mpsc::channel();
        w.eval_with_callback(CAPTURE.replace("__MODE__", mode), move |r| {
            let _ = tx.send(r);
        })
        .map_err(|e| e.to_string())?;
        // a page still busy loading may not answer this time: ask again next tick
        let Ok(raw) = rx.recv_timeout(Duration::from_secs(5)) else {
            if late {
                return Err("the page didn't finish loading".into());
            }
            continue;
        };
        // the script returns a string, which arrives JSON-encoded
        let answer: String = serde_json::from_str(&raw).unwrap_or_default();
        if answer.is_empty() {
            if late {
                return Err("the page didn't finish loading".into());
            }
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(&answer).map_err(|e| e.to_string())?;
        if v["cancel"] == true {
            return Err("cancelled in the import window".into());
        }
        let json = Some(v["json"].clone()).filter(|j| j.is_object());
        return Ok(Captured { url: v["url"].as_str().unwrap_or_default().to_string(), html: v["html"].as_str().unwrap_or_default().to_string(), json });
    }
}

/// Answers '' until the page is ready, then JSON: {url, html, json}. Ready: the page holds recipe data
/// the importer reads (and, for a WP Recipe Maker card, its full recipe has been fetched from inside
/// the page); or, hidden, the page has settled with real content; or a person pressed Import. It
/// never looks for any particular site's "checking your browser" page: such a page simply has no
/// recipe and little text, so it is waited out.
const CAPTURE: &str = r#"(() => {
  const mode = '__MODE__';
  const w = window, d = document;
  const st = w.__recipesImport = w.__recipesImport || {};
  if (st.cancel) return JSON.stringify({ cancel: true });
  const ld = [...d.querySelectorAll('script[type="application/ld+json"]')].some((s) => /"@type"\s*:\s*(\[[^\]]*)?"Recipe"/.test(s.textContent || ''));
  const card = d.querySelector('[id^="wprm-recipe-container-"]');
  const recipe = ld || !!card || !!d.querySelector('[itemtype*="schema.org/Recipe"]');
  if (card && st.wprm === undefined) {
    st.wprm = null;
    const id = card.id.replace('wprm-recipe-container-', '');
    fetch('/wp-json/wp/v2/wprm_recipe/' + id, { credentials: 'include' })
      .then((r) => (r.ok ? r.json() : false), () => false)
      .then((j) => { st.wprm = j || false; }, () => { st.wprm = false; });
  }
  const fetched = !card || st.wprm !== null;
  // recipe data in <head> arrives long before the rest: never take a document still being parsed
  const parsed = d.readyState !== 'loading';
  const complete = d.readyState === 'complete';
  if (complete && !st.settled) st.settled = Date.now();
  const quiet = !!st.settled && Date.now() - st.settled > 1500;
  const text = ((d.body && d.body.innerText) || '').length;
  const go = mode === 'force' || st.asked
    || (recipe && fetched && (mode === 'hidden' ? parsed : complete))
    || (mode === 'hidden' && quiet && text >= 1500);
  if (!go || !parsed || !d.documentElement) return '';
  const bar = d.getElementById('__recipes_bar');
  if (bar) bar.remove();
  return JSON.stringify({ url: location.href, html: d.documentElement.outerHTML, json: st.wprm || null });
})()"#;

/// The bar shown in the import window (each page it loads). Colours: DESIGN.md's text and accent.
const BAR: &str = r#"(() => {
  const add = () => {
    if (!document.body || document.getElementById('__recipes_bar')) return;
    const st = window.__recipesImport = window.__recipesImport || {};
    const bar = document.createElement('div');
    bar.id = '__recipes_bar';
    bar.setAttribute('role', 'region');
    bar.setAttribute('aria-label', 'Recipes');
    bar.style.cssText = 'all:initial;position:fixed;left:0;right:0;bottom:0;z-index:2147483647;display:flex;gap:12px;align-items:center;justify-content:center;flex-wrap:wrap;padding:12px 16px;background:#1b1a22;color:#fff;font:15px/1.4 -apple-system,system-ui,sans-serif;box-shadow:0 -2px 12px rgba(0,0,0,.3)';
    const say = document.createElement('span');
    say.style.cssText = 'all:initial;color:#fff;font:inherit;max-width:640px';
    say.textContent = 'Recipes couldn’t read this page by itself. Do what the site asks, open the recipe, then press Import this page.';
    const btn = (label, main, onclick) => {
      const b = document.createElement('button');
      b.type = 'button';
      b.textContent = label;
      b.style.cssText = 'all:initial;cursor:pointer;font:600 15px -apple-system,system-ui,sans-serif;padding:8px 16px;border-radius:8px;' + (main ? 'background:#7a52cc;color:#fff' : 'background:transparent;color:#fff;box-shadow:inset 0 0 0 1px rgba(255,255,255,.5)');
      b.addEventListener('click', onclick);
      return b;
    };
    const go = btn('Import this page', true, () => { st.asked = true; go.textContent = 'Importing…'; });
    const stop = btn('Cancel', false, () => { st.cancel = true; });
    bar.append(say, go, stop);
    document.body.appendChild(bar);
  };
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', add);
  else add();
  setInterval(add, 1000); // pages that rebuild their body
})();"#;
