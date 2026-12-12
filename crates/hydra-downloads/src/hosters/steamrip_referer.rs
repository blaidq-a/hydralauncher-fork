//! Fork: SteamRIP page lookup for Buzzheavier's Referer.
//!
//! Permanent `bzzhr.to` / `buzzheavier.com` page links only resolve when they
//! are opened from SteamRIP, so the matching SteamRIP game page is sent as
//! Referer. The page is found through the `descriptionHtml` of the matching
//! entry in the user's own download sources (Hydra's API does not forward that
//! field, so the source JSON is fetched here). Falls back to the SteamRIP home
//! page when nothing matches. Port of the Electron fork's
//! `steamrip-referer.ts` / `steamrip-referer-core.ts`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hydra_db::{Db, keys};
use regex::Regex;
use serde_json::Value;

use crate::errors::{DlError, DlResult};

pub const STEAMRIP_FALLBACK_REFERER: &str = "https://steamrip.com/";

const SOURCE_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
const SOURCE_FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// A download source's link → SteamRIP game page.
pub type PageIndex = HashMap<String, String>;

// --- the app's database -----------------------------------------------------

/// A download source as stored in the database (`url`, `name`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceRef {
    pub url: Option<String>,
    pub name: Option<String>,
}

// Fork: use the current download manager's sources, without a global DB handle.
fn local_sources(db: &Db) -> Vec<SourceRef> {
    match db.values::<Value>(keys::DOWNLOAD_SOURCES) {
        Ok(values) => values
            .iter()
            .map(|source| SourceRef {
                url: source
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                name: source
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            })
            .collect(),
        Err(error) => {
            log::warn!("[SteamRIP] Could not read local download sources: {error}");
            Vec::new()
        }
    }
}

// --- pure helpers -----------------------------------------------------------

/// Normalizes a hoster page link so equivalent spellings compare equal:
/// `https://www.BZZHR.to/abc/` → `bzzhr.to/abc`.
pub fn normalize_hoster_uri(uri: &str) -> String {
    let trimmed = uri.trim();
    match reqwest::Url::parse(trimmed) {
        Ok(url) if url.host_str().is_some() => {
            let host = url.host_str().unwrap_or_default().to_lowercase();
            let host = host.strip_prefix("www.").unwrap_or(&host);
            format!("{host}{}", url.path().trim_end_matches('/'))
        }
        _ => trimmed.to_lowercase().trim_end_matches('/').to_string(),
    }
}

fn steamrip_href() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // The TS pattern matched the closing quote with a backreference; the
        // regex crate has none, so each quote style is its own branch.
        Regex::new(
            r#"(?i)href\s*=\s*(?:"(https?://(?:www\.)?steamrip\.com/[^"']*)"|'(https?://(?:www\.)?steamrip\.com/[^"']*)')"#,
        )
        .expect("steamrip href regex")
    })
}

/// The SteamRIP game page linked from an entry's `descriptionHtml`.
pub fn extract_steamrip_page_url(description_html: &str) -> Option<String> {
    let captures = steamrip_href().captures(description_html)?;
    let raw = captures.get(1).or_else(|| captures.get(2))?.as_str();
    let url = reqwest::Url::parse(&raw.replace("&amp;", "&")).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.to_string())
}

/// Maps every link of every source entry with a SteamRIP page to that page.
pub fn build_steamrip_page_index(source: &Value) -> PageIndex {
    let mut index = PageIndex::new();
    let Some(downloads) = source.get("downloads").and_then(Value::as_array) else {
        return index;
    };
    for entry in downloads {
        let Some(uris) = entry.get("uris").and_then(Value::as_array) else {
            continue;
        };
        let Some(page) = entry
            .get("descriptionHtml")
            .and_then(Value::as_str)
            .and_then(extract_steamrip_page_url)
        else {
            continue;
        };
        for uri in uris.iter().filter_map(Value::as_str) {
            index.insert(normalize_hoster_uri(uri), page.clone());
        }
    }
    index
}

/// SteamRIP sources first, so other large sources are rarely fetched.
pub fn order_sources(sources: Vec<SourceRef>) -> Vec<SourceRef> {
    let is_steamrip = |source: &SourceRef| {
        format!(
            "{} {}",
            source.name.as_deref().unwrap_or_default(),
            source.url.as_deref().unwrap_or_default()
        )
        .to_lowercase()
        .contains("steamrip")
    };
    let (mut first, rest): (Vec<_>, Vec<_>) = sources.into_iter().partition(is_steamrip);
    first.extend(rest);
    first
}

// --- source fetching and caching --------------------------------------------

fn source_cache() -> &'static Mutex<HashMap<String, (Arc<PageIndex>, Instant)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Arc<PageIndex>, Instant)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn load_source_index(source_url: &str) -> DlResult<Arc<PageIndex>> {
    if let Some((index, loaded_at)) = source_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(source_url)
        && loaded_at.elapsed() < SOURCE_CACHE_TTL
    {
        return Ok(index.clone());
    }

    let source: Value = super::client()
        .get(source_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(SOURCE_FETCH_TIMEOUT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|e| DlError::from(e.without_url()))?
        .json()
        .await
        .map_err(|e| DlError::from(e.without_url()))?;

    let index = Arc::new(build_steamrip_page_index(&source));
    source_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(source_url.to_string(), (index.clone(), Instant::now()));
    Ok(index)
}

