//! Fork: Buzzheavier hoster (buzzheavier.com, bzzhr.to, bzzhr.co,
//! fuckingfast.net, and the flashbang.sh / ts.bzzhr.to CDN links).
//!
//! The page is fetched with browser headers (and, for permanent page links,
//! the SteamRIP game page as Referer), then its HTMX `/download` action is
//! called with `HX-Request`, cookies and the page as Referer; the CDN link
//! comes back in `hx-redirect` (or sits in the HTML). CDN links are
//! short-lived and carry a token: resolved on every start, never logged in
//! full. Port of the Electron fork's `buzzheavier.ts` and
//! `DownloadManager.resolveBuzzheavierUrl`.

use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use reqwest::header::{self, HeaderMap};

use super::{Context, Resolved, steamrip_referer};
use crate::errors::{DlError, DlResult, key};

const HOSTS: [&str; 4] = ["buzzheavier.com", "bzzhr.to", "bzzhr.co", "fuckingfast.net"];
const REFERER_GATED_HOSTS: [&str; 3] = ["buzzheavier.com", "bzzhr.to", "bzzhr.co"];
const DIRECT_DOWNLOAD_HOSTS: [&str; 2] = ["ts.bzzhr.to", "flashbang.sh"];

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Waits before the 2nd and 3rd attempt of a page link.
const RESOLVE_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(1500), Duration::from_millis(3000)];

fn matches_host(hostname: &str, hosts: &[&str]) -> bool {
    hosts
        .iter()
        .any(|host| hostname == *host || hostname.ends_with(&format!(".{host}")))
}

fn hostname(uri: &str) -> Option<String> {
    reqwest::Url::parse(uri)
        .ok()
        .and_then(|u| u.host_str().map(str::to_lowercase))
}

/// Whether this hoster handles the link.
pub fn can_handle(uri: &str) -> bool {
    hostname(uri)
        .is_some_and(|h| matches_host(&h, &HOSTS) || matches_host(&h, &DIRECT_DOWNLOAD_HOSTS))
}

/// A permanent page link that only resolves when opened from SteamRIP.
pub fn is_page_link(uri: &str) -> bool {
    hostname(uri).is_some_and(|h| {
        matches_host(&h, &REFERER_GATED_HOSTS) && !matches_host(&h, &DIRECT_DOWNLOAD_HOSTS)
    })
}

fn is_direct_download_link(uri: &str) -> bool {
    hostname(uri).is_some_and(|h| matches_host(&h, &DIRECT_DOWNLOAD_HOSTS))
}

/// The link's origin only: CDN paths and queries carry the download token.
pub fn sanitize_for_log(url: &str) -> String {
    reqwest::Url::parse(url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|_| "<invalid url>".to_string())
}

// --- HTML / header parsing --------------------------------------------------

fn http_url(value: &str, base: &str) -> Option<reqwest::Url> {
    let base = reqwest::Url::parse(base).ok()?;
    let url = base.join(value).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

fn download_action_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // No backreferences in the regex crate: one branch per quote style.
        Regex::new(
            r#"(?i)hx-(get|post)\s*=\s*(?:"([^"']*/download(?:[/?#][^"']*)?)"|'([^"']*/download(?:[/?#][^"']*)?)')"#,
        )
        .expect("download action regex")
    })
}

/// The page's HTMX `/download` action, absolute.
pub fn extract_download_action(html: &str, page_url: &str) -> Option<(Method, String)> {
    let captures = download_action_re().captures(html)?;
    let raw = captures.get(2).or_else(|| captures.get(3))?.as_str();
    let url = http_url(raw, page_url)?;
    let method = if captures[1].eq_ignore_ascii_case("post") {
        Method::Post
    } else {
        Method::Get
    };
    Some((method, url.to_string()))
}

fn direct_cdn_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)https?://(?:ts\.bzzhr\.to|flashbang\.sh|buzzheavier\.com)/d/[a-zA-Z0-9_-]+",
        )
        .expect("direct cdn regex")
    })
}

