//! Networking (HTTP, filesystem, Data URIs) for Apace
//!
//! Provides an implementation of the [`apace_traits::net::NetProvider`] trait.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use apace_traits::net::{AbortSignal, Body, Bytes, NetHandler, NetProvider, NetWaker, Request};
use data_url::DataUrl;
#[cfg(feature = "cache")]
use http_cache_reqwest::{
    CACacheManager, Cache, CacheMode, CacheOptions, HttpCache, HttpCacheOptions,
};
use tokio::sync::Semaphore;

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:60.0) Gecko/20100101 Firefox/81.0";

/// Host names share six slots across schemes and ports. Redirects stay
/// charged to the host on the initial request.
const PER_HOST_MAX_CONCURRENT: usize = 6;

type HostLimits = Arc<Limits>;

struct Limits {
    active: Arc<Semaphore>,
    waiting: Semaphore,
    hosts: Mutex<HashMap<String, Host>>,
}

struct Host {
    slots: Arc<Semaphore>,
    users: usize,
}

// Count both holders and waiters. Cancellation can drop the registration
// at either await, before a complete Permit exists.
struct Registration {
    limits: HostLimits,
    name: String,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let mut hosts = self.limits.hosts.lock().unwrap();
        let host = hosts.get_mut(&self.name).unwrap();
        host.users -= 1;
        if host.users == 0 {
            hosts.remove(&self.name);
        }
    }
}

struct Permit {
    _active: tokio::sync::OwnedSemaphorePermit,
    _local: Option<(tokio::sync::OwnedSemaphorePermit, Registration)>,
}

impl Limits {
    fn new(active: usize, waiting: usize) -> HostLimits {
        Arc::new(Self {
            active: Arc::new(Semaphore::new(active)),
            waiting: Semaphore::new(waiting),
            hosts: Mutex::new(HashMap::new()),
        })
    }

    async fn acquire(self: &Arc<Self>, host: Option<&str>) -> Result<Permit, ProviderError> {
        let _queue = self
            .waiting
            .try_acquire()
            .map_err(|_| ProviderError::Busy)?;
        // A saturated host must never hold a provider slot while queued.
        let local = if let Some(name) = host {
            let slots = {
                let mut hosts = self.hosts.lock().unwrap();
                let entry = hosts.entry(name.to_owned()).or_insert_with(|| Host {
                    slots: Arc::new(Semaphore::new(PER_HOST_MAX_CONCURRENT)),
                    users: 0,
                });
                entry.users += 1;
                entry.slots.clone()
            };
            let registration = Registration {
                limits: self.clone(),
                name: name.to_owned(),
            };
            Some((slots.acquire_owned().await.unwrap(), registration))
        } else {
            None
        };
        Ok(Permit {
            _active: self.active.clone().acquire_owned().await.unwrap(),
            _local: local,
        })
    }
}

#[cfg(feature = "cache")]
type Client = reqwest_middleware::ClientWithMiddleware;
#[cfg(not(feature = "cache"))]
type Client = reqwest::Client;

#[cfg(feature = "cache")]
type RequestBuilder = reqwest_middleware::RequestBuilder;
#[cfg(not(feature = "cache"))]
type RequestBuilder = reqwest::RequestBuilder;

#[cfg(feature = "cache")]
fn get_cache_path() -> std::path::PathBuf {
    // iOS apps are sandboxed with a per-app Caches directory, and the sandbox
    // only permits paths that case-match its canonical layout, so the
    // ProjectDirs convention (a mixed-case bundle-id directory) cannot be
    // created. Use a subdirectory of the app's own Caches directory instead.
    #[cfg(target_os = "ios")]
    let path = {
        let home = std::env::var_os("HOME").expect("Failed to find cache directory");
        std::path::PathBuf::from(home).join("Library/Caches/http-cache")
    };
    #[cfg(not(target_os = "ios"))]
    let path = {
        use directories::ProjectDirs;
        ProjectDirs::from("com", "DioxusLabs", "Apace")
            .expect("Failed to find cache directory")
            .cache_dir()
            .to_owned()
    };
    #[cfg(feature = "tracing")]
    tracing::info!(path = ?path.display(), "Using cache dir");
    path
}

