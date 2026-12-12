//! Turn a file hoster's page link into a direct download link (GoFile,
//! PixelDrain, Datanodes, Mediafire, FuckingFast, VikingFile, Rootz,
//! FileKeeper).

// Fork: the fork's hosters.
pub mod browser;
pub mod buzzheavier;
pub mod megadb;
pub mod steamrip_referer;

pub mod datanodes;
pub mod filekeeper;
pub mod fuckingfast;
pub mod gofile;
pub mod mediafire;
pub mod pixeldrain;
pub mod rootz;
pub mod vikingfile;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use hydra_core::api::{HydraApi, Options as ApiOptions};
use serde_json::Value;

use crate::errors::{DlError, DlResult};

/// The /features flag that turns on multi-part hoster downloads.
pub const MULTIPART_HOSTER_DOWNLOADS_FEATURE: &str = "MULTIPART_HOSTER_DOWNLOADS";

// Fork: a fork hoster's direct link and the headers it must be fetched with.
#[derive(Clone, Debug, Default)]
pub struct Resolved {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

/// What the hosters need from the app.
#[derive(Clone)]
pub struct Context {
    // Fork: read this manager's download sources for the SteamRIP referer.
    pub db: Option<Arc<hydra_db::Db>>,
    pub api: Option<Arc<HydraApi>>,
    /// The app's data folder (gofile-guest-token.json lives there).
    pub user_data: PathBuf,
}

/// An async client that follows redirects, for the hosters' pages and APIs.
pub(crate) fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(crate::user_agent::browser())
            .connect_timeout(Duration::from_secs(20))
            .build()
            .expect("hoster HTTP client")
    })
}

/// A blocking Hydra API call off the async runtime.
pub(crate) async fn api_post(
    ctx: &Context,
    path: &str,
    body: Value,
    needs_subscription: bool,
) -> DlResult<Value> {
    let api = ctx
        .api
        .clone()
        .ok_or(DlError::Api(hydra_core::api::ApiError::NotLoggedIn))?;
    let path = path.to_string();
    tokio::task::spawn_blocking(move || {
        // signed in first, then the subscription
        if !api.is_logged_in() {
            return Err(DlError::Api(hydra_core::api::ApiError::NotLoggedIn));
        }
        if needs_subscription && !has_active_subscription(&api) {
            return Err(DlError::SubscriptionRequired);
        }
        api.post(&path, &body, ApiOptions::default())
            .map_err(DlError::from)
    })
    .await
    .map_err(|e| DlError::msg(e.to_string()))?
}

/// Whether the user's subscription is active: `subscription.expiresAt` of a
/// fresh /profile/me is in the future.
fn has_active_subscription(api: &HydraApi) -> bool {
    let active = |user: &Value| {
        user.get("subscription")
            .and_then(|s| s.get("expiresAt"))
            .and_then(Value::as_str)
            .and_then(hydra_core::library::parse_iso_millis)
            .is_some_and(|at| at > chrono::Utc::now().timestamp_millis())
    };
    if !api.is_logged_in() {
        return false;
    }
    if let Ok(user) = api.get(
        "/profile/me",
        &hydra_core::api::me_query(),
        ApiOptions::default(),
    ) && active(&user)
    {
        return true;
    }
    false
}

/// Whether GET /features (10s) lists multi-part hoster downloads; off on any
/// error.
pub async fn multipart_enabled(ctx: &Context) -> bool {
    let Some(api) = ctx.api.clone() else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        match api.get(
            "/features",
            &[],
            ApiOptions {
                needs_auth: false,
                timeout: Some(Duration::from_secs(10)),
            },
        ) {
            Ok(Value::Array(features)) => features
                .iter()
                .any(|f| f.as_str() == Some(MULTIPART_HOSTER_DOWNLOADS_FEATURE)),
            Ok(_) => false,
            Err(error) => {
                log::error!("[DownloadManager] Could not load feature flags: {error}");
                false
            }
        }
    })
    .await
    .unwrap_or(false)
}

/// An error unless multi-part hoster downloads are on.
pub async fn assert_multipart_enabled(ctx: &Context) -> DlResult<()> {
    if multipart_enabled(ctx).await {
        Ok(())
    } else {
        Err(DlError::msg("Multi-part hoster downloads are turned off."))
    }
}

// Fork: loopback fixtures for hoster requests, without external downloads.
#[cfg(test)]
mod test_http {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    pub(super) struct Served {
        pub(super) path: String,
        headers: Vec<(String, String)>,
    }

    /// A tiny HTTP/1.1 server answering each request with `respond(path)`
    /// (status, extra headers, body); records what it saw.
    pub(super) fn serve(
        requests: usize,
        respond: impl Fn(&str) -> (u16, Vec<(&'static str, String)>, String) + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<Served>>>) {
        // Fork: unit tests do not run the application's init_tls().
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(requests) {
                let Ok(mut stream) = stream else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                let mut headers = Vec::new();
                let mut length = 0usize;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    let h = h.trim_end();
                    if h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        let (k, v) = (k.trim().to_lowercase(), v.trim().to_string());
                        if k == "content-length" {
                            length = v.parse().unwrap_or(0);
                        }
                        headers.push((k, v));
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let (status, extra, body) = respond(&path);
                log.lock().unwrap().push(Served { path, headers });
                let mut out = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (k, v) in extra {
                    out.push_str(&format!("{k}: {v}\r\n"));
                }
                out.push_str("\r\n");
                out.push_str(&body);
                let _ = stream.write_all(out.as_bytes());
            }
        });
        (base, seen)
    }

    pub(super) fn header_of<'a>(served: &'a Served, name: &str) -> Option<&'a str> {
        served
            .headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}
