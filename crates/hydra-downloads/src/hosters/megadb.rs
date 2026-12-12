//! Fork: MegaDB hoster (port of the Electron fork's megadb.ts).
//!
//! The page is opened in a hidden browser page (profile `persist:megadb`),
//! its "Free Download" / "Download Now" buttons are clicked from a script,
//! and the direct link is taken from the page's links or caught when the
//! page navigates to it or starts downloading it (cancelled, never fetched
//! by the page). A resolved link is reused for 6 hours while a 1-byte range
//! request still gets the file: MegaDB shows a wait/limit page on a second
//! free-download flow soon after the first, so a paused download could not
//! resume otherwise. Bot checks (Cloudflare, captchas) are never automated:
//! one fails the resolve.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::browser::{self, Browser};
use super::{Context, Resolved};
use crate::errors::{DlError, DlResult, key};

/// The profile partition of the hidden MegaDB page.
pub const PARTITION: &str = "persist:megadb";
/// MegaDB CDN links only serve requests coming from SteamRIP.
const REFERER: &str = "https://steamrip.com/";
const PAGE_HOSTS: [&str; 2] = ["megadb.net", "megadb.xyz"];

const TIMEOUT: Duration = Duration::from_secs(60);
/// How often the page is read.
const TICK: Duration = Duration::from_millis(700);
/// The wait before the same button is clicked again.
const CLICK_GAP: Duration = Duration::from_millis(1500);
/// "Free Download" changes the page: a longer wait before clicking again.
const FREE_CLICK_GAP: Duration = Duration::from_millis(4000);
/// With no button to click for this long, the page's buttons are logged.
const DIAG_AFTER: Duration = Duration::from_secs(10);
const RESOLVED_URL_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

fn failed() -> DlError {
    DlError::msg(key::MEGADB_RESOLVE_FAILED)
}

fn host_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()?
        .host_str()
        .map(|h| h.to_ascii_lowercase())
}