#[cfg(target_arch = "wasm32")]
fn spawn(fut: impl Future + 'static) {
    wasm_bindgen_futures::spawn_local(async move {
        fut.await;
    });
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn<F>(fut: F)
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(fut);
}

async fn cancellable<T, E>(
    signal: Option<AbortSignal>,
    fetch: impl Future<Output = Result<T, E>>,
    on_abort: impl Fn() -> E,
) -> Result<T, E> {
    let Some(signal) = signal else {
        return fetch.await;
    };
    let mut cancelled = pin!(signal.cancelled());
    let mut fetch = pin!(fetch);
    std::future::poll_fn(|cx| {
        if cancelled.as_mut().poll(cx).is_ready() {
            Poll::Ready(Err(on_abort()))
        } else {
            fetch.as_mut().poll(cx)
        }
    })
    .await
}

pub struct Provider {
    client: Client,
    waker: Arc<dyn NetWaker>,
    // One private token per provider plus one clone per pending document fetch.
    // Dropping a task also retires its clone, even before its first poll.
    pending_documents: Arc<()>,
    per_host_limits: HostLimits,
    #[cfg(feature = "cache")]
    cache_manager: CACacheManager,
}
impl Provider {
    pub fn new(waker: Option<Arc<dyn NetWaker>>) -> Self {
        let builder = reqwest::Client::builder();
        #[cfg(feature = "cookies")]
        let builder = builder.cookie_store(true);
        let client = builder.build().unwrap();

        #[cfg(feature = "cache")]
        let cache_manager = CACacheManager::new(get_cache_path(), true);

        #[cfg(feature = "cache")]
        let client = reqwest_middleware::ClientBuilder::new(client)
            .with(Cache(HttpCache {
                mode: CacheMode::Default,
                manager: cache_manager.clone(),
                options: HttpCacheOptions {
                    // Evaluate cache policy as a single-user (private) cache, like a
                    // real browser, rather than a shared/proxy cache. The default
                    // (`shared: true`) treats any response carrying `Set-Cookie` without
                    // an explicit `Cache-Control: public`/`immutable` as immediately
                    // stale, forcing a revalidation request to the server on every load.
                    // Many CDNs (e.g. Wikimedia image hosts) serve images this way, so
                    // the shared-cache default defeats disk caching and gets us rate
                    // limited. A private cache honours heuristic freshness instead.
                    cache_options: Some(CacheOptions {
                        shared: false,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            }))
            .build();

        let waker = waker.unwrap_or(Arc::new(DummyNetWaker));
        Self {
            client,
            waker,
            pending_documents: Arc::new(()),
            per_host_limits: Limits::new(32, 256),
            #[cfg(feature = "cache")]
            cache_manager,
        }
    }
    pub fn shared(waker: Option<Arc<dyn NetWaker>>) -> Arc<dyn NetProvider> {
        Arc::new(Self::new(waker))
    }
    /// Whether all document requests have finished delivering their results.
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }
    /// Pending [`NetProvider::fetch`] calls, including handlers awaiting capacity.
    /// Direct async and callback requests do not participate in document wakes.
    pub fn count(&self) -> usize {
        Arc::strong_count(&self.pending_documents) - 1
    }

    #[cfg(feature = "cache")]
    pub async fn clear_cache(&self) {
        if let Err(e) = self.cache_manager.clear().await {
            #[cfg(feature = "tracing")]
            tracing::error!("Failed to clear HTTP cache: {:?}", e);
            #[cfg(not(feature = "tracing"))]
            let _ = e;
        }
    }
}
impl Provider {
    async fn fetch_inner(
        client: Client,
        request: Request,
        per_host_limits: HostLimits,
    ) -> Result<(String, Bytes), ProviderError> {
        match request.url.scheme() {
            "data" => {
                let data_url = DataUrl::process(request.url.as_str())?;
                let decoded = data_url.decode_to_vec()?;
                Ok((request.url.to_string(), Bytes::from(decoded.0)))
            }
            "file" => {
                // The URL's path is `/C:/...` on Windows, which is no file
                // there: the URL's own conversion knows the platform's paths.
                #[cfg(not(target_arch = "wasm32"))]
                let path = request.url.to_file_path().map_err(|()| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a file path")
                })?;
                // `Url::to_file_path` does not exist on wasm32-unknown-unknown.
                #[cfg(target_arch = "wasm32")]
                let path = request.url.path();
                let permit = per_host_limits.acquire(None).await?;
                // Keep the permit inside the task. Dropping the caller cannot
                // cancel a blocking OS read that is already running.
                #[cfg(not(target_arch = "wasm32"))]
                let file_content = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    std::fs::read(path)
                })
                .await
                .map_err(std::io::Error::other)??;
                #[cfg(target_arch = "wasm32")]
                let file_content = {
                    let _permit = permit;
                    std::fs::read(path)?
                };
                Ok((request.url.to_string(), Bytes::from(file_content)))
            }
            _ => Self::fetch_http(client, request, per_host_limits).await,
        }
    }

    async fn fetch_http(
        client: Client,
        request: Request,
        per_host_limits: HostLimits,
    ) -> Result<(String, Bytes), ProviderError> {
        let _permit = per_host_limits.acquire(request.url.host_str()).await?;

        let req = build_request(client, request).await?;
        let response = req.send().await?;
        let status = response.status();
        let final_url = response.url().to_string();

        if status.is_success() {
            return Ok((final_url, response.bytes().await?));
        }

        #[cfg(feature = "tracing")]
        tracing::warn!(
            url = final_url.as_str(),
            status = status.as_u16(),
            "HTTP error status"
        );
        Err(ProviderError::HttpStatus {
            status,
            url: final_url,
        })
    }

    /// One cancellation boundary covers admission, response headers and body
    /// reads for the async, callback and document APIs.
    fn start(
        &self,
        mut request: Request,
    ) -> impl Future<Output = Result<(String, Bytes), ProviderError>> + use<> {
        let client = self.client.clone();
        let per_host_limits = self.per_host_limits.clone();
        async move {
            #[cfg(feature = "tracing")]
            let url = request.url.to_string();
            let signal = request.signal.take();
            let fetch = Self::fetch_inner(client, request, per_host_limits);
            let result = cancellable(signal, fetch, || ProviderError::Abort).await;

            #[cfg(feature = "tracing")]
            match &result {
                Err(error) => tracing::error!(url = url.as_str(), ?error, "Error fetching"),
                Ok(_) => tracing::info!(url = url.as_str(), "Success fetching"),
            }
            result
        }
    }

    #[allow(clippy::type_complexity)]
    pub fn fetch_with_callback(
        &self,
        request: Request,
        callback: Box<dyn FnOnce(Result<(String, Bytes), ProviderError>) + Send + Sync + 'static>,
    ) {
        let fetch = self.start(request);
        spawn(async move { callback(fetch.await) });
    }

    pub async fn fetch_async(&self, request: Request) -> Result<(String, Bytes), ProviderError> {
        self.start(request).await
    }
}

