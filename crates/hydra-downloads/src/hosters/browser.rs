//! Fork: hidden browser pages for hosters (the app's webview), one per
//! profile partition. FuckingFast's page moved here from fuckingfast.rs;
//! MegaDB adds request headers on load and URL interception (a navigation,
//! new window or download whose URL passes a filter is cancelled and handed
//! back).

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

/// Decides whether a URL the page opens is the one being waited for.
pub type UrlFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A hidden browser page. Calls arrive one at a time.
pub trait Browser: Send + Sync {
    /// Opens the page if needed (cancelling an idle close) and navigates.
    fn load(&self, url: String) -> oneshot::Receiver<Result<(), String>>;
    /// Runs `script` in the page; the result as JSON text.
    fn eval(&self, script: String) -> oneshot::Receiver<Result<String, String>>;
    /// Destroys the page.
    fn close(&self);
    /// Closes the page after `after` unless it is used again.
    fn close_when_idle(&self, after: Duration);

    /// Like [`Browser::load`], sending `headers` (e.g. Referer) with the
    /// request. Pages that can't send headers load plainly.
    fn load_with_headers(
        &self,
        url: String,
        _headers: Vec<(String, String)>,
    ) -> oneshot::Receiver<Result<(), String>> {
        self.load(url)
    }

    /// Until the page closes or the next call: main-frame navigations, new
    /// windows and downloads whose URL passes `filter` are cancelled and
    /// their URL is sent on the returned channel. `None` where the page
    /// can't intercept.
    fn intercept(&self, _filter: UrlFilter) -> Option<mpsc::UnboundedReceiver<String>> {
        None
    }
}

fn registry() -> &'static RwLock<HashMap<String, Arc<dyn Browser>>> {
    static REGISTRY: OnceLock<RwLock<HashMap<String, Arc<dyn Browser>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| RwLock::new(HashMap::new()))
}

/// The app installs the page for `partition` (e.g. "persist:megadb") at
/// startup.
pub fn set_browser(partition: &str, browser: Arc<dyn Browser>) {
    registry()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .insert(partition.to_string(), browser);
}

/// The page for `partition`, if the app installed one.
pub fn browser(partition: &str) -> Option<Arc<dyn Browser>> {
    registry()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(partition)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dummy;
    impl Browser for Dummy {
        fn load(&self, _url: String) -> oneshot::Receiver<Result<(), String>> {
            oneshot::channel().1
        }
        fn eval(&self, _script: String) -> oneshot::Receiver<Result<String, String>> {
            oneshot::channel().1
        }
        fn close(&self) {}
        fn close_when_idle(&self, _after: Duration) {}
    }

    #[test]
    fn registry_is_keyed_by_partition() {
        set_browser("persist:test-browser-a", Arc::new(Dummy));
        assert!(browser("persist:test-browser-a").is_some());
        assert!(browser("persist:test-browser-b").is_none());
        // the default page can't intercept
        let page = browser("persist:test-browser-a").unwrap();
        assert!(page.intercept(Arc::new(|_| true)).is_none());
    }
}
