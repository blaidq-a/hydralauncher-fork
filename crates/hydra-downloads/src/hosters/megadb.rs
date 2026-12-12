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

/// Whether `url` is a MegaDB or SteamRIP link.
pub fn is_supported_host(url: &str) -> bool {
    host_of(url).is_some_and(|host| {
        matches_host(&host, "steamrip.com") || PAGE_HOSTS.iter().any(|d| matches_host(&host, d))
    })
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
    // Fork: a token-like string alone is not a downloadable URL.
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    if lower.contains("download_token=") {
        return true;
    }
    // the page itself may end in the file's name (…/id/Game.rar)
    if is_page_host(host) || matches_host(host, "steamrip.com") {
        return false;
    }
    if path_has_ext(
        &lower,
        &[".rar", ".zip", ".7z", ".bin", ".iso", ".exe", ".tar", ".gz"],
    ) {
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
    // Fork: only navigate to supported HTTP(S) pages.
    let host = url.host_str()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if matches_host(host, "steamrip.com") {
        return Some(url.to_string());
    }
    if !PAGE_HOSTS.iter().any(|domain| matches_host(host, domain)) {
        return None;
    }
    url.set_scheme("https").ok()?;
    url.set_host(Some("megadb.net")).ok()?;
    Some(url.to_string())
}

// Fork: both the path and the query can contain a signature.
fn redact(url: &str) -> String {
    reqwest::Url::parse(url)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_else(|_| "<invalid url>".into())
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

// Fork: callers waiting for the same link share even a failed resolve.
// OnceCell lets a waiter take over if the original task is cancelled.
type Pending = Arc<tokio::sync::OnceCell<DlResult<String>>>;

fn in_flight() -> &'static Mutex<HashMap<String, Pending>> {
    static IN_FLIGHT: OnceLock<Mutex<HashMap<String, Pending>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}

struct Flight<'a>(&'a str);

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut map = in_flight().lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(self.0)
            .is_some_and(|result| Arc::strong_count(result) == 1)
        {
            map.remove(self.0);
        }
    }
}

// Fork: always close before releasing the single-page queue, even on cancellation.
struct Page(Arc<dyn Browser>);

impl Drop for Page {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// One hidden page serves every link, so resolves run one at a time.
fn page_queue() -> &'static tokio::sync::Mutex<()> {
    static QUEUE: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    QUEUE.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn cached(uri: &str) -> Option<String> {
    cached_at(uri, Instant::now())
}

// Fork: pass the clock explicitly so expiry tests work right after boot.
fn cached_at(uri: &str, now: Instant) -> Option<String> {
    let mut cache = cache().lock().unwrap_or_else(|e| e.into_inner());
    match cache.get(uri) {
        Some((url, at)) if now.saturating_duration_since(*at) < RESOLVED_URL_TTL => {
            Some(url.clone())
        }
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

    // Fork: drop our result handle before checking for the last waiter,
    // including on cancellation. A later call must probe the cache again.
    let _flight = Flight(&raw);
    let result = in_flight()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(raw.clone())
        .or_default()
        .clone();
    result
        .get_or_init(|| resolve_once(&raw))
        .await
        .clone()
        .map(resolved)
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
        let page_browser = Page(page_browser);
        resolve_with_browser(page_browser.0.as_ref(), &page).await?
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
    // Fork: MegaDB redirects invalid/missing-referrer/deleted links to /error.
    #[serde(default)]
    error: bool,
    #[serde(default)]
    links: Vec<String>,
    target: Option<Target>,
}

#[derive(Deserialize)]
struct Target {
    kind: String,
}

// Fork: the page can change between the probe and the click. Check again
// before acting, and never send clicks to a challenge or an unrelated site.
fn guarded_script(script: &str) -> String {
    format!(
        r#"(() => {{
    if (!document.body || document.readyState === "loading") return null;
    const title = String(document.title || "").toLowerCase();
    if (title.includes("just a moment") || title.includes("attention required") ||
        title.includes("verify you are human") || title.includes("security verification") ||
        location.pathname.startsWith("/cdn-cgi/challenge-platform/") ||
        document.querySelector('#challenge-form, #challenge-stage, #cf-challenge-running, iframe[src*="challenges.cloudflare.com"], .cf-turnstile, .g-recaptcha, .h-captcha, iframe[src*="recaptcha"], iframe[src*="hcaptcha.com"]'))
      return {{ challenge: true }};
    if (!/(^|\.)(megadb\.(net|xyz)|steamrip\.com)$/i.test(location.hostname)) return null;
    if (/^\/error(\/|$)/i.test(location.pathname)) return {{ error: true }};
    return {script};
}})()"#
    )
}