impl NetProvider for Provider {
    fn fetch(&self, doc_id: usize, request: Request, mut handler: Box<dyn NetHandler>) {
        let url = request.url.to_string();
        let waker = self.waker.clone();
        let pending = self.pending_documents.clone();
        let signal = request.signal.clone();
        let fetch = self.start(request);
        spawn(async move {
            match fetch.await {
                Ok((response_url, bytes)) => {
                    // Document capacity can become available after transport has finished.
                    let ready = cancellable(
                        signal,
                        async { handler.prepare(&response_url, &bytes).await },
                        || ProviderError::Abort.to_string(),
                    )
                    .await;
                    match ready {
                        Ok(()) => handler.bytes(response_url, bytes),
                        Err(error) => handler.error(response_url, error),
                    }
                }
                Err(error) => handler.error(url, error.to_string()),
            }
            // A host may check for idle synchronously inside its final wake.
            drop(pending);
            waker.wake(doc_id);
        });
    }
}

#[derive(Debug)]
pub enum ProviderError {
    Busy,
    Abort,
    Io(std::io::Error),
    DataUrl(data_url::DataUrlError),
    DataUrlBase64(data_url::forgiving_base64::InvalidBase64),
    ReqwestError(reqwest::Error),
    #[cfg(feature = "cache")]
    ReqwestMiddlewareError(reqwest_middleware::Error),
    HttpStatus {
        status: reqwest::StatusCode,
        url: String,
    },
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => write!(f, "request queue is full"),
            Self::Abort => write!(f, "request aborted"),
            Self::Io(e) => write!(f, "io error: {e}"),
            Self::DataUrl(e) => write!(f, "data url error: {e:?}"),
            Self::DataUrlBase64(e) => write!(f, "data url base64 error: {e:?}"),
            Self::ReqwestError(e) => write!(f, "reqwest error: {e}"),
            #[cfg(feature = "cache")]
            Self::ReqwestMiddlewareError(e) => write!(f, "reqwest middleware error: {e}"),
            Self::HttpStatus { status, url } => write!(f, "HTTP {status} for {url}"),
        }
    }
}

