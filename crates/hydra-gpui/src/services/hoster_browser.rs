//! The hosters' hidden pages: hidden webview hosts (webview_host.rs), one per
//! profile partition (FuckingFast's "persist:hydra-fuckingfast", Fork:
//! MegaDB's "persist:megadb"), with new windows denied. hydra-downloads
//! drives them through the `Browser` trait: FuckingFast to pass its
//! Cloudflare check and read the download link, MegaDB to click through its
//! download flow and catch the file's link; the files themselves download
//! without them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{App, Task};
use hydra_downloads::hosters::browser::{Browser, UrlFilter};
use tokio::sync::{mpsc, oneshot};

use super::webview_host::{self, Host, Spec};
use crate::ui_thread;

type Job = Box<dyn FnOnce(Option<&Host>)>;

/// A page's partition name, e.g. "persist:megadb".
type Partition = &'static str;

// Fork: every map is keyed by partition (was one FuckingFast page).
thread_local! {
    static OPEN: RefCell<HashMap<Partition, Host>> = RefCell::new(HashMap::new());
    /// Work waiting for the webview to be created.
    static WAITING: RefCell<HashMap<Partition, Vec<Job>>> = RefCell::new(HashMap::new());
    /// The navigation whose load is awaited.
    static LOADING: RefCell<HashMap<Partition, oneshot::Sender<Result<(), String>>>> = RefCell::new(HashMap::new());
    static IDLE: RefCell<HashMap<Partition, Task<()>>> = RefCell::new(HashMap::new());
    /// Invalidates webview creation callbacks when a browser session closes.
    static GENERATION: RefCell<HashMap<Partition, u64>> = RefCell::new(HashMap::new());
    static DATA_DIR: RefCell<PathBuf> = const { RefCell::new(PathBuf::new()) };
    /// Fork: URLs the page must not open but hand back (MegaDB).
    static INTERCEPT: RefCell<HashMap<Partition, (UrlFilter, mpsc::UnboundedSender<String>)>> = RefCell::new(HashMap::new());
}

/// The name in the logs.
fn label(partition: Partition) -> &'static str {
    if partition == hydra_downloads::hosters::megadb::PARTITION {
        "MegaDB"
    } else {
        "FuckingFast"
    }
}

/// A webview the downloads crate talks to (calls hop to the UI thread).
struct WebviewBrowser(Partition);

impl Browser for WebviewBrowser {
    fn load(&self, url: String) -> oneshot::Receiver<Result<(), String>> {
        self.load_with_headers(url, Vec::new())
    }

    fn eval(&self, script: String) -> oneshot::Receiver<Result<String, String>> {
        let (tx, rx) = oneshot::channel();
        let partition = self.0;
        ui_thread::invoke(move |cx| eval(partition, script, tx, cx));
        rx
    }

    fn close(&self) {
        let partition = self.0;
        ui_thread::invoke(move |cx| close(partition, cx));
    }

    fn close_when_idle(&self, after: Duration) {
        let partition = self.0;
        ui_thread::invoke(move |cx| {
            let task = cx.spawn(async move |cx| {
                cx.background_executor().timer(after).await;
                let _ = cx.update(|cx| close(partition, cx));
            });
            IDLE.with(|i| i.borrow_mut().insert(partition, task));
        });
    }

    // Fork: Referer for MegaDB.
    fn load_with_headers(
        &self,
        url: String,
        headers: Vec<(String, String)>,
    ) -> oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = oneshot::channel();
        let partition = self.0;
        ui_thread::invoke(move |cx| load(partition, url, headers, tx, cx));
        rx
    }

    // Fork: MegaDB catches the file's link instead of letting the page open it.
    fn intercept(&self, filter: UrlFilter) -> Option<mpsc::UnboundedReceiver<String>> {
        let (tx, rx) = mpsc::unbounded_channel();
        let partition = self.0;
        ui_thread::invoke(move |_| {
            INTERCEPT.with(|i| i.borrow_mut().insert(partition, (filter, tx)));
        });
        Some(rx)
    }
}