fn matches_host(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// Whether `url` is a MegaDB link (megadb.net, megadb.xyz or a subdomain).
pub fn is_supported_host(url: &str) -> bool {
    host_of(url).is_some_and(|host| PAGE_HOSTS.iter().any(|d| matches_host(&host, d)))
}

/// A MegaDB page (not a file server): megadb.net / www.megadb.net / …
fn is_page_host(host: &str) -> bool {
    PAGE_HOSTS
        .iter()
        .any(|d| host == *d || host == format!("www.{d}"))
}

fn is_asset(lower: &str) -> bool {
    [".css", ".js", ".png", ".jpg", ".woff"]
        .iter()
        .any(|ext| lower.contains(ext))
}

fn path_has_ext(lower: &str, exts: &[&str]) -> bool {
    let path = lower.split(['?', '#']).next().unwrap_or(lower);
    exts.iter().any(|ext| path.ends_with(ext))
}

/// A .torrent link: MegaDB then only offers a torrent, not the file.
pub fn is_torrent_link(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    !is_asset(&lower) && lower.contains(".torrent")
}

/// Whether `url` is the file itself rather than a page.
pub fn is_direct_download_link(url: &str) -> bool {
    if url.is_empty() || is_torrent_link(url) {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    if is_asset(&lower) {
        return false;
    }
    if lower.contains("download_token=") {
        return true;
    }
    let Some(host) = host_of(url) else {
        return false;
    };
    // the page itself may end in the file's name (…/id/Game.rar)
    if is_page_host(&host) || matches_host(&host, "steamrip.com") {
        return false;
    }
    if path_has_ext(&lower, &[".rar", ".zip", ".7z", ".bin", ".iso", ".exe", ".tar", ".gz"]) {
        return true;
    }
    // fs1.megadb.net, cdn.megadb.xyz, …
    host.split('.').next().is_some_and(|label| {
        let digits = label.trim_start_matches("fs").trim_start_matches("cdn");
        (label.starts_with("fs") || label.starts_with("cdn"))
            && digits.chars().all(|c| c.is_ascii_digit())
    }) && PAGE_HOSTS.iter().any(|d| host.ends_with(&format!(".{d}")))
}

/// The page to open: SteamRIP-wrapped links unwrapped, always https on
/// megadb.net.
pub fn page_url(uri: &str) -> Option<String> {
    let mut clean = uri.trim();
    if clean.contains("steamrip.com/http") {
        clean = clean.rsplit("steamrip.com/").next().unwrap_or(clean);
    }
    let mut url = reqwest::Url::parse(clean).ok()?;
    if url.host_str().is_some_and(|h| h.contains("steamrip.com")) {
        return Some(url.to_string());
    }
    url.set_scheme("https").ok()?;
    url.set_host(Some("megadb.net")).ok()?;
    Some(url.to_string())
}

/// A link for the logs: signed query strings are dropped.
pub fn redact(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(parsed) => format!(
            "{}://{}{}",
            parsed.scheme(),
            parsed.host_str().unwrap_or_default(),
            parsed.path()
        ),
        Err(_) => "<invalid url>".into(),
    }
}

fn strip_hash(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

fn resolved(url: String) -> Resolved {
    Resolved {
        url,
        headers: vec![("Referer".into(), REFERER.into())],
    }
}

// --- cache -----------------------------------------------------------------

fn cache() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// One resolve per link at a time: a second caller waits and reuses it.
fn in_flight() -> &'static Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>> {
    static IN_FLIGHT: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// One hidden page serves every link, so resolves run one at a time.
fn page_queue() -> &'static tokio::sync::Mutex<()> {
    static QUEUE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    QUEUE.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn cached(uri: &str) -> Option<String> {
    let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
    match cache.get(uri) {
        Some((url, at)) if at.elapsed() < RESOLVED_URL_TTL => Some(url.clone()),
        Some(_) => {
            cache.remove(uri);
            None
        }
        None => None,
    }
}

/// Forgets the resolved link of `uri` (e.g. after the server refused it).
pub fn invalidate_cached_url(uri: &str) {
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(uri.trim());
}

/// Whether a resolved link still serves the file (not an HTML page).
async fn still_valid(url: &str) -> bool {
    let response = super::client()
        .get(url)
        .header("Range", "bytes=0-0")
        .header("Referer", REFERER)
        .timeout(PROBE_TIMEOUT)
        .send()
        .await;
    let Ok(response) = response else {
        return false;
    };
    let html = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.to_ascii_lowercase().contains("text/html"));
    matches!(response.status().as_u16(), 200 | 206) && !html
}

/// The direct link of a MegaDB page link.
pub async fn resolve(_ctx: &Context, uri: &str) -> DlResult<Resolved> {
    let raw = uri.trim().to_string();
    if is_torrent_link(&raw) {
        log::warn!("[MegaDB] The link is a torrent; try another hoster.");
        return Err(failed());
    }
    if is_direct_download_link(&raw) {
        return Ok(resolved(raw));
    }

    let turn = in_flight()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(raw.clone())
        .or_default()
        .clone();
    let result = {
        let _guard = turn.lock().await;
        resolve_once(&raw).await
    };
    {
        let mut map = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        // the map's handle and ours: nobody else waits
        if Arc::strong_count(&turn) <= 2 {
            map.remove(&raw);
        }
    }
    result.map(resolved)
}

async fn resolve_once(raw: &str) -> DlResult<String> {
    if let Some(url) = cached(raw) {
        if still_valid(&url).await {
            log::info!("[MegaDB] Reusing the link resolved earlier.");
            return Ok(url);
        }
        log::info!("[MegaDB] The cached link no longer works; resolving again.");
        invalidate_cached_url(raw);
    }
    let page = page_url(raw).ok_or_else(|| {
        log::warn!("[MegaDB] Invalid MegaDB URL.");
        failed()
    })?;
    let page_browser = browser::browser(PARTITION).ok_or_else(|| {
        log::error!("[MegaDB] No hidden browser page on this platform.");
        failed()
    })?;
    let url = {
        let _turn = page_queue().lock().await;
        let result = resolve_with_browser(page_browser.as_ref(), &page).await;
        // a fresh page every time: a failed one may hold a wait page
        page_browser.close();
        result?
    };
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(raw.to_string(), (url.clone(), Instant::now()));
    Ok(url)
}

// --- the page --------------------------------------------------------------

#[derive(Deserialize, Default)]
struct Probe {
    #[serde(default)]
    challenge: bool,
    #[serde(default)]
    links: Vec<String>,
    target: Option<Target>,
}

#[derive(Deserialize)]
struct Target {
    kind: String,
    text: String,
    #[serde(default)]
    covered: bool,
}

/// Reads the page: a bot check, file links in it, and the button to click
/// next (kept in `window.__hydraMegaDbTarget` for [`CLICK_SCRIPT`]).
const PROBE_SCRIPT: &str = r#"(() => {
  try {
    if (!document.body || document.readyState === "loading") return null;

    const title = String(document.title || "").toLowerCase();
    if (title.includes("just a moment") || title.includes("attention required") ||
        document.querySelector('#challenge-form, #challenge-stage, iframe[src*="challenges.cloudflare.com"], .cf-turnstile, .g-recaptcha:not([data-size="invisible"]), .h-captcha, iframe[src*="hcaptcha.com"]'))
      return { challenge: true, links: [], target: null };

    const norm = (s) => String(s || "").replace(/\s+/g, " ").trim().toLowerCase();
    const textOf = (el) => norm(el.innerText || el.value || el.textContent);
    const area = (el) => { const r = el.getBoundingClientRect(); return r.width * r.height; };
    const short = (el, max) => { const t = textOf(el); return t.length > 0 && t.length <= max; };

    const shown = (el) => {
      if (!el || !el.isConnected) return false;
      const r = el.getBoundingClientRect();
      if (r.width < 4 || r.height < 4) return false;
      if (typeof el.checkVisibility === "function") {
        if (!el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) return false;
      } else {
        const cs = getComputedStyle(el);
        if (cs.display === "none" || cs.visibility === "hidden" || cs.opacity === "0") return false;
      }
      return getComputedStyle(el).pointerEvents !== "none";
    };

    const enabled = (el) =>
      !el.disabled && el.getAttribute("aria-disabled") !== "true" && !el.classList.contains("disabled");

    const pick = (list) => {
      const all = Array.from(new Set(list));
      const leaf = all.filter((el) => !all.some((o) => o !== el && el.contains(o)));
      const ok = leaf.filter((el) => shown(el) && enabled(el)).sort((a, b) => area(b) - area(a));
      return ok[0] || null;
    };

    const describe = (kind, el) => {
      const r0 = el.getBoundingClientRect();
      if (r0.top < 0 || r0.left < 0 || r0.bottom > innerHeight || r0.right > innerWidth)
        el.scrollIntoView({ block: "center", inline: "center" });
      const r = el.getBoundingClientRect();
      const x = Math.min(Math.max(r.left + r.width / 2, 1), innerWidth - 1);
      const y = Math.min(Math.max(r.top + r.height / 2, 1), innerHeight - 1);
      const top = document.elementFromPoint(x, y);
      window.__hydraMegaDbTarget = el;
      return { kind: kind, text: textOf(el).slice(0, 40), covered: !!top && !el.contains(top) };
    };

    const links = [];
    const exts = [".rar", ".zip", ".7z", ".torrent"];
    const here = location.href.split("#")[0];
    for (const a of document.querySelectorAll("a[href]")) {
      const href = (a.href || "").split("#")[0];
      if (!href || href === here || href.startsWith("javascript:")) continue;
      const path = href.split("?")[0].toLowerCase();
      if (href.includes("download_token=") || exts.some((e) => path.endsWith(e))) {
        links.push(href);
        if (links.length >= 10) break;
      }
    }

    const all = Array.from(document.querySelectorAll(
      'a, button, input[type="submit"], input[type="button"], [role="button"], .btn, div[id*="download"]'
    ));
    const exact = ["download", "download file", "download link", "click here to download", "start download", "direct download"];

    const rules = [
      ["download", () => all.filter((e) => short(e, 40) && textOf(e).includes("download now"))],
      ["free", () => [].concat(
        Array.from(document.querySelectorAll('input[name="method_free"], button[name="method_free"], input[value*="Free"]')),
        all.filter((e) => short(e, 40) && textOf(e).includes("free download"))
      )],
      ["download", () => all.filter((e) => exact.includes(textOf(e)) && !e.closest("nav, header, footer"))],
      ["download", () => Array.from(document.querySelectorAll(
        '#btn_download, #downloadbtn, .download-btn, form[name="F1"] button, form[name="F1"] input[type="submit"]'
      )).filter((e) => !textOf(e).includes("premium"))],
    ];

    for (const rule of rules) {
      const el = pick(rule[1]());
      if (el) return { links: links, target: describe(rule[0], el) };
    }
    window.__hydraMegaDbTarget = null;
    return { links: links, target: null };
  } catch (e) {
    return null;
  }
})()"#;