/// Reads file links in the page and finds the button to click
/// next (kept in `window.__hydraMegaDbTarget` for [`CLICK_SCRIPT`]).
// Fork: JavaScript contains quoted "#" fragments.
const PROBE_SCRIPT: &str = r##"(() => {
  try {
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
      window.__hydraMegaDbTarget = el;
      return { kind };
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
      )).filter((e) => !textOf(e).includes("premium") && !textOf(e).startsWith("wait "))],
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
})()"##;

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
    let mut loading = Some(page.load_with_headers(
        page_url.to_string(),
        vec![("Referer".into(), REFERER.into())],
    ));

    let mut clicks = 0u32;
    let mut last_click: Option<(String, Instant)> = None;
    let probe_script = guarded_script(PROBE_SCRIPT);
    let click_script = guarded_script(CLICK_SCRIPT);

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
                Ok(Err(_)) => {
                    log::warn!("[MegaDB] The page did not open.");
                    return Err(failed());
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => loading = None,
            }
        }

        let Some(json) = eval(page, &probe_script, deadline).await else {
            continue;
        };
        let Ok(Some(probe)) = serde_json::from_str::<Option<Probe>>(&json) else {
            continue;
        };
        if probe.challenge {
            log::warn!("[MegaDB] The page shows a bot check; not automated.");
            return Err(failed());
        }
        if probe.error {
            log::warn!("[MegaDB] The page returned an error.");
            return Err(failed());
        }
        let mut links = probe
            .links
            .iter()
            .filter(|l| strip_hash(l) != strip_hash(page_url));
        if links.clone().any(|url| is_torrent_link(url)) {
            return finish(Found::Torrent);
        }
        if let Some(found) = links.find_map(|url| classify(url)) {
            return finish(found);
        }

        let Some(target) = probe.target else {
            continue;
        };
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
        // Fork: log no page-provided text, URLs or errors.
        log::info!("[MegaDB] Click #{clicks}");
        last_click = Some((target.kind, Instant::now()));
        if let Some(json) = eval(page, &click_script, deadline).await
            && serde_json::from_str::<Probe>(&json).is_ok_and(|probe| probe.challenge)
        {
            log::warn!("[MegaDB] Bot check before click; stopping.");
            return Err(failed());
        }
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
        assert!(page_url("https://notsteamrip.com/abc").is_none());
        assert!(page_url("ftp://megadb.net/abc").is_none());
        assert!(!is_direct_download_link("javascript:download_token=abc"));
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
            "https://cdn.megadb.net"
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
        assert!(
            serde_json::from_str::<Option<Probe>>("null")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn cache_expires_and_invalidates() {
        let uri = "https://megadb.net/test-cache-entry";
        cache().lock().unwrap().insert(
            uri.into(),
            ("https://cdn.megadb.net/f.zip".into(), Instant::now()),
        );
        assert!(cached(uri).is_some());
        invalidate_cached_url(uri);
        assert!(cached(uri).is_none());
        let now = Instant::now();
        cache()
            .lock()
            .unwrap()
            .insert(uri.into(), ("expired".into(), now));
        assert!(cached_at(uri, now + RESOLVED_URL_TTL).is_none());
    }

    // Fork: execute both scripts with a challenge present. The target and
    // any links must be ignored, even if the challenge appeared after probing.
    #[test]
    fn scripts_stop_on_a_challenge_before_acting() {
        let runtime = rquickjs::Runtime::new().unwrap();
        let context = rquickjs::Context::full(&runtime).unwrap();
        context.with(|js| {
            js.eval::<(), _>(
                r#"
                const document = {body: {}, readyState: 'complete', title: 'Just a moment...'};
                const location = {hostname: 'megadb.net', pathname: '/file'};
                const window = {__hydraMegaDbTarget: {isConnected: true}};
            "#,
            )
            .unwrap();
            for script in [PROBE_SCRIPT, CLICK_SCRIPT] {
                let check = format!("({}).challenge", guarded_script(script));
                assert!(js.eval::<bool, _>(check).unwrap());
            }
        });
    }

    // Fork: check the actual JS link extraction with an ordinary page.
    #[test]
    fn script_finds_file_links_and_skips_the_current_page() {
        let runtime = rquickjs::Runtime::new().unwrap();
        let context = rquickjs::Context::full(&runtime).unwrap();
        context.with(|js| {
            js.eval::<(), _>(r#"
                const location = {hostname:'megadb.net', pathname:'/page', href:'https://megadb.net/page'};
                const window = {};
                const document = {
                    body:{}, readyState:'complete', title:'Download', querySelector: () => null,
                    querySelectorAll: selector => selector === 'a[href]' ? [
                        {href:location.href + '#here'}, {href:'https://fs1.megadb.net/game.zip#file'}
                    ] : []
                };
            "#).unwrap();
            let json = js.eval::<String, _>(format!("JSON.stringify({})", guarded_script(PROBE_SCRIPT))).unwrap();
            assert_eq!(serde_json::from_str::<Probe>(&json).unwrap().links, ["https://fs1.megadb.net/game.zip"]);
        });
    }

    fn context() -> Context {
        Context {
            api: None,
            db: None,
            user_data: std::env::temp_dir(),
        }
    }

    #[tokio::test]
    async fn validates_cached_links_with_one_shared_range_probe() {
        use super::super::test_http::{header_of, serve};
        let (base, seen) = serve(3, |path| match path {
            "/file" => (
                206,
                vec![("Content-Type", "application/octet-stream".into())],
                "x".into(),
            ),
            "/html" => (
                200,
                vec![("Content-Type", "Text/HTML; charset=utf-8".into())],
                String::new(),
            ),
            _ => (403, vec![], String::new()),
        });
        let uri = "https://megadb.net/range-test";
        let url = format!("{base}/file");
        cache()
            .lock()
            .unwrap()
            .insert(uri.into(), (url.clone(), Instant::now()));
        let ctx = context();
        let (first, second) = tokio::join!(resolve(&ctx, uri), resolve(&ctx, uri));
        invalidate_cached_url(uri);
        assert_eq!(first.unwrap().url, url);
        assert_eq!(second.unwrap().url, url);
        assert!(!still_valid(&format!("{base}/html")).await);
        assert!(!still_valid(&format!("{base}/denied")).await);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!(header_of(&seen[0], "range"), Some("bytes=0-0"));
        assert_eq!(header_of(&seen[0], "referer"), Some(REFERER));
        assert!(!in_flight().lock().unwrap().contains_key(uri));
    }

    // Fork: emulate WebView2 challenge and download callbacks without a UI.
    #[derive(Default)]
    struct TestPage {
        sender: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
        closed: std::sync::atomic::AtomicUsize,
    }

    impl Browser for TestPage {
        fn load(&self, _: String) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
            panic!("expected a Referer")
        }
        fn load_with_headers(
            &self,
            url: String,
            headers: Vec<(String, String)>,
        ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
            assert_eq!(headers, [("Referer".into(), REFERER.into())]);
            if url.ends_with("/capture") {
                self.sender
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .send("https://fs1.megadb.net/d/test".into())
                    .unwrap();
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            tx.send(Ok(())).unwrap();
            rx
        }
        fn intercept(
            &self,
            filter: browser::UrlFilter,
        ) -> Option<tokio::sync::mpsc::UnboundedReceiver<String>> {
            assert!(!filter("https://megadb.net/page"));
            assert!(filter("https://fs1.megadb.net/d/test"));
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            *self.sender.lock().unwrap() = Some(tx);
            Some(rx)
        }
        fn eval(&self, script: String) -> tokio::sync::oneshot::Receiver<Result<String, String>> {
            assert_eq!(script, guarded_script(PROBE_SCRIPT));
            let (tx, rx) = tokio::sync::oneshot::channel();
            tx.send(Ok(r#"{"challenge":true,"target":{"kind":"free"}}"#.into()))
                .unwrap();
            rx
        }
        fn close(&self) {
            self.sender.lock().unwrap().take();
            self.closed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn close_when_idle(&self, _: Duration) {
            panic!("MegaDB pages should close immediately")
        }
    }

    #[tokio::test]
    async fn shares_failure_and_closes_each_page_after_resolution() {
        use std::sync::atomic::Ordering;
        let page = Arc::new(TestPage::default());
        browser::set_browser(PARTITION, page.clone());
        let ctx = context();
        let uri = "https://megadb.net/challenge";
        let (first, second) = tokio::join!(resolve(&ctx, uri), resolve(&ctx, uri));
        for result in [first, second] {
            assert!(result.unwrap_err().is(key::MEGADB_RESOLVE_FAILED));
        }
        assert_eq!(page.closed.load(Ordering::SeqCst), 1);
        assert!(cached(uri).is_none());
        assert!(!in_flight().lock().unwrap().contains_key(uri));

        let uri = "https://megadb.net/capture";
        let result = resolve(&ctx, uri).await.unwrap();
        assert_eq!(result.url, "https://fs1.megadb.net/d/test");
        assert_eq!(result.headers, [("Referer".into(), REFERER.into())]);
        assert_eq!(cached(uri), Some(result.url));
        invalidate_cached_url(uri);
        assert_eq!(page.closed.load(Ordering::SeqCst), 2);
    }

    // Fork: /error pages (e.g. Referrer not allowed, removed file) stop early
    // instead of waiting for the 60s timeout.
    #[test]
    fn scripts_report_megadb_error_pages() {
        let runtime = rquickjs::Runtime::new().unwrap();
        let context = rquickjs::Context::full(&runtime).unwrap();
        context.with(|js| {
            js.eval::<(), _>(
                r#"
                const document = {body: {}, readyState: 'complete', title: 'Error - MegaDB', querySelector: () => null};
                const location = {hostname: 'megadb.net', pathname: '/error'};
                const window = {};
            "#,
            )
            .unwrap();
            let json = js
                .eval::<String, _>(format!("JSON.stringify({})", guarded_script(PROBE_SCRIPT)))
                .unwrap();
            assert!(serde_json::from_str::<Probe>(&json).unwrap().error);
        });
    }
}