impl From<std::io::Error> for ProviderError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<data_url::DataUrlError> for ProviderError {
    fn from(value: data_url::DataUrlError) -> Self {
        Self::DataUrl(value)
    }
}

impl From<data_url::forgiving_base64::InvalidBase64> for ProviderError {
    fn from(value: data_url::forgiving_base64::InvalidBase64) -> Self {
        Self::DataUrlBase64(value)
    }
}

impl From<reqwest::Error> for ProviderError {
    fn from(value: reqwest::Error) -> Self {
        Self::ReqwestError(value)
    }
}

#[cfg(feature = "cache")]
impl From<reqwest_middleware::Error> for ProviderError {
    fn from(value: reqwest_middleware::Error) -> Self {
        Self::ReqwestMiddlewareError(value)
    }
}

async fn build_request(client: Client, request: Request) -> Result<RequestBuilder, ProviderError> {
    let builder = |headers| {
        client
            .request(request.method, request.url)
            .headers(headers)
            .header("User-Agent", USER_AGENT)
    };

    let content_type = request.content_type.as_deref();
    #[cfg(feature = "multipart")]
    if content_type == Some("multipart/form-data")
        && let Body::Form(form_data) = request.body
    {
        use apace_traits::net::{Entry, EntryValue};

        let mut form = reqwest::multipart::Form::new();
        for Entry { name, value } in form_data.0 {
            form = match value {
                EntryValue::String(value) => form.text(name, value),
                EntryValue::File(path) => form.file(name, path).await?,
                EntryValue::EmptyFile => form.part(
                    name,
                    reqwest::multipart::Part::bytes(&[]).mime_str("application/octet-stream")?,
                ),
            };
        }
        // Only reqwest knows the generated boundary. Let it supply the entire header.
        let mut headers = request.headers;
        headers.remove(reqwest::header::CONTENT_TYPE);
        return Ok(builder(headers).multipart(form));
    }

    let mut req = builder(request.headers);
    if let Some(content_type) = content_type {
        req = req.header("Content-Type", content_type);
    }
    Ok(match request.body {
        Body::Bytes(bytes) => req.body(bytes),
        Body::Form(form_data) if content_type == Some("application/x-www-form-urlencoded") => {
            req.form(&form_data)
        }
        Body::Form(_) | Body::Empty => req,
    })
}

struct DummyNetWaker;
impl NetWaker for DummyNetWaker {
    fn wake(&self, _client_id: usize) {}
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    struct Handler {
        tx: tokio::sync::oneshot::Sender<Result<Bytes, String>>,
        completed: Arc<AtomicBool>,
    }

    impl NetHandler for Handler {
        fn bytes(self: Box<Self>, _url: String, bytes: Bytes) {
            self.completed.store(true, Ordering::SeqCst);
            self.tx.send(Ok(bytes)).unwrap();
        }