/// Clicks the button [`PROBE_SCRIPT`] chose. `click()` reaches the button
/// itself even under an ad layer, and submits its form.
const CLICK_SCRIPT: &str = r#"(() => {
  const el = window.__hydraMegaDbTarget;
  if (!el || !el.isConnected) return false;
  const r = el.getBoundingClientRect();
  const o = { bubbles: true, cancelable: true, view: window, button: 0,
              clientX: r.left + r.width / 2, clientY: r.top + r.height / 2 };
  try {
    el.dispatchEvent(new PointerEvent("pointerdown", o));
    el.dispatchEvent(new MouseEvent("mousedown", o));
    el.dispatchEvent(new PointerEvent("pointerup", o));
    el.dispatchEvent(new MouseEvent("mouseup", o));
  } catch (e) {}
  el.click();
  return true;
})()"#;

/// The page's buttons, logged when none matched.
const DIAG_SCRIPT: &str = r#"(() => {
  const out = [];
  const sel = 'a, button, input[type="submit"], input[type="button"], [role="button"], .btn';
  for (const el of document.querySelectorAll(sel)) {
    const r = el.getBoundingClientRect();
    if (r.width < 4 || r.height < 4) continue;
    const t = String(el.innerText || el.value || el.textContent || "").replace(/\s+/g, " ").trim().slice(0, 40);
    if (!t) continue;
    const cs = getComputedStyle(el);
    const flags =
      (el.disabled || el.classList.contains("disabled") || el.getAttribute("aria-disabled") === "true" ? "[disabled]" : "") +
      (cs.pointerEvents === "none" ? "[pointer-events:none]" : "") +
      (cs.visibility === "hidden" || cs.opacity === "0" ? "[hidden]" : "");
    out.push(el.tagName.toLowerCase() + (el.id ? "#" + el.id : "") + flags + ' "' + t + '"');
    if (out.length >= 15) break;
  }
  return out;
})()"#;