/// A CDN link written into the page itself.
pub fn extract_direct_cdn_from_html(html: &str) -> Option<String> {
    direct_cdn_re().find(html).map(|m| m.as_str().to_string())
}

fn token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"(?i)/download\?t=([^"'&\\#\s<>]+)"#).expect("token regex"))
}

/// The short-lived `t` query token of the page's download link.
pub fn extract_download_token(html: &str) -> Option<String> {
    token_re().captures(html).map(|c| c[1].to_string())
}

fn cd_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)/d/[^/]+(?:/|$)").expect("cdn path regex"))
}

/// The CDN link in an `hx-redirect` / `Location` header, if it is one.
pub fn extract_redirect(headers: &HeaderMap, request_url: &str) -> Option<String> {
    let raw = headers
        .get("hx-redirect")
        .or_else(|| headers.get(header::LOCATION))?
        .to_str()
        .ok()?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let redirect = http_url(raw, request_url)?;
    let host = redirect.host_str().unwrap_or_default().to_lowercase();
    if matches_host(&host, &DIRECT_DOWNLOAD_HOSTS) || cd_path_re().is_match(redirect.path()) {
        return Some(redirect.to_string());
    }
    None
}

/// `Set-Cookie` values as one `Cookie` header.
pub fn to_cookie_header<'a>(set_cookies: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let pairs: Vec<&str> = set_cookies
        .into_iter()
        .filter_map(|value| value.split(';').next().map(str::trim))
        .filter(|pair| !pair.is_empty() && pair.contains('='))
        .collect();
    (!pairs.is_empty()).then(|| pairs.join("; "))
}

/// A Cloudflare / bot challenge instead of the page: not something to get past.
fn is_bot_challenge(status: u16, headers: &HeaderMap, body: &str) -> bool {
    if headers
        .get("cf-mitigated")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("challenge"))
    {
        return true;
    }
    matches!(status, 403 | 429 | 503)
        && (body.contains("challenge-platform")
            || body.contains("cf-chl-")
            || body.contains("<title>Just a moment"))
}

// --- HTTP -------------------------------------------------------------------

/// The HTMX call must not follow the redirect: its target is the answer.
fn no_redirect_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(crate::user_agent::browser())
            .connect_timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("buzzheavier HTTP client")
    })
}

/// Why one resolve attempt failed. Messages never hold the signed link.
#[derive(Debug)]
enum AttemptError {
    /// Worth another try (network, 5xx, no redirect yet).
    Retry(String),
    /// A bot challenge or a missing file: retrying won't help.
    Fatal(String),
}

impl AttemptError {
    fn message(&self) -> &str {
        match self {
            AttemptError::Retry(m) | AttemptError::Fatal(m) => m,
        }
    }
}

fn request_error(error: reqwest::Error) -> AttemptError {
    // without_url: the download endpoint's query carries the token.
    AttemptError::Retry(DlError::from(error.without_url()).message())
}