/// Installs the browsers.
pub fn init(user_data: &Path) {
    // a "persist:<name>" profile lives in <userData>/Partitions/<name>
    DATA_DIR.with(|d| *d.borrow_mut() = user_data.join("Partitions"));
    hydra_downloads::hosters::fuckingfast::set_browser(Arc::new(WebviewBrowser(
        hydra_downloads::hosters::fuckingfast::PARTITION,
    )));
    // Fork: MegaDB's page.
    hydra_downloads::hosters::browser::set_browser(
        hydra_downloads::hosters::megadb::PARTITION,
        Arc::new(WebviewBrowser(hydra_downloads::hosters::megadb::PARTITION)),
    );
}

// Fork: only MegaDB installs these handlers. Capture a wanted link.
fn capture(partition: Partition, url: &str) -> bool {
    INTERCEPT.with(|i| {
        let intercept = i.borrow();
        let Some((filter, tx)) = intercept.get(partition) else {
            return false;
        };
        if !filter(url) {
            return false;
        }
        let _ = tx.send(url.to_string());
        true
    })
}

/// Runs `job` with the webview, creating it first if needed.
fn with_webview(partition: Partition, job: impl FnOnce(Option<&Host>) + 'static, cx: &mut App) {
    IDLE.with(|i| i.borrow_mut().remove(partition));
    if OPEN.with(|o| o.borrow().contains_key(partition)) {
        OPEN.with(|o| job(o.borrow().get(partition)));
        return;
    }
    let creating = WAITING.with(|w| {
        let mut w = w.borrow_mut();
        match w.get_mut(partition) {
            Some(queue) => {
                queue.push(Box::new(job));
                true
            }
            None => {
                w.insert(partition, vec![Box::new(job)]);
                false
            }
        }
    });
    if !creating {
        create(partition, cx);
    }
}

fn create(partition: Partition, cx: &mut App) {
    let generation = GENERATION.with(|g| *g.borrow().get(partition).unwrap_or(&0));
    let profile = DATA_DIR.with(|d| d.borrow().join(partition.trim_start_matches("persist:")));
    let spec = Spec {
        title: "Hydra".into(),
        size: (800.0, 600.0),
        hidden: true,
        overlay: false,
        screen: None,
        profile: Some(profile),
        on_closed: None,
    };
    webview_host::create(
        spec,
        Box::new(move |builder| {
            // Fork: only MegaDB intercepts navigations and downloads.
            // FuckingFast keeps the original deny-new-windows handler.
            let builder = if partition == hydra_downloads::hosters::megadb::PARTITION {
                builder
                    .with_download_started_handler(move |url, _| {
                        capture(partition, &url);
                        false
                    })
                    .with_new_window_req_handler(move |url, _| {
                        capture(partition, &url);
                        wry::NewWindowResponse::Deny
                    })
                    .with_navigation_handler(move |url| !capture(partition, &url))
            } else {
                builder.with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
            };
            builder
                .with_url("about:blank")
                .with_devtools(false)
                .with_on_page_load_handler(move |event, url| {
                    // the starting about:blank isn't the page a load waits for
                    if matches!(event, wry::PageLoadEvent::Finished) && url != "about:blank" {
                        ui_thread::invoke(move |_| {
                            if let Some(tx) = LOADING.with(|l| l.borrow_mut().remove(partition)) {
                                let _ = tx.send(Ok(()));
                            }
                        });
                    }
                })
        }),
        cx,
        move |result, cx| finish_creating(partition, generation, result, cx),
    );
}

fn finish_creating(
    partition: Partition,
    generation: u64,
    result: Result<Host, String>,
    cx: &mut App,
) {
    let current = GENERATION.with(|g| *g.borrow().get(partition).unwrap_or(&0));
    if generation != current {
        if let Ok(host) = result {
            host.close(cx);
        }
        return;
    }
    match result {
        Ok(host) => {
            OPEN.with(|o| o.borrow_mut().insert(partition, host));
        }
        Err(error) => log::error!(
            "[{}] Could not open the hoster page: {error}",
            label(partition)
        ),
    }
    let jobs = WAITING
        .with(|w| w.borrow_mut().remove(partition))
        .unwrap_or_default();
    OPEN.with(|o| {
        let open = o.borrow();
        for job in jobs {
            job(open.get(partition));
        }
    });
}