/// The SteamRIP game page for `uri`, searching `sources` in order; the
/// SteamRIP home page when none of them links it.
pub async fn find_in_sources(uri: &str, sources: Vec<SourceRef>) -> String {
    let key = normalize_hoster_uri(uri);
    for source in order_sources(sources) {
        let Some(url) = source.url.as_deref().filter(|u| !u.is_empty()) else {
            continue;
        };
        match load_source_index(url).await {
            Ok(index) => {
                if let Some(page) = index.get(&key) {
                    return page.clone();
                }
            }
            Err(error) => {
                log::warn!("[SteamRIP] Could not read download source: {error}");
            }
        }
    }
    STEAMRIP_FALLBACK_REFERER.to_string()
}

/// The SteamRIP game page that links `uri` in the user's download sources.
pub async fn find_steamrip_referer_for_uri(db: &Db, uri: &str) -> String {
    find_in_sources(uri, local_sources(db)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_hoster_links() {
        assert_eq!(
            normalize_hoster_uri("https://www.BZZHR.to/t5w7osooelhn/"),
            "bzzhr.to/t5w7osooelhn"
        );
        assert_eq!(normalize_hoster_uri(" not a url/ "), "not a url");
    }

    #[test]
    fn extracts_the_steamrip_page_from_description_html() {
        assert_eq!(
            extract_steamrip_page_url(
                r#"<p>Source: <a href="https://steamrip.com/god-of-war-free-download/">SteamRIP</a></p>"#
            )
            .as_deref(),
            Some("https://steamrip.com/god-of-war-free-download/")
        );
        assert_eq!(
            extract_steamrip_page_url("<a href='https://www.steamrip.com/x/?a=1&amp;b=2'>x</a>")
                .as_deref(),
            Some("https://www.steamrip.com/x/?a=1&b=2")
        );
        assert_eq!(
            extract_steamrip_page_url(r#"<a href="https://example.com/x">x</a>"#),
            None
        );
        assert_eq!(extract_steamrip_page_url(""), None);
    }

    #[test]
    fn indexes_every_uri_of_an_entry_to_its_game_page() {
        let index = build_steamrip_page_index(&json!({
            "downloads": [
                {
                    "uris": ["https://bzzhr.to/t5w7osooelhn", "https://gofile.io/d/abc"],
                    "descriptionHtml": "<a href='https://steamrip.com/god-of-war-free-download/'>page</a>"
                },
                { "uris": ["https://bzzhr.to/nopage"], "descriptionHtml": "<p>none</p>" },
                { "uris": ["https://bzzhr.to/absent"] },
                { "uris": "not an array" },
                null
            ]
        }));
        assert_eq!(
            index.get("bzzhr.to/t5w7osooelhn").map(String::as_str),
            Some("https://steamrip.com/god-of-war-free-download/")
        );
        assert_eq!(
            index.get("gofile.io/d/abc").map(String::as_str),
            Some("https://steamrip.com/god-of-war-free-download/")
        );
        assert!(!index.contains_key("bzzhr.to/nopage"));
        assert!(!index.contains_key("bzzhr.to/absent"));
        assert!(build_steamrip_page_index(&json!({})).is_empty());
    }

    #[test]
    fn puts_steamrip_sources_first() {
        let source = |name: &str, url: &str| SourceRef {
            name: Some(name.into()),
            url: Some(url.into()),
        };
        let ordered = order_sources(vec![
            source("FitGirl", "https://a.example/fitgirl.json"),
            source("Rips", "https://b.example/SteamRIP.json"),
            source("SteamRIP", "https://c.example/x.json"),
        ]);
        let names: Vec<_> = ordered.iter().map(|s| s.name.clone().unwrap()).collect();
        assert_eq!(names, ["Rips", "SteamRIP", "FitGirl"]);
    }

    // Fork: resolve two links through the same cached source index.
    #[tokio::test]
    async fn looks_up_game_pages_in_download_sources() {
        let (url, seen) = super::super::test_http::serve(1, |_| {
            let body = json!({"downloads": [{
                "uris": ["https://www.bzzhr.to/abc/", "https://bzzhr.co/xyz"],
                "descriptionHtml": "<a href='https://steamrip.com/game/'>page</a>"
            }]});
            (200, vec![], body.to_string())
        });
        let source = SourceRef {
            name: Some("SteamRIP".into()),
            url: Some(url),
        };
        for uri in ["https://bzzhr.to/abc", "https://bzzhr.co/xyz"] {
            assert_eq!(
                find_in_sources(uri, vec![source.clone()]).await,
                "https://steamrip.com/game/"
            );
        }
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn falls_back_to_the_steamrip_home_page() {
        assert_eq!(
            find_in_sources("https://bzzhr.to/abc", vec![SourceRef::default()]).await,
            STEAMRIP_FALLBACK_REFERER
        );
    }
}