/// One pass: page → HTMX download action → CDN link.
async fn fetch_direct_url(
    page_client: &reqwest::Client,
    action_client: &reqwest::Client,
    uri: &str,
    referer: Option<&str>,
) -> Result<String, AttemptError> {
    let mut request = page_client
        .get(uri)
        .header(
            header::ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,*/*;q=0.8",
        )
        .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
        .header("Sec-Fetch-Dest", "document")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Site", "cross-site")
        .header("Upgrade-Insecure-Requests", "1")
        .timeout(REQUEST_TIMEOUT);
    if let Some(referer) = referer {
        request = request.header(header::REFERER, referer);
    }
    let page = request.send().await.map_err(request_error)?;
    let status = page.status().as_u16();
    let page_origin = page.url().origin();
    let page_url = page.url().to_string();
    let page_headers = page.headers().clone();
    let html = page.text().await.map_err(request_error)?;

    if is_bot_challenge(status, &page_headers, &html) {
        return Err(AttemptError::Fatal(format!(
            "Buzzheavier page is behind a bot check (HTTP {status})"
        )));
    }
    if status == 404 || status == 410 {
        return Err(AttemptError::Fatal(format!(
            "Buzzheavier file not found (HTTP {status})"
        )));
    }
    if status >= 400 {
        return Err(AttemptError::Retry(format!(
            "Buzzheavier page failed (HTTP {status})"
        )));
    }

    if let Some(direct) = extract_direct_cdn_from_html(&html) {
        return Ok(direct);
    }

    let cookie = to_cookie_header(
        page_headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok()),
    );
    let action = extract_download_action(&html, &page_url);
    let token = extract_download_token(&html);
    let mut endpoint = match &action {
        Some((_, url)) => reqwest::Url::parse(url).ok(),
        None => None,
    }
    .or_else(|| {
        let mut fallback = reqwest::Url::parse(&page_url).ok()?;
        let path = format!("{}/download", fallback.path().trim_end_matches('/'));
        fallback.set_path(&path);
        Some(fallback)
    })
    .ok_or_else(|| AttemptError::Fatal("Buzzheavier page URL is invalid".into()))?;
    if let Some(token) = token
        && !endpoint.query_pairs().any(|(k, _)| k == "t")
    {
        endpoint.query_pairs_mut().append_pair("t", &token);
    }
    // Fork: cookies and the page token must stay on the page's origin.
    if endpoint.origin() != page_origin {
        return Err(AttemptError::Fatal(
            "Cross-origin Buzzheavier action".into(),
        ));
    }
    let endpoint = endpoint.to_string();
    let method = action.map(|(m, _)| m).unwrap_or(Method::Get);

    let mut request = match method {
        Method::Get => action_client.get(&endpoint),
        Method::Post => action_client.post(&endpoint),
    }
    .header(header::ACCEPT, "*/*")
    .header(header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
    .header("HX-Request", "true")
    .header("HX-Target", "body")
    .header("HX-Current-URL", &page_url)
    .header("Sec-Fetch-Dest", "empty")
    .header("Sec-Fetch-Mode", "cors")
    .header("Sec-Fetch-Site", "same-origin")
    .header(header::REFERER, &page_url)
    .timeout(REQUEST_TIMEOUT);
    if let Some(cookie) = &cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let response = request.send().await.map_err(request_error)?;
    let status = response.status().as_u16();
    // Fork: a challenge on the HTMX action is terminal even on HTTP 503.
    let headers = response.headers().clone();
    if is_bot_challenge(status, &headers, "") {
        return Err(AttemptError::Fatal(
            "Buzzheavier download action is behind a bot check".into(),
        ));
    }
    if status < 400
        && let Some(direct) = extract_redirect(&headers, &endpoint)
    {
        return Ok(direct);
    }
    let body = response.text().await.unwrap_or_default();
    if is_bot_challenge(status, &headers, &body) {
        return Err(AttemptError::Fatal(format!(
            "Buzzheavier download action is behind a bot check (HTTP {status})"
        )));
    }
    if status >= 500 {
        return Err(AttemptError::Retry(format!(
            "Buzzheavier download action failed (HTTP {status})"
        )));
    }
    if let Some(direct) = extract_direct_cdn_from_html(&body) {
        return Ok(direct);
    }
    Err(AttemptError::Retry(format!(
        "Buzzheavier did not return a downloadable CDN redirect (HTTP {status})"
    )))
}

/// Page links: up to three attempts with the SteamRIP Referer.
async fn resolve_with(
    page_client: &reqwest::Client,
    action_client: &reqwest::Client,
    uri: &str,
    referer: Option<&str>,
    retry_delays: &[Duration],
) -> DlResult<String> {
    let mut last_error = String::new();
    for attempt in 0..=retry_delays.len() {
        if attempt > 0 {
            tokio::time::sleep(retry_delays[attempt - 1]).await;
        }
        match fetch_direct_url(page_client, action_client, uri, referer).await {
            Ok(url) => return Ok(url),
            Err(error) => {
                log::warn!(
                    "[DownloadManager] Buzzheavier resolve attempt {} failed: {}",
                    attempt + 1,
                    error.message()
                );
                last_error = error.message().to_string();
                if matches!(error, AttemptError::Fatal(_)) {
                    break;
                }
            }
        }
    }
    log::error!("[DownloadManager] Could not resolve Buzzheavier link: {last_error}");
    Err(DlError::msg(key::BUZZHEAVIER_RESOLVE_FAILED))
}

/// The direct (CDN) link of a Buzzheavier link, and the headers its download
/// needs.
pub async fn resolve(ctx: &Context, uri: &str) -> DlResult<Resolved> {
    if !can_handle(uri) {
        log::error!(
            "[DownloadManager] Unsupported Buzzheavier URL: {}",
            sanitize_for_log(uri)
        );
        return Err(DlError::msg(key::BUZZHEAVIER_RESOLVE_FAILED));
    }
    if is_direct_download_link(uri) {
        return Ok(Resolved {
            url: uri.to_string(),
            headers: Vec::new(),
        });
    }

    let page_link = is_page_link(uri);
    let referer = if page_link {
        // Fork: use the game page when the manager has a matching source.
        Some(match ctx.db.as_deref() {
            Some(db) => steamrip_referer::find_steamrip_referer_for_uri(db, uri).await,
            None => steamrip_referer::STEAMRIP_FALLBACK_REFERER.to_string(),
        })
    } else {
        None
    };
    // Other mirrors (fuckingfast.net) get one attempt, as in the Electron fork.
    let delays: &[Duration] = if page_link {
        &RESOLVE_RETRY_DELAYS
    } else {
        &[]
    };
    let url = resolve_with(
        super::client(),
        no_redirect_client(),
        uri,
        referer.as_deref(),
        delays,
    )
    .await?;
    log::info!(
        "[DownloadManager] Buzzheavier resolved to {}",
        sanitize_for_log(&url)
    );

    // The browser follows hx-redirect from the Buzzheavier page, so the CDN
    // request carries that page as Referer.
    let headers = if page_link {
        vec![("Referer".to_string(), uri.to_string())]
    } else {
        Vec::new()
    };
    Ok(Resolved { url, headers })
}

#[cfg(test)]
mod tests {
    use super::super::test_http::{header_of, serve};
    use super::*;

    #[test]
    fn recognizes_buzzheavier_and_short_link_hosts() {
        for uri in [
            "https://buzzheavier.com/abc",
            "https://bzzhr.to/abc",
            "https://bzzhr.co/abc",
            "https://fuckingfast.net/abc",
            "https://flashbang.sh/file.zip",
            "https://ts.bzzhr.to/d/abc",
        ] {
            assert!(can_handle(uri), "{uri}");
        }
        assert!(!can_handle("https://buzzheavier.com.example.org/abc"));
        assert!(!can_handle("not a url"));
    }

    #[test]
    fn only_treats_permanent_page_links_as_referer_gated() {
        assert!(is_page_link("https://bzzhr.to/t5w7osooelhn"));
        assert!(is_page_link("https://buzzheavier.com/abc"));
        assert!(!is_page_link("https://ts.bzzhr.to/d/abc/game.rar?v=1"));
        assert!(!is_page_link("https://flashbang.sh/x"));
        assert!(!is_page_link("https://gofile.io/d/abc"));
    }

    #[test]
    fn extracts_an_htmx_download_action_and_its_method() {
        assert_eq!(
            extract_download_action(
                r#"<button hx-post="/abc/download">Download</button>"#,
                "https://buzzheavier.com/abc"
            ),
            Some((Method::Post, "https://buzzheavier.com/abc/download".into()))
        );
        assert_eq!(
            extract_download_action(
                "<button hx-get='/abc/download?t=x'>Download</button>",
                "https://bzzhr.to/abc"
            ),
            Some((Method::Get, "https://bzzhr.to/abc/download?t=x".into()))
        );
        assert_eq!(
            extract_download_action(r#"<button hx-get="/abc/info">"#, "https://bzzhr.to/abc"),
            None
        );
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.append(*k, v.parse().unwrap());
        }
        map
    }

    #[test]
    fn accepts_hx_redirect_cdn_urls_and_rejects_other_targets() {
        let endpoint = "https://buzzheavier.com/abc/download";
        assert_eq!(
            extract_redirect(
                &headers(&[("hx-redirect", "https://ts.bzzhr.to/d/abc/game.zip")]),
                endpoint
            )
            .as_deref(),
            Some("https://ts.bzzhr.to/d/abc/game.zip")
        );
        assert_eq!(
            extract_redirect(
                &headers(&[("hx-redirect", "javascript:alert(1)")]),
                endpoint
            ),
            None
        );
        assert_eq!(
            extract_redirect(
                &headers(&[("hx-redirect", "https://flashbang.sh/downloads/signed-file")]),
                endpoint
            )
            .as_deref(),
            Some("https://flashbang.sh/downloads/signed-file")
        );
        assert_eq!(
            extract_redirect(&headers(&[("location", "/d/xyz")]), endpoint).as_deref(),
            Some("https://buzzheavier.com/d/xyz")
        );
        assert_eq!(
            extract_redirect(&headers(&[("location", "/login")]), endpoint),
            None
        );
    }

    #[test]
    fn extracts_the_query_token_and_inline_cdn_links() {
        assert_eq!(
            extract_download_token(r#"<a href="/abc/download?t=short-lived-token">Download</a>"#)
                .as_deref(),
            Some("short-lived-token")
        );
        assert_eq!(
            extract_direct_cdn_from_html(r#"var u = "https://ts.bzzhr.to/d/AbC_1-2?x";"#)
                .as_deref(),
            Some("https://ts.bzzhr.to/d/AbC_1-2")
        );
        assert_eq!(extract_direct_cdn_from_html("<p>nothing</p>"), None);
    }

    #[test]
    fn builds_a_cookie_header_from_set_cookie_values() {
        assert_eq!(
            to_cookie_header(["a=1; Path=/; HttpOnly", "b=2; Secure"]).as_deref(),
            Some("a=1; b=2")
        );
        assert_eq!(to_cookie_header([]), None);
        assert_eq!(to_cookie_header(["garbage"]), None);
    }

    #[test]
    fn logs_only_the_origin_of_signed_links() {
        assert_eq!(
            sanitize_for_log("https://ts.bzzhr.to/d/secret/game.rar?v=token"),
            "https://ts.bzzhr.to"
        );
    }

    #[test]
    fn spots_cloudflare_challenges() {
        assert!(is_bot_challenge(
            403,
            &headers(&[("cf-mitigated", "challenge")]),
            ""
        ));
        assert!(is_bot_challenge(
            503,
            &HeaderMap::new(),
            "<html><head><title>Just a moment...</title>"
        ));
        assert!(!is_bot_challenge(
            200,
            &HeaderMap::new(),
            "<title>Just a moment"
        ));
    }

    // Fork: mirror with only a token in an anchor, no HTMX action.
    #[tokio::test]
    async fn uses_the_page_token_for_the_fallback_endpoint() {
        let (base, seen) = serve(2, |path| {
            if path == "/abc" {
                (
                    200,
                    vec![],
                    r#"<a href="/abc/download?t=short-lived-token">Download</a>"#.into(),
                )
            } else {
                (
                    200,
                    vec![(
                        "hx-redirect",
                        "https://flashbang.sh/downloads/signed-file".into(),
                    )],
                    String::new(),
                )
            }
        });
        let url = resolve_with(
            super::super::client(),
            no_redirect_client(),
            &format!("{base}/abc"),
            None,
            &[],
        )
        .await
        .unwrap();
        assert_eq!(url, "https://flashbang.sh/downloads/signed-file");
        assert_eq!(
            seen.lock().unwrap()[1].path,
            "/abc/download?t=short-lived-token"
        );
    }

    #[tokio::test]
    async fn stops_at_a_challenge_on_the_download_action() {
        let (base, seen) = serve(2, |path| {
            if path == "/abc" {
                (
                    200,
                    vec![],
                    r#"<button hx-post="/abc/download">Download</button>"#.into(),
                )
            } else {
                (503, vec![], "<title>Just a moment...</title>".into())
            }
        });
        let error = fetch_direct_url(
            super::super::client(),
            no_redirect_client(),
            &format!("{base}/abc"),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, AttemptError::Fatal(_)));
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn sends_the_referer_cookies_and_page_token_while_resolving() {
        let (base, seen) = serve(2, |path| {
            if path == "/t5w7osooelhn" {
                (
                    200,
                    vec![("Set-Cookie", "sid=abc; Path=/".into())],
                    r#"<a href="/t5w7osooelhn/download?t=tok">x</a><button hx-get="/t5w7osooelhn/download">Download</button>"#.into(),
                )
            } else {
                (
                    204,
                    vec![(
                        "hx-redirect",
                        "https://ts.bzzhr.to/d/abc/game.rar?v=1".into(),
                    )],
                    String::new(),
                )
            }
        });
        let uri = format!("{base}/t5w7osooelhn");
        let url = resolve_with(
            super::super::client(),
            no_redirect_client(),
            &uri,
            Some("https://steamrip.com/god-of-war-free-download/"),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(url, "https://ts.bzzhr.to/d/abc/game.rar?v=1");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            header_of(&seen[0], "referer"),
            Some("https://steamrip.com/god-of-war-free-download/")
        );
        assert_eq!(seen[1].path, "/t5w7osooelhn/download?t=tok");
        assert_eq!(header_of(&seen[1], "cookie"), Some("sid=abc"));
        assert_eq!(header_of(&seen[1], "hx-request"), Some("true"));
        assert_eq!(header_of(&seen[1], "referer"), Some(uri.as_str()));
        assert_eq!(header_of(&seen[1], "hx-current-url"), Some(uri.as_str()));
    }

    #[tokio::test]
    async fn retries_then_fails_with_the_resolve_key() {
        let (base, seen) = serve(6, |_| (200, Vec::new(), "<p>no download here</p>".into()));
        let error = resolve_with(
            super::super::client(),
            no_redirect_client(),
            &format!("{base}/abc"),
            None,
            &[Duration::from_millis(1), Duration::from_millis(1)],
        )
        .await
        .unwrap_err();
        assert!(error.is(key::BUZZHEAVIER_RESOLVE_FAILED));
        // page + action, three times
        assert_eq!(seen.lock().unwrap().len(), 6);
    }

    #[tokio::test]
    async fn stops_at_a_bot_check_without_retrying() {
        let (base, seen) = serve(1, |_| {
            (
                403,
                vec![("cf-mitigated", "challenge".into())],
                "<title>Just a moment...</title>".into(),
            )
        });
        let error = resolve_with(
            super::super::client(),
            no_redirect_client(),
            &format!("{base}/abc"),
            None,
            &[Duration::from_millis(1), Duration::from_millis(1)],
        )
        .await
        .unwrap_err();
        assert!(error.is(key::BUZZHEAVIER_RESOLVE_FAILED));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn passes_direct_cdn_links_through() {
        let ctx = Context {
            db: None,
            api: None,
            user_data: std::env::temp_dir(),
        };
        let resolved = resolve(&ctx, "https://flashbang.sh/downloads/signed")
            .await
            .unwrap();
        assert_eq!(resolved.url, "https://flashbang.sh/downloads/signed");
        assert!(resolved.headers.is_empty());
        assert!(
            resolve(&ctx, "https://gofile.io/d/abc")
                .await
                .unwrap_err()
                .is(key::BUZZHEAVIER_RESOLVE_FAILED)
        );
    }
}
