//! Fork: notify users when upstream Hydra publishes a newer stable release.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Duration;

use gpui::App;
use reqwest::blocking::Client;
use serde_json::Value;

use crate::app::{self, tr, tr_with};
use crate::components::toast::{self, Kind};
use crate::{shell, ui_thread};

/// Bump this version on each upstream merge.
pub const UPSTREAM_BASE_VERSION: &str = "5.0.4";

const RELEASES_URL: &str = "https://api.github.com/repos/hydralauncher/hydra/releases?per_page=20";
type Version = (u64, u64, u64);

/// The newer upstream version, for the title bar's badge.
static AVAILABLE: Mutex<Option<String>> = Mutex::new(None);

pub fn available() -> Option<String> {
    AVAILABLE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub fn release_url(version: &str) -> String {
    format!("https://github.com/hydralauncher/hydra/releases/tag/v{version}")
}

/// Keeps the badge up until a build based on `latest` runs.
fn publish(latest: Version) {
    let version = format!("{}.{}.{}", latest.0, latest.1, latest.2);
    *AVAILABLE.lock().unwrap_or_else(PoisonError::into_inner) = Some(version);
    ui_thread::invoke(|cx| cx.refresh_windows());
}

pub fn init(_cx: &mut App) {
    if hydra_core::test_mode::skip("upstream release check")
        || std::env::var("HYDRA_DEV_UPDATE_STATE").is_ok()
    {
        return;
    }
    let marker = app::core().native_dir.join("upstream-notice.txt");
    if let Err(error) = thread::Builder::new()
        .name("upstream release check".into())
        .spawn(move || {
            thread::sleep(Duration::from_secs(15));
            run(&marker);
        })
    {
        log::warn!("Upstream release check could not start: {error}");
    }
}

fn run(marker: &Path) {
    let Some(base) = parse_version(UPSTREAM_BASE_VERSION) else {
        log::warn!("Invalid upstream base version: {UPSTREAM_BASE_VERSION}");
        return;
    };
    let client = match Client::builder()
        .user_agent(format!("HydraFork/{}", hydra_core::config::app_version()))
        .timeout(Duration::from_secs(20))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            log::warn!("Upstream release client setup failed: {error}");
            return;
        }
    };
    let mut notified = match fs::read_to_string(marker) {
        Ok(saved) => {
            let version = parse_version(saved.trim());
            if version.is_none() {
                log::warn!("Invalid saved upstream release version");
            }
            version
        }
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            log::warn!("Could not read upstream release notice: {error}");
            None
        }
    };

    // the saved version brings the badge back at once, also offline
    if let Some(saved) = notified.filter(|&saved| saved > base) {
        publish(saved);
    }

    loop {
        let fetched = fetch_highest(&client);
        if let Ok(Some(latest)) = &fetched
            && *latest > base
        {
            publish(*latest);
        }
        match fetched {
            Ok(Some(latest)) if should_notify(latest, base, notified) => {
                let version = format!("{}.{}.{}", latest.0, latest.1, latest.2);
                show_when_seen(&version);
                notified = Some(latest);
                if let Err(error) = fs::write(marker, &version) {
                    log::warn!("Could not save upstream release notice: {error}");
                }
            }
            Ok(_) => {}
            Err(error) => log::warn!("Upstream release check failed: {error}"),
        }
        thread::sleep(Duration::from_secs(6 * 60 * 60));
    }
}

/// Shows the notice once the main window has the focus. A start in the tray
/// (`--hidden`) or a window in the background would otherwise let the toast
/// expire unseen, and the saved version would keep it from coming back.
fn show_when_seen(version: &str) {
    loop {
        let (sender, receiver) = mpsc::channel();
        let version = version.to_owned();
        ui_thread::invoke(move |cx| {
            let ready = shell::main_window_active(cx) && toast::entity(cx).is_some();
            if ready {
                toast::show(
                    Kind::Warning,
                    tr_with("fork.upstream_notice_title", &[("version", version.into())]),
                    Some(tr("fork.upstream_notice_message")),
                    15_000,
                    cx,
                );
            }
            let _ = sender.send(ready);
        });
        if receiver
            .recv_timeout(Duration::from_secs(30))
            .unwrap_or(false)
        {
            return;
        }
        thread::sleep(Duration::from_secs(5));
    }
}

fn fetch_highest(client: &Client) -> reqwest::Result<Option<Version>> {
    let releases = client
        .get(RELEASES_URL)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()?
        .error_for_status()?
        .json::<Vec<Value>>()?;
    let (highest, invalid) = highest_release(&releases);
    if invalid != 0 {
        log::warn!("Ignored {invalid} upstream releases with invalid version tags");
    }
    Ok(highest)
}

fn parse_version(tag: &str) -> Option<Version> {
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let mut parts = version.split(['-', '+']).next()?.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((major, minor, patch))
}

fn highest_release(releases: &[Value]) -> (Option<Version>, usize) {
    releases
        .iter()
        .filter(|release| {
            release["draft"].as_bool() == Some(false)
                && release["prerelease"].as_bool() == Some(false)
        })
        .map(|release| release["tag_name"].as_str().and_then(parse_version))
        .fold((None, 0), |(highest, invalid), version| {
            (
                highest.max(version),
                invalid + usize::from(version.is_none()),
            )
        })
}

fn should_notify(latest: Version, base: Version, notified: Option<Version>) -> bool {
    latest > base && notified.is_none_or(|last| latest > last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_numeric_versions_and_ignores_suffixes() {
        assert_eq!(parse_version("v5.10.2-rc.1+build"), Some((5, 10, 2)));
        assert_eq!(parse_version("5.0.2+build"), Some((5, 0, 2)));
        for invalid in [
            "nightly",
            "v5.0",
            "5.0.2.1",
            "5.x.2",
            "5.0.18446744073709551616",
        ] {
            assert_eq!(parse_version(invalid), None);
        }
    }

    #[test]
    fn selects_highest_stable_version_regardless_of_order() {
        let releases = [
            json!({"tag_name": "v6.0.0", "draft": true, "prerelease": false}),
            json!({"tag_name": "v7.0.0", "draft": false, "prerelease": true}),
            json!({"tag_name": "v5.10.0", "draft": false, "prerelease": false}),
            json!({"tag_name": "v5.9.9", "draft": false, "prerelease": false}),
            json!({"tag_name": "nightly", "draft": false, "prerelease": false}),
        ];
        assert_eq!(highest_release(&releases), (Some((5, 10, 0)), 1));
        assert_eq!(highest_release(&releases[..2]), (None, 0));
    }

    #[test]
    fn only_notifies_for_versions_above_base_and_saved_version() {
        let base = (5, 0, 1);
        let latest = (5, 0, 2);
        assert!(!should_notify(base, base, None));
        assert!(!should_notify((4, 9, 9), base, None));
        assert!(should_notify(latest, base, None));
        assert!(should_notify(latest, base, Some(base)));
        assert!(!should_notify(latest, base, Some(latest)));
        assert!(!should_notify(latest, base, Some((5, 1, 0))));
    }
}