        fn error(self: Box<Self>, _url: String, error: String) {
            self.completed.store(true, Ordering::SeqCst);
            self.tx.send(Err(error)).unwrap();
        }
    }

    fn fetch(url: &str) -> Result<Bytes, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let completed = Arc::new(AtomicBool::new(false));
            let observed = completed.clone();
            let provider = Provider::new(Some(Arc::new(move |doc_id| {
                assert_eq!(doc_id, 42);
                assert!(observed.load(Ordering::SeqCst));
            })));
            let (tx, rx) = tokio::sync::oneshot::channel();
            provider.fetch(
                42,
                Request::get(url.parse().unwrap()),
                Box::new(Handler { tx, completed }),
            );
            tokio::time::timeout(std::time::Duration::from_secs(5), rx)
                .await
                .expect("fetch must complete")
                .expect("handler must be called, not dropped")
        })
    }

    #[test]
    fn one_abort_wakes_every_pending_request_and_unregisters_dropped_requests() {
        use std::task::{Context, Wake, Waker};

        #[derive(Default)]
        struct Notified(AtomicBool);
        impl Wake for Notified {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let controller = apace_traits::net::AbortController::default();
        let slots = tokio::sync::Semaphore::new(2);
        let mut requests = Vec::new();
        for _ in 0..4 {
            // Two stalled reads and two queued requests, with no transport wake.
            let mut fetch = Box::pin(cancellable(
                Some(controller.signal.clone()),
                async {
                    let _permit = slots.acquire().await.unwrap();
                    std::future::pending::<Result<(), ProviderError>>().await
                },
                || ProviderError::Abort,
            ));
            let notified = Arc::new(Notified::default());
            let waker = Waker::from(notified.clone());
            assert!(
                fetch
                    .as_mut()
                    .poll(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            requests.push((fetch, notified));
        }
        assert_eq!(slots.available_permits(), 0);
        let (retired, old) = requests.pop().unwrap();
        drop(retired);
        controller.abort();
        assert!(!old.0.load(Ordering::SeqCst));
        assert!(
            requests
                .iter()
                .all(|(_, notified)| notified.0.load(Ordering::SeqCst))
        );
        for (mut fetch, _) in requests {
            assert!(matches!(
                fetch.as_mut().poll(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(Err(ProviderError::Abort))
            ));
        }
        assert_eq!(slots.available_permits(), 2);
    }

    #[test]
    fn pre_cancelled_requests_abort_on_every_entry_point() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let provider = Provider::new(None);
            let controller = apace_traits::net::AbortController::default();
            let request = Request::get("data:text/plain,unused".parse().unwrap())
                .signal(controller.signal.clone());
            controller.abort();
            assert!(matches!(
                provider.fetch_async(request.clone()).await,
                Err(ProviderError::Abort)
            ));
            let (tx, rx) = tokio::sync::oneshot::channel();
            provider.fetch_with_callback(
                request.clone(),
                Box::new(move |result| tx.send(result).unwrap()),
            );
            assert!(matches!(rx.await.unwrap(), Err(ProviderError::Abort)));

            let (tx, rx) = tokio::sync::oneshot::channel();
            provider.fetch(
                42,
                request,
                Box::new(Handler {
                    tx,
                    completed: Arc::new(AtomicBool::new(false)),
                }),
            );
            assert_eq!(rx.await.unwrap().unwrap_err(), "request aborted");
        });
    }

    #[test]
    fn pending_requests_are_local_to_the_provider_and_retired_on_task_drop() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let waker = Arc::new(DummyNetWaker);
        let first = Provider::new(Some(waker.clone()));
        let second = Provider::new(Some(waker));
        assert_eq!(first.count(), 0);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        {
            // Enter without driving the runtime, so the fetch cannot complete.
            let _guard = runtime.enter();
            first.fetch(
                42,
                Request::get("data:text/plain,unused".parse().unwrap()),
                Box::new(Handler {
                    tx,
                    completed: Arc::new(AtomicBool::new(false)),
                }),
            );
        }
        assert_eq!(first.count(), 1);
        assert!(second.is_empty());
        drop(runtime);
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ));
        assert!(first.is_empty());
    }

    #[test]
    fn document_fetch_waits_for_preparation_and_can_abort_while_waiting() {
        use apace_traits::net::{AbortController, NetReady};
        use tokio::sync::oneshot;

        struct GatedHandler {
            started: Option<oneshot::Sender<()>>,
            gate: oneshot::Receiver<Result<(), String>>,
            result: oneshot::Sender<Result<Bytes, String>>,
        }

        impl NetHandler for GatedHandler {
            fn prepare<'a>(&'a mut self, url: &'a str, bytes: &'a Bytes) -> NetReady<'a> {
                assert_eq!(url, "data:text/plain,hello");
                assert_eq!(bytes, "hello");
                self.started.take().unwrap().send(()).unwrap();
                Box::pin(async { (&mut self.gate).await.unwrap() })
            }

            fn bytes(self: Box<Self>, _url: String, bytes: Bytes) {
                self.result.send(Ok(bytes)).unwrap();
            }

            fn error(self: Box<Self>, _url: String, error: String) {
                self.result.send(Err(error)).unwrap();
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for decision in [Some(Ok(())), Some(Err("over budget".to_owned())), None] {
                let controller = AbortController::default();
                let request = Request::get("data:text/plain,hello".parse().unwrap())
                    .signal(controller.signal.clone());
                let (started, waiting) = oneshot::channel();
                let (release, gate) = oneshot::channel();
                let (result, mut completion) = oneshot::channel();
                let (tx, mut wakes) = tokio::sync::mpsc::unbounded_channel();
                let provider = Arc::new_cyclic(|weak: &std::sync::Weak<Provider>| {
                    let weak = weak.clone();
                    Provider::new(Some(Arc::new(move |id| {
                        tx.send((id, weak.upgrade().unwrap().count())).unwrap();
                    })))
                });
                provider.fetch(
                    42,
                    request,
                    Box::new(GatedHandler {
                        started: Some(started),
                        gate,
                        result,
                    }),
                );

                waiting
                    .await
                    .expect("fetch must call prepare before delivery");
                assert_eq!(provider.count(), 1);
                assert!(matches!(
                    completion.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                ));
                assert!(wakes.try_recv().is_err());

                let expected = if let Some(verdict) = decision {
                    release.send(verdict.clone()).unwrap();
                    verdict.map(|_| Bytes::from_static(b"hello"))
                } else {
                    controller.abort();
                    Err("request aborted".to_owned())
                };
                let delivered = tokio::time::timeout(std::time::Duration::from_secs(5), completion)
                    .await
                    .expect("cancellation must interrupt preparation")
                    .unwrap();
                assert_eq!(delivered, expected);
                assert_eq!(wakes.try_recv().unwrap(), (42, 0));
                assert!(provider.is_empty());
                assert!(wakes.try_recv().is_err());
            }
        });
    }

    #[test]
    fn delivers_successful_and_empty_responses() {
        assert_eq!(
            fetch("data:text/css,body%7Bcolor:red%7D").unwrap(),
            "body{color:red}"
        );
        assert!(fetch("data:text/css,").unwrap().is_empty());
    }

    #[test]
    fn delivers_network_and_bad_url_errors() {
        assert!(fetch("file:///dev/null/missing.css").is_err());
        assert!(fetch("unsupported://example.com/missing.css").is_err());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        assert!(fetch(&format!("http://{addr}/missing.css")).is_err());
    }

    #[test]
    fn waiting_requests_release_their_queue_and_host_slots_on_drop() {
        use std::task::{Context, Poll, Waker};
        let limits = Limits::new(PER_HOST_MAX_CONCURRENT + 1, 2);
        let mut cx = Context::from_waker(Waker::noop());
        let take = |name| {
            let Poll::Ready(Ok(permit)) = Box::pin(limits.acquire(Some(name)))
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("expected an immediately available slot");
            };
            permit
        };
        let held = (0..PER_HOST_MAX_CONCURRENT)
            .map(|_| take("a"))
            .collect::<Vec<_>>();
        let mut waiting_host = Box::pin(limits.acquire(Some("a")));
        assert!(waiting_host.as_mut().poll(&mut cx).is_pending());
        let other = take("b");
        let mut waiting_global = Box::pin(limits.acquire(Some("c")));
        assert!(waiting_global.as_mut().poll(&mut cx).is_pending());
        assert!(matches!(
            Box::pin(limits.acquire(Some("d"))).as_mut().poll(&mut cx),
            Poll::Ready(Err(ProviderError::Busy))
        ));
        drop(waiting_global);
        drop(waiting_host);
        assert_eq!(limits.waiting.available_permits(), 2);
        assert_eq!(limits.hosts.lock().unwrap().len(), 2);
        drop(other);
        drop(held);
        assert!(limits.hosts.lock().unwrap().is_empty());
        assert_eq!(
            limits.active.available_permits(),
            PER_HOST_MAX_CONCURRENT + 1
        );
    }

    #[cfg(feature = "multipart")]
    fn upload_request(value: apace_traits::net::EntryValue) -> Request {
        use apace_traits::net::{Entry, FormData, Method};

        let mut request = Request::get("http://127.0.0.1/upload".parse().unwrap());
        request.method = Method::POST;
        request.content_type = Some("multipart/form-data".into());
        request.body = Body::Form(FormData(vec![Entry {
            name: "upload".into(),
            value,
        }]));
        request
    }

    #[cfg(feature = "multipart")]
    #[test]
    fn missing_upload_file_completes_with_an_error_and_wakes_the_document() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let missing = std::env::current_exe().unwrap().join("missing-upload");
            let request = upload_request(apace_traits::net::EntryValue::File(missing));
            let completed = Arc::new(AtomicBool::new(false));
            let observed = completed.clone();
            let (wake, mut wakes) = tokio::sync::mpsc::unbounded_channel();
            let provider = Provider::new(Some(Arc::new(move |id| {
                assert!(observed.load(Ordering::SeqCst));
                wake.send(id).unwrap();
            })));
            assert!(matches!(
                provider.fetch_async(request.clone()).await,
                Err(ProviderError::Io(_))
            ));
            let (tx, rx) = tokio::sync::oneshot::channel();
            provider.fetch(42, request, Box::new(Handler { tx, completed }));
            let error = rx.await.unwrap().unwrap_err();
            assert!(error.starts_with("io error:"), "{error}");
            assert_eq!(wakes.try_recv().unwrap(), 42);
            assert!(wakes.try_recv().is_err());
        });
    }

    #[cfg(feature = "multipart")]
    #[test]
    fn multipart_content_type_has_one_value_with_a_boundary() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let request = upload_request(apace_traits::net::EntryValue::EmptyFile);
            let request = build_request(Provider::new(None).client, request)
                .await
                .unwrap()
                .build()
                .unwrap();
            let values = request.headers().get_all(reqwest::header::CONTENT_TYPE);
            assert_eq!(values.iter().count(), 1);
            let value = values.iter().next().unwrap().to_str().unwrap();
            assert!(value.starts_with("multipart/form-data; boundary="));
        });
    }

    #[test]
    fn http_error_body_is_not_delivered_as_css() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 4096];
            let mut received = 0;
            while !request[..received]
                .windows(4)
                .any(|bytes| bytes == b"\r\n\r\n")
            {
                let count = stream.read(&mut request[received..]).unwrap();
                assert!(count > 0, "incomplete or oversized HTTP request headers");
                received += count;
            }
            stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Type: text/css\r\nContent-Length: 15\r\nConnection: close\r\n\r\nbody{color:red}").unwrap();
        });
        let error = fetch(&format!("http://{addr}/missing.css")).unwrap_err();
        assert!(error.contains("404"), "{error}");
        server.join().unwrap();
    }
}