/// Runs `script`; `None` on a script error or at the deadline.
async fn eval(page: &dyn Browser, script: &str, deadline: Instant) -> Option<String> {
    let left = deadline.saturating_duration_since(Instant::now());
    match tokio::time::timeout(left, page.eval(script.to_string())).await {
        Ok(Ok(Ok(json))) => Some(json),
        _ => None,
    }
}

/// What an intercepted or found URL means.
enum Found {
    File(String),
    Torrent,
}

fn classify(url: &str) -> Option<Found> {
    if is_torrent_link(url) {
        Some(Found::Torrent)
    } else if is_direct_download_link(url) {
        Some(Found::File(url.to_string()))
    } else {
        None
    }
}

fn finish(found: Found) -> DlResult<String> {
    match found {
        Found::File(url) => {
            log::info!("[MegaDB] Caught the direct link: {}", redact(&url));
            Ok(url)
        }
        Found::Torrent => {
            log::warn!("[MegaDB] The file is a torrent; try another hoster.");
            Err(failed())
        }
    }
}

async fn resolve_with_browser(page: &dyn Browser, page_url: &str) -> DlResult<String> {
    let deadline = Instant::now() + TIMEOUT;
    let mut caught = page
        .intercept(Arc::new(|url: &str| {
            is_torrent_link(url) || is_direct_download_link(url)
        }))
        .ok_or_else(|| {
            log::error!("[MegaDB] The hidden page can't catch downloads on this platform.");
            failed()
        })?;
    log::info!("[MegaDB] Opening {}", redact(page_url));
    let mut loading =
        Some(page.load_with_headers(page_url.to_string(), vec![("Referer".into(), REFERER.into())]));

    let mut clicks = 0u32;
    let mut last_click: Option<(String, Instant)> = None;
    let mut last_target_at = Instant::now();
    let mut last_diag_at: Option<Instant> = None;

    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            log::warn!(
                "[MegaDB] No download link within {} seconds.",
                TIMEOUT.as_secs()
            );
            return Err(failed());
        }
        tokio::select! {
            url = caught.recv() => {
                match url.as_deref().and_then(classify) {
                    Some(found) => return finish(found),
                    None => {
                        log::warn!("[MegaDB] The hidden page closed.");
                        return Err(failed());
                    }
                }
            }
            () = tokio::time::sleep(TICK.min(left)) => {}
        }

        if let Some(rx) = loading.as_mut() {
            match rx.try_recv() {
                Ok(Ok(())) => loading = None,
                Ok(Err(error)) => {
                    log::warn!("[MegaDB] The page did not open: {error}");
                    return Err(failed());
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => loading = None,
            }
        }

        let Some(json) = eval(page, PROBE_SCRIPT, deadline).await else {
            continue;
        };
        let Ok(Some(probe)) = serde_json::from_str::<Option<Probe>>(&json) else {
            continue;
        };
        if probe.challenge {
            log::warn!("[MegaDB] The page shows a bot check; not automated.");
            return Err(failed());
        }
        let found = probe
            .links
            .iter()
            .filter(|l| strip_hash(l) != strip_hash(page_url))
            .filter_map(|l| classify(l))
            // a torrent wins, as in the original: the file itself isn't there
            .max_by_key(|f| matches!(f, Found::Torrent));
        if let Some(found) = found {
            return finish(found);
        }

        let Some(target) = probe.target else {
            let now = Instant::now();
            if now - last_target_at > DIAG_AFTER
                && last_diag_at.is_none_or(|at| now - at > DIAG_AFTER)
            {
                last_diag_at = Some(now);
                let buttons = eval(page, DIAG_SCRIPT, deadline).await.unwrap_or_default();
                log::info!("[MegaDB] No button to click. The page's buttons: {buttons}");
            }
            continue;
        };
        last_target_at = Instant::now();

        let gap = if target.kind == "free" {
            FREE_CLICK_GAP
        } else {
            CLICK_GAP
        };
        if let Some((kind, at)) = &last_click
            && *kind == target.kind
            && at.elapsed() < gap
        {
            continue;
        }
        clicks += 1;
        log::info!(
            "[MegaDB] Click #{clicks} -> {} \"{}\"{}",
            target.kind,
            target.text,
            if target.covered {
                " (covered, likely an ad layer)"
            } else {
                ""
            }
        );
        last_click = Some((target.kind, Instant::now()));
        let _ = eval(page, CLICK_SCRIPT, deadline).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        assert!(is_supported_host("https://megadb.net/abc"));
        assert!(is_supported_host("https://www.megadb.xyz/file/abc"));
        assert!(!is_supported_host("https://notmegadb.net/abc"));
        assert!(!is_supported_host("https://buzzheavier.com/abc"));
    }

    #[test]
    fn page_urls() {
        assert_eq!(
            page_url("http://megadb.xyz/file/abc").as_deref(),
            Some("https://megadb.net/file/abc")
        );
        assert_eq!(
            page_url("https://steamrip.com/https://www.megadb.net/abc").as_deref(),
            Some("https://megadb.net/abc")
        );
        assert!(page_url("not a url").is_none());
    }

    #[test]
    fn direct_links() {
        assert!(is_direct_download_link(
            "https://cdn.megadb.net/files/game.zip?sig=1"
        ));
        assert!(is_direct_download_link("https://fs12.megadb.xyz/d/abc/x"));
        assert!(is_direct_download_link(
            "https://megadb.net/dl?download_token=abc"
        ));
        assert!(!is_direct_download_link("https://megadb.net/abc/Game.rar"));
        assert!(!is_direct_download_link("https://megadb.net/abc"));
        assert!(!is_direct_download_link("https://cdn.megadb.net/app.js"));
        assert!(!is_direct_download_link("https://steamrip.com/game.zip"));
        assert!(!is_direct_download_link("https://x.example/game.torrent"));
    }

    #[test]
    fn torrents() {
        assert!(is_torrent_link("https://megadb.net/x/game.torrent"));
        assert!(!is_torrent_link("https://megadb.net/x/game.rar"));
    }

    #[test]
    fn redacts_signed_queries() {
        assert_eq!(
            redact("https://cdn.megadb.net/files/game.zip?sig=secret#x"),
            "https://cdn.megadb.net/files/game.zip"
        );
    }

    #[test]
    fn probe_parses() {
        let probe: Option<Probe> = serde_json::from_str(
            r#"{"links":["https://cdn.megadb.net/a.zip"],"target":{"kind":"free","text":"free download","covered":true}}"#,
        )
        .unwrap();
        let probe = probe.unwrap();
        assert!(!probe.challenge);
        assert_eq!(probe.target.unwrap().kind, "free");
        assert!(serde_json::from_str::<Option<Probe>>("null").unwrap().is_none());
    }

    #[test]
    fn cache_expires_and_invalidates() {
        let uri = "https://megadb.net/test-cache-entry";
        cache()
            .lock()
            .unwrap()
            .insert(uri.into(), ("https://cdn.megadb.net/f.zip".into(), Instant::now()));
        assert!(cached(uri).is_some());
        invalidate_cached_url(uri);
        assert!(cached(uri).is_none());
    }
}