/// Load `url`: answers once the page finished loading.
fn load(
    partition: Partition,
    url: String,
    headers: Vec<(String, String)>,
    tx: oneshot::Sender<Result<(), String>>,
    cx: &mut App,
) {
    with_webview(
        partition,
        move |open| {
            let Some(open) = open else {
                let _ = tx.send(Err("The hoster page could not be opened.".into()));
                return;
            };
            LOADING.with(|l| l.borrow_mut().insert(partition, tx));
            let result = if headers.is_empty() {
                open.webview.load_url(&url)
            } else {
                // Fork: e.g. MegaDB's Referer
                let mut map = wry::http::HeaderMap::new();
                for (name, value) in &headers {
                    if let (Ok(name), Ok(value)) = (
                        wry::http::HeaderName::from_bytes(name.as_bytes()),
                        wry::http::HeaderValue::from_str(value),
                    ) {
                        map.insert(name, value);
                    }
                }
                open.webview.load_url_with_headers(&url, map)
            };
            if let Err(error) = result
                && let Some(tx) = LOADING.with(|l| l.borrow_mut().remove(partition))
            {
                let _ = tx.send(Err(error.to_string()));
            }
        },
        cx,
    );
}

/// Run `script` in the page: the result as JSON text.
fn eval(
    partition: Partition,
    script: String,
    tx: oneshot::Sender<Result<String, String>>,
    cx: &mut App,
) {
    with_webview(
        partition,
        move |open| {
            let Some(open) = open else {
                let _ = tx.send(Err("The hoster page could not be opened.".into()));
                return;
            };
            let reply = Arc::new(Mutex::new(Some(tx)));
            let callback_reply = reply.clone();
            let result =
                open.webview
                    .evaluate_script_with_callback(&script, move |json: String| {
                        if let Some(tx) = callback_reply.lock().ok().and_then(|mut t| t.take()) {
                            let _ = tx.send(Ok(json));
                        }
                    });
            if let Err(error) = result
                && let Some(tx) = reply.lock().ok().and_then(|mut t| t.take())
            {
                let _ = tx.send(Err(error.to_string()));
            }
        },
        cx,
    );
}

/// Close the page: a failed one may hold a stale challenge; start fresh.
fn close(partition: Partition, cx: &mut App) {
    GENERATION.with(|g| {
        let mut generations = g.borrow_mut();
        *generations.entry(partition).or_default() += 1;
    });
    IDLE.with(|i| i.borrow_mut().remove(partition));
    // Dropping the queued jobs cancels their oneshot senders.
    WAITING.with(|w| {
        w.borrow_mut().remove(partition);
    });
    LOADING.with(|l| l.borrow_mut().remove(partition));
    // Fork: the interception ends with the page
    INTERCEPT.with(|i| i.borrow_mut().remove(partition));
    if let Some(host) = OPEN.with(|o| o.borrow_mut().remove(partition)) {
        host.close(cx);
    }
}

/// Dev hook (HYDRA_DEV_HOSTER_PAGE=<url>): load a page in the hidden
/// webview and print its title, to check the host works.
pub fn dev_probe(url: String, cx: &mut App) {
    let partition = hydra_downloads::hosters::fuckingfast::PARTITION;
    let (tx, rx) = oneshot::channel();
    load(partition, url, Vec::new(), tx, cx);
    cx.spawn(async move |cx| {
        let loaded = rx.await;
        eprintln!("[hoster-browser] probe: load {loaded:?}");
        let (tx, rx) = oneshot::channel();
        let _ = cx.update(|cx| eval(partition, "document.title".into(), tx, cx));
        eprintln!("[hoster-browser] probe: title {:?}", rx.await);
        let _ = cx.update(|cx| close(partition, cx));
    })
    .detach();
}
