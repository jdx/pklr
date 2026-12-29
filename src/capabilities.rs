//! Host IO for the evaluator.
//!
//! Every file, environment, HTTP, temp-dir and glob access the evaluator makes
//! goes through an [`EvalCapabilities`] implementation. `NativeCapabilities`
//! (the `native-io` feature) uses the standard library for the file system and,
//! with the `http` feature, a `ureq` agent for HTTP. The `reqwest` feature lets
//! a host supply a reqwest client instead. Embedders that need a sandbox, an
//! in-memory file system or their own HTTP stack implement the trait themselves
//! and pass it to [`Evaluator::with_capabilities`]; that only needs the
//! `eval-core` feature.
//!
//! The trait is synchronous. A host whose IO is asynchronous can run the
//! evaluator on a blocking thread (for example `tokio::task::spawn_blocking`)
//! and block on its own futures inside the capability methods.
//!
//! [`Evaluator::with_capabilities`]: crate::Evaluator::with_capabilities

use std::path::{Path, PathBuf};
use std::sync::Mutex;
#[cfg(feature = "native-io")]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
#[cfg(feature = "reqwest")]
use std::sync::{Arc, OnceLock};
#[cfg(feature = "http")]
use std::time::Duration;

use crate::Result;
use crate::eval::{GlobAccess, expand_glob_with};

/// Host-provided IO for evaluating Pkl modules.
///
/// The required methods cover reading modules, environment variables, HTTP,
/// temp directories and globs. Module IO and resource IO share them by
/// default; the `resource_*` methods let a host treat resource reads
/// (`read`, `read?`, `read*`) separately from imports. The defaulted methods (`read_bytes`,
/// `create_dir_all`, `write_atomic`, `remove_file` and, with the
/// `package-zip` feature, `extract_zip`) use the standard library; the
/// evaluator uses them for general resource reads as well as `package://`
/// imports and the persistent package cache.
pub trait EvalCapabilities: Send + Sync {
    /// Whether failed canonicalization may safely fall back to the host's
    /// native absolute path spelling. Virtual capability namespaces retain
    /// control by keeping the default `false`.
    fn is_native_filesystem(&self) -> bool {
        false
    }

    fn read_to_string(&mut self, path: &Path) -> Result<String>;

    fn path_exists(&mut self, path: &Path) -> Result<bool>;

    /// Whether `path` names a file rather than a directory. Defaults to
    /// [`Self::path_exists`] for hosts that cannot tell them apart.
    fn is_file(&mut self, path: &Path) -> Result<bool> {
        self.path_exists(path)
    }

    fn canonicalize(&mut self, path: &Path) -> Result<PathBuf>;

    fn read_bytes(&mut self, path: &Path) -> Result<Vec<u8>> {
        std::fs::read(path).map_err(|error| crate::Error::Io(path.to_path_buf(), error))
    }

    fn create_dir_all(&mut self, path: &Path) -> Result<()> {
        std::fs::create_dir_all(path).map_err(|error| crate::Error::Io(path.to_path_buf(), error))
    }

    fn write_atomic(&mut self, path: &Path, bytes: &[u8]) -> Result<()> {
        crate::eval::write_atomic(path, bytes)
            .map_err(|error| crate::Error::Io(path.to_path_buf(), error))
    }

    fn remove_file(&mut self, path: &Path) -> Result<()> {
        std::fs::remove_file(path).map_err(|error| crate::Error::Io(path.to_path_buf(), error))
    }

    /// Extract a package archive into `destination`. Create only what the
    /// archive holds: [`ResourceReads::incomplete`](crate::ResourceReads::incomplete)
    /// is decided from its entries, so a link added here goes unnoticed.
    #[cfg(feature = "package-zip")]
    fn extract_zip(&mut self, bytes: Vec<u8>, destination: &Path) -> Result<()> {
        extract_zip_sync(bytes, destination)
    }

    fn read_env(&mut self, name: &str) -> Result<Option<String>>;

    /// Every environment variable, used by `read*("env:...")`. Capability
    /// implementations that do not wish to expose enumeration can keep the
    /// safe default of no entries.
    fn env_vars(&mut self) -> Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }

    fn fetch_text(&mut self, url: &str) -> Result<String>;

    fn fetch_bytes(&mut self, url: &str) -> Result<Vec<u8>>;

    /// Fetch several URLs as text, returning one result per URL in order.
    ///
    /// The evaluator uses this to prefetch a module's remote imports in one
    /// batch. The default fetches them one after another with
    /// [`fetch_text`](Self::fetch_text); implementations can override it to
    /// fetch concurrently. A failed result is not cached: the evaluator
    /// fetches that URL again with `fetch_text` if evaluation needs it.
    ///
    /// Response bodies must be charged to `budget`. Once it is spent, no new
    /// request may start; return an error for the remaining URLs instead.
    /// The default checks it between requests, so it overshoots by at most
    /// one response; a concurrent implementation should also refuse a body
    /// that does not fit in what is left (see [`FetchBudget::try_take`]).
    fn fetch_text_many(&mut self, urls: &[String], budget: &FetchBudget) -> Vec<Result<String>> {
        urls.iter()
            .map(|url| {
                if budget.is_spent() {
                    return Err(budget_spent(url));
                }
                let result = self.fetch_text(url);
                if let Ok(body) = &result {
                    budget.charge(body.len() as u64);
                }
                result
            })
            .collect()
    }

    /// Fetch several URLs as bytes, returning one result per URL in order.
    ///
    /// See [`fetch_text_many`](Self::fetch_text_many).
    fn fetch_bytes_many(&mut self, urls: &[String], budget: &FetchBudget) -> Vec<Result<Vec<u8>>> {
        urls.iter()
            .map(|url| {
                if budget.is_spent() {
                    return Err(budget_spent(url));
                }
                let result = self.fetch_bytes(url);
                if let Ok(body) = &result {
                    budget.charge(body.len() as u64);
                }
                result
            })
            .collect()
    }

    fn temp_dir(&mut self, prefix: &str) -> Result<PathBuf>;

    /// Clean up a directory returned by [`Self::temp_dir`] when the evaluator
    /// drops. The default leaves cleanup to the host.
    #[cfg(feature = "package-zip")]
    fn remove_temp_dir(&mut self, _path: &Path) -> Result<()> {
        Ok(())
    }

    /// The file system view that globs run over, for [`Self::glob`] (and,
    /// unless [`Self::resource_glob_access`] says otherwise, `read*` globs).
    ///
    /// Return a [`GlobAccess`] to have the library expand globs over it with
    /// Pkl's own matching, ordering and symlink rules; the default `None`
    /// means the host expands globs itself by overriding [`Self::glob`].
    fn glob_access(&mut self) -> Option<&mut dyn GlobAccess> {
        None
    }

    /// Expand the module glob `pattern` below `base` for `import*`.
    ///
    /// The default expands it over [`Self::glob_access`] with
    /// [`expand_glob_with`], and fails when there is none, so a host that
    /// provides neither this method nor an access hook gets no globs rather
    /// than the native file system.
    fn glob(&mut self, base: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
        match self.glob_access() {
            Some(access) => expand_glob_with(base, pattern, access),
            None => Err(crate::Error::eval(format!(
                "Cannot expand glob pattern `{pattern}` because these capabilities provide no glob access."
            ))),
        }
    }

    /// The file system view that `read*` globs run over, separately from the
    /// `import*` one, as [`Self::resource_glob`] uses it. The default is
    /// [`Self::glob_access`].
    fn resource_glob_access(&mut self) -> Option<&mut dyn GlobAccess> {
        self.glob_access()
    }

    /// Whether the file resource at `path` exists, asked by `read`, `read?`
    /// and `read*`, including triple-dot resource lookup.
    ///
    /// Module, import and package loading keep using [`Self::path_exists`], so
    /// a host can allow imports while denying resource reads (or the reverse)
    /// by overriding only this method and the other `resource_*` ones. The
    /// default delegates to [`Self::path_exists`].
    fn resource_path_exists(&mut self, path: &Path) -> Result<bool> {
        self.path_exists(path)
    }

    /// Whether the resource at `path` names a file rather than a directory,
    /// asked while locating a `modulepath:` resource so that a directory
    /// cannot hide a later file of the same name.
    ///
    /// Module loading keeps using [`Self::is_file`]. The default delegates to
    /// [`Self::is_file`].
    fn resource_is_file(&mut self, path: &Path) -> Result<bool> {
        self.is_file(path)
    }

    /// Read the bytes of the file resource at `path`, asked by `read`, `read?`
    /// and `read*`, and for `package:` resources extracted to disk.
    ///
    /// Module loading keeps using [`Self::read_bytes`]. The default delegates
    /// to [`Self::read_bytes`].
    fn resource_read_bytes(&mut self, path: &Path) -> Result<Vec<u8>> {
        self.read_bytes(path)
    }

    /// Expand the resource glob `pattern` below `base` for `read*`.
    ///
    /// `import*` globs keep using [`Self::glob`]. The default expands the glob
    /// over [`Self::resource_glob_access`] with [`expand_glob_with`] when
    /// there is one, and otherwise delegates to [`Self::glob`] (so a host
    /// that overrides only `glob` keeps working).
    fn resource_glob(&mut self, base: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
        match self.resource_glob_access() {
            Some(access) => expand_glob_with(base, pattern, access),
            None => self.glob(base, pattern),
        }
    }
}

/// A byte budget shared by the requests of a batch fetch
/// ([`EvalCapabilities::fetch_text_many`] and
/// [`EvalCapabilities::fetch_bytes_many`]). It is safe to use from several
/// threads at once, and clones share it, so tasks that must own their budget
/// (for example on an async runtime) can each hold a clone.
#[derive(Debug, Clone)]
pub struct FetchBudget {
    state: std::sync::Arc<BudgetState>,
}

#[derive(Debug)]
struct BudgetState {
    /// A `Mutex` rather than an `AtomicU64`, which 32-bit targets such as
    /// powerpc and mips lack.
    remaining: Mutex<u64>,
    /// When set, the budget counts as spent.
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl FetchBudget {
    /// A budget of `bytes` response bytes.
    pub fn new(bytes: u64) -> Self {
        Self::with_cancel(bytes, None)
    }

    /// A budget of `bytes` that counts as spent once `cancel` is set.
    pub(crate) fn with_cancel(
        bytes: u64,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Self {
        Self {
            state: std::sync::Arc::new(BudgetState {
                remaining: Mutex::new(bytes),
                cancel,
            }),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.state
            .cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
    }

    /// A budget that is never spent.
    pub fn unlimited() -> Self {
        Self::new(u64::MAX)
    }

    /// The bytes left.
    pub fn remaining(&self) -> u64 {
        if self.is_cancelled() {
            return 0;
        }
        *lock_budget(&self.state.remaining)
    }

    /// Whether no bytes are left, so no new request should start.
    pub fn is_spent(&self) -> bool {
        self.remaining() == 0
    }

    /// Take `bytes` if that many are left, returning whether it did. Nothing
    /// is taken when they do not fit.
    pub fn try_take(&self, bytes: u64) -> bool {
        !self.is_cancelled() && self.update(|left| left.checked_sub(bytes)).is_some()
    }

    /// Charge `bytes` already downloaded, leaving the budget spent if they
    /// do not fit.
    pub fn charge(&self, bytes: u64) {
        self.update(|left| Some(left.saturating_sub(bytes)));
    }

    /// Atomically replace the remaining bytes with `next(remaining)`, unless
    /// it returns `None`. Returns the new value.
    fn update(&self, next: impl Fn(u64) -> Option<u64>) -> Option<u64> {
        let mut left = lock_budget(&self.state.remaining);
        let new = next(*left)?;
        *left = new;
        Some(new)
    }
}

/// Lock the budget, ignoring poisoning: the guarded value is a plain integer.
fn lock_budget(remaining: &Mutex<u64>) -> std::sync::MutexGuard<'_, u64> {
    remaining
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The error for a URL a batch fetch skipped or dropped because its budget
/// was spent.
fn budget_spent(url: &str) -> crate::Error {
    crate::Error::eval(format!("fetch budget spent before {url}"))
}

/// The native host IO: the standard library for files and environment
/// variables and, with the `http` feature, a `ureq` agent for HTTP.
///
/// Batch fetches ([`EvalCapabilities::fetch_text_many`] and
/// [`EvalCapabilities::fetch_bytes_many`]) run up to
/// eight requests at once on scoped threads sharing the agent. With the
/// `reqwest` feature, [`NativeCapabilities::with_reqwest_client`] uses a
/// `reqwest` client on tokio instead.
#[cfg(feature = "native-io")]
#[derive(Debug, Clone)]
pub struct NativeCapabilities {
    #[cfg(any(feature = "http", feature = "reqwest"))]
    http: Option<HttpBackend>,
}

#[cfg(any(feature = "http", feature = "reqwest"))]
#[derive(Debug, Clone)]
enum HttpBackend {
    #[cfg(feature = "http")]
    Ureq(ureq::Agent),
    #[cfg(feature = "reqwest")]
    Reqwest(LazyClient),
}

/// A `reqwest` client built on first use, so a host whose evaluation never
/// leaves the file system does not pay for it (building one loads the
/// platform's root certificates).
#[cfg(feature = "reqwest")]
#[derive(Clone)]
pub(crate) struct LazyClient {
    inner: Arc<LazyClientInner>,
}

#[cfg(feature = "reqwest")]
struct LazyClientInner {
    client: OnceLock<std::result::Result<reqwest::Client, String>>,
    factory: Box<dyn Fn() -> std::result::Result<reqwest::Client, String> + Send + Sync>,
}

#[cfg(feature = "reqwest")]
impl std::fmt::Debug for LazyClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyClient")
            .field("built", &self.inner.client.get().is_some())
            .finish()
    }
}

#[cfg(feature = "reqwest")]
impl LazyClient {
    pub(crate) fn ready(client: reqwest::Client) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(Ok(client));
        Self {
            inner: Arc::new(LazyClientInner {
                client: cell,
                factory: Box::new(|| Err("HTTP client was not built".to_owned())),
            }),
        }
    }

    pub(crate) fn from_factory(
        factory: impl Fn() -> std::result::Result<reqwest::Client, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(LazyClientInner {
                client: OnceLock::new(),
                factory: Box::new(factory),
            }),
        }
    }

    fn get(&self) -> Result<&reqwest::Client> {
        self.inner
            .client
            .get_or_init(|| (self.inner.factory)())
            .as_ref()
            .map_err(|error| crate::Error::eval(format!("failed to build HTTP client: {error}")))
    }
}

#[cfg(feature = "native-io")]
impl NativeCapabilities {
    pub fn new() -> Self {
        Self {
            #[cfg(feature = "http")]
            http: Some(HttpBackend::Ureq(default_http_agent())),
            #[cfg(all(feature = "reqwest", not(feature = "http")))]
            http: None,
        }
    }

    /// Use `http_agent` for HTTP, for example to configure a proxy,
    /// certificates or timeouts.
    #[cfg(feature = "http")]
    pub fn with_http_agent(http_agent: ureq::Agent) -> Self {
        ensure_crypto_provider();
        Self {
            http: Some(HttpBackend::Ureq(http_agent)),
        }
    }

    /// Use a `reqwest` client for HTTP. Requests run on tokio: on the
    /// caller's runtime (under `block_in_place`) when called from a
    /// multi-threaded runtime, and on a private runtime otherwise.
    #[cfg(feature = "reqwest")]
    pub fn with_reqwest_client(client: reqwest::Client) -> Self {
        Self::with_lazy_client(LazyClient::ready(client))
    }

    /// Like [`with_reqwest_client`](Self::with_reqwest_client), but builds the
    /// client with `factory` on the first HTTP request. An evaluation that
    /// reads only local files never calls it. A factory error surfaces as an
    /// evaluation error on that first request.
    #[cfg(feature = "reqwest")]
    pub fn with_reqwest_client_factory(
        factory: impl Fn() -> std::result::Result<reqwest::Client, String> + Send + Sync + 'static,
    ) -> Self {
        Self::with_lazy_client(LazyClient::from_factory(factory))
    }

    #[cfg(feature = "reqwest")]
    pub(crate) fn with_lazy_client(client: LazyClient) -> Self {
        Self {
            http: Some(HttpBackend::Reqwest(client)),
        }
    }
}

#[cfg(feature = "native-io")]
impl Default for NativeCapabilities {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "http")]
fn ensure_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

#[cfg(feature = "http")]
fn default_http_agent() -> ureq::Agent {
    ensure_crypto_provider();
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .into()
}

#[cfg(any(feature = "http", feature = "reqwest"))]
const HTTP_BODY_LIMIT: u64 = 64 * 1024 * 1024;

/// The most HTTP requests a batch fetch runs at once.
#[cfg(any(feature = "http", feature = "reqwest"))]
const MAX_CONCURRENT_FETCHES: usize = 8;

#[cfg(feature = "native-io")]
impl EvalCapabilities for NativeCapabilities {
    fn is_native_filesystem(&self) -> bool {
        true
    }
    fn read_to_string(&mut self, path: &Path) -> Result<String> {
        std::fs::read_to_string(path).map_err(|error| crate::Error::Io(path.to_path_buf(), error))
    }

    fn path_exists(&mut self, path: &Path) -> Result<bool> {
        match std::fs::metadata(path) {
            Ok(_) => Ok(true),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(crate::Error::Io(path.to_path_buf(), error)),
        }
    }

    fn is_file(&mut self, path: &Path) -> Result<bool> {
        match std::fs::metadata(path) {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound
                        | std::io::ErrorKind::InvalidInput
                        | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(crate::Error::Io(path.to_path_buf(), error)),
        }
    }

    fn canonicalize(&mut self, path: &Path) -> Result<PathBuf> {
        path.canonicalize()
            .map_err(|error| crate::Error::Io(path.to_path_buf(), error))
    }

    fn read_env(&mut self, name: &str) -> Result<Option<String>> {
        Ok(std::env::var(name).ok())
    }

    fn env_vars(&mut self) -> Result<Vec<(String, String)>> {
        Ok(std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .collect())
    }

    fn fetch_text(&mut self, url: &str) -> Result<String> {
        #[cfg(any(feature = "http", feature = "reqwest"))]
        match self.http.as_ref() {
            #[cfg(feature = "http")]
            Some(HttpBackend::Ureq(agent)) => ureq_fetch_text(agent, url),
            #[cfg(feature = "reqwest")]
            Some(HttpBackend::Reqwest(client)) => {
                let client = client.get()?;
                let url = url.to_owned();
                reqwest_backend::fetch_text_many(
                    client,
                    std::slice::from_ref(&url),
                    &FetchBudget::unlimited(),
                )
                .pop()
                .expect("one result per URL")
            }
            None => Err(http_backend_required(url)),
        }
        #[cfg(not(any(feature = "http", feature = "reqwest")))]
        Err(http_backend_required(url))
    }

    fn fetch_bytes(&mut self, url: &str) -> Result<Vec<u8>> {
        #[cfg(any(feature = "http", feature = "reqwest"))]
        match self.http.as_ref() {
            #[cfg(feature = "http")]
            Some(HttpBackend::Ureq(agent)) => ureq_fetch_bytes(agent, url),
            #[cfg(feature = "reqwest")]
            Some(HttpBackend::Reqwest(client)) => {
                let client = client.get()?;
                let url = url.to_owned();
                reqwest_backend::fetch_bytes_many(
                    client,
                    std::slice::from_ref(&url),
                    &FetchBudget::unlimited(),
                )
                .pop()
                .expect("one result per URL")
            }
            None => Err(http_backend_required(url)),
        }
        #[cfg(not(any(feature = "http", feature = "reqwest")))]
        Err(http_backend_required(url))
    }

    #[cfg(any(feature = "http", feature = "reqwest"))]
    fn fetch_text_many(&mut self, urls: &[String], budget: &FetchBudget) -> Vec<Result<String>> {
        match self.http.as_ref() {
            #[cfg(feature = "http")]
            Some(HttpBackend::Ureq(agent)) => fetch_parallel(urls, budget, |url| {
                let body = ureq_fetch_within(agent, url, budget)?;
                String::from_utf8(body).map_err(|error| {
                    crate::Error::eval(format!("HTTP read failed for {url}: {error}"))
                })
            }),
            // A batch that sends no request must not build the client.
            #[cfg(feature = "reqwest")]
            Some(HttpBackend::Reqwest(_)) if urls.is_empty() => Vec::new(),
            #[cfg(feature = "reqwest")]
            Some(HttpBackend::Reqwest(_)) if budget.is_spent() => {
                urls.iter().map(|url| Err(budget_spent(url))).collect()
            }
            #[cfg(feature = "reqwest")]
            Some(HttpBackend::Reqwest(client)) => match client.get() {
                Ok(client) => reqwest_backend::fetch_text_many(client, urls, budget),
                Err(error) => repeat_error(urls, &error),
            },
            None => urls
                .iter()
                .map(|url| Err(http_backend_required(url)))
                .collect(),
        }
    }

    #[cfg(any(feature = "http", feature = "reqwest"))]
    fn fetch_bytes_many(&mut self, urls: &[String], budget: &FetchBudget) -> Vec<Result<Vec<u8>>> {
        match self.http.as_ref() {
            #[cfg(feature = "http")]
            Some(HttpBackend::Ureq(agent)) => {
                fetch_parallel(urls, budget, |url| ureq_fetch_within(agent, url, budget))
            }
            // A batch that sends no request must not build the client.
            #[cfg(feature = "reqwest")]
            Some(HttpBackend::Reqwest(_)) if urls.is_empty() => Vec::new(),
            #[cfg(feature = "reqwest")]
            Some(HttpBackend::Reqwest(_)) if budget.is_spent() => {
                urls.iter().map(|url| Err(budget_spent(url))).collect()
            }
            #[cfg(feature = "reqwest")]
            Some(HttpBackend::Reqwest(client)) => match client.get() {
                Ok(client) => reqwest_backend::fetch_bytes_many(client, urls, budget),
                Err(error) => repeat_error(urls, &error),
            },
            None => urls
                .iter()
                .map(|url| Err(http_backend_required(url)))
                .collect(),
        }
    }

    fn temp_dir(&mut self, prefix: &str) -> Result<PathBuf> {
        unique_temp_dir(prefix)
    }

    #[cfg(feature = "package-zip")]
    fn remove_temp_dir(&mut self, path: &Path) -> Result<()> {
        std::fs::remove_dir_all(path).map_err(|error| crate::Error::Io(path.to_path_buf(), error))
    }

    fn glob(&mut self, base: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
        crate::eval::expand_glob(base, pattern)
    }
}

#[cfg(feature = "reqwest")]
fn repeat_error<T>(urls: &[String], error: &crate::Error) -> Vec<Result<T>> {
    let message = match error {
        crate::Error::Eval(message) => message.clone(),
        other => other.to_string().into(),
    };
    urls.iter()
        .map(|_| Err(crate::Error::Eval(message.clone())))
        .collect()
}

#[cfg(feature = "native-io")]
fn http_backend_required(url: &str) -> crate::Error {
    crate::Error::Unsupported(format!(
        "HTTP fetch requires pklr's 'http' feature or a client supplied through the 'reqwest' feature: {url}"
    ))
}

/// Run `fetch` for every URL, at most [`MAX_CONCURRENT_FETCHES`] at a time,
/// returning the results in URL order.
///
/// No request starts once `budget` is spent; `fetch` charges the bodies it
/// reads to it.
#[cfg(feature = "http")]
fn fetch_parallel<T: Send>(
    urls: &[String],
    budget: &FetchBudget,
    fetch: impl Fn(&str) -> Result<T> + Sync,
) -> Vec<Result<T>> {
    let fetch = |url: &str| {
        if budget.is_spent() {
            return Err(budget_spent(url));
        }
        fetch(url)
    };
    if urls.len() <= 1 {
        return urls.iter().map(|url| fetch(url)).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = urls.len().min(MAX_CONCURRENT_FETCHES);
    let mut results: Vec<Option<Result<T>>> =
        std::iter::repeat_with(|| None).take(urls.len()).collect();
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(url) = urls.get(index) else {
                            break;
                        };
                        done.push((index, fetch(url)));
                    }
                    done
                })
            })
            .collect();
        for handle in handles {
            let done = match handle.join() {
                Ok(done) => done,
                Err(panic) => std::panic::resume_unwind(panic),
            };
            for (index, result) in done {
                results[index] = Some(result);
            }
        }
    });
    results
        .into_iter()
        .map(|result| result.expect("every URL is fetched"))
        .collect()
}

#[cfg(feature = "http")]
fn ureq_fetch_text(agent: &ureq::Agent, url: &str) -> Result<String> {
    let mut response = agent
        .get(url)
        .call()
        .map_err(|error| http_error(url, error))?;
    response
        .body_mut()
        .with_config()
        .limit(HTTP_BODY_LIMIT)
        .lossy_utf8(false)
        .read_to_string()
        .map_err(|error| crate::Error::eval(format!("HTTP read failed for {url}: {error}")))
}

#[cfg(feature = "http")]
fn ureq_fetch_bytes(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>> {
    let mut response = agent
        .get(url)
        .call()
        .map_err(|error| http_error(url, error))?;
    response
        .body_mut()
        .with_config()
        .limit(HTTP_BODY_LIMIT)
        .read_to_vec()
        .map_err(|error| crate::Error::eval(format!("HTTP read failed for {url}: {error}")))
}

/// Read `url`'s body, taking each chunk from `budget` as it arrives and
/// giving up (dropping the connection) as soon as a chunk does not fit. The
/// bytes read across concurrent fetches therefore stay within the budget
/// plus at most one chunk per fetch.
#[cfg(feature = "http")]
fn ureq_fetch_within(agent: &ureq::Agent, url: &str, budget: &FetchBudget) -> Result<Vec<u8>> {
    use std::io::Read;

    let mut response = agent
        .get(url)
        .call()
        .map_err(|error| http_error(url, error))?;
    let mut reader = response
        .body_mut()
        .with_config()
        .limit(HTTP_BODY_LIMIT)
        .reader();
    let mut body = Vec::new();
    let mut chunk = vec![0; FETCH_CHUNK];
    loop {
        let read = reader
            .read(&mut chunk)
            .map_err(|error| crate::Error::eval(format!("HTTP read failed for {url}: {error}")))?;
        if read == 0 {
            return Ok(body);
        }
        if !budget.try_take(read as u64) {
            // What is left is too little for this body: spend it, so no
            // further request starts.
            budget.charge(read as u64);
            return Err(budget_spent(url));
        }
        body.extend_from_slice(&chunk[..read]);
    }
}

/// The most bytes a budgeted fetch reads before charging them.
#[cfg(feature = "http")]
const FETCH_CHUNK: usize = 64 * 1024;

#[cfg(feature = "http")]
fn http_error(url: &str, error: ureq::Error) -> crate::Error {
    if matches!(error, ureq::Error::StatusCode(404)) {
        crate::Error::ImportNotFound(url.to_string())
    } else {
        crate::Error::eval(format!("HTTP fetch failed for {url}: {error}"))
    }
}

/// HTTP through a configured `reqwest` client on tokio.
#[cfg(feature = "reqwest")]
mod reqwest_backend {
    use std::future::Future;
    use std::sync::{Arc, OnceLock};

    use super::{FetchBudget, HTTP_BODY_LIMIT, budget_spent};
    use crate::Result;

    pub(super) fn fetch_text_many(
        client: &reqwest::Client,
        urls: &[String],
        budget: &FetchBudget,
    ) -> Vec<Result<String>> {
        fetch_many(client, urls, budget, |body, url| {
            String::from_utf8(body)
                .map_err(|error| crate::Error::eval(format!("HTTP read failed for {url}: {error}")))
        })
    }

    pub(super) fn fetch_bytes_many(
        client: &reqwest::Client,
        urls: &[String],
        budget: &FetchBudget,
    ) -> Vec<Result<Vec<u8>>> {
        fetch_many(client, urls, budget, |body, _| Ok(body))
    }

    /// Fetch every URL, at most [`MAX_CONCURRENT_FETCHES`](super::MAX_CONCURRENT_FETCHES)
    /// at a time, and turn each body into a result with `convert`. Results
    /// are in URL order. Bodies are charged to `budget` as they are read.
    fn fetch_many<T>(
        client: &reqwest::Client,
        urls: &[String],
        budget: &FetchBudget,
        convert: fn(Vec<u8>, &str) -> Result<T>,
    ) -> Vec<Result<T>>
    where
        T: Send + 'static,
    {
        let client = client.clone();
        let urls = urls.to_vec();
        // Every task holds a clone of the caller's budget, so bytes and
        // cancellation are shared with it as they happen.
        let task_budget = budget.clone();
        block_on(async move {
            let permits = Arc::new(tokio::sync::Semaphore::new(super::MAX_CONCURRENT_FETCHES));
            let mut tasks = tokio::task::JoinSet::new();
            for (index, url) in urls.into_iter().enumerate() {
                let client = client.clone();
                let permits = permits.clone();
                let budget = task_budget.clone();
                tasks.spawn(async move {
                    // Queued tasks give up without a request once the budget
                    // is spent (or the evaluation cancelled), before and
                    // after waiting for a permit.
                    if budget.is_spent() {
                        return (index, Err(budget_spent(&url)));
                    }
                    let _permit = permits
                        .acquire_owned()
                        .await
                        .expect("semaphore is never closed");
                    let result = fetch(&client, &url, &budget)
                        .await
                        .and_then(|body| convert(body, &url));
                    (index, result)
                });
            }
            let mut results: Vec<Option<Result<T>>> =
                std::iter::repeat_with(|| None).take(tasks.len()).collect();
            while let Some(joined) = tasks.join_next().await {
                match joined {
                    Ok((index, result)) => results[index] = Some(result),
                    Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                    Err(error) => panic!("pklr fetch task failed: {error}"),
                }
            }
            results
                .into_iter()
                .map(|result| result.expect("every URL is fetched"))
                .collect()
        })
    }

    /// Fetch `url`'s body. No request starts once `budget` is spent, and a
    /// body is dropped as soon as a chunk of it does not fit.
    async fn fetch(client: &reqwest::Client, url: &str, budget: &FetchBudget) -> Result<Vec<u8>> {
        if budget.is_spent() {
            return Err(budget_spent(url));
        }
        let mut response = client
            .get(url)
            .send()
            .await
            .map_err(|error| crate::Error::eval(format!("HTTP fetch failed for {url}: {error}")))?
            .error_for_status()
            .map_err(|error| {
                if error.status() == Some(reqwest::StatusCode::NOT_FOUND) {
                    crate::Error::ImportNotFound(url.to_string())
                } else {
                    crate::Error::eval(format!("HTTP error for {url}: {error}"))
                }
            })?;
        // Take each chunk from the budget as it arrives, and give up as
        // soon as one does not fit.
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| crate::Error::eval(format!("HTTP read failed for {url}: {error}")))?
        {
            if (body.len() + chunk.len()) as u64 > HTTP_BODY_LIMIT {
                return Err(crate::Error::eval(format!(
                    "HTTP read failed for {url}: body is too large"
                )));
            }
            if !budget.try_take(chunk.len() as u64) {
                // What is left is too little for this body: spend it, so no
                // further request starts.
                budget.charge(chunk.len() as u64);
                return Err(budget_spent(url));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// Run `future` to completion from synchronous code.
    ///
    /// On a multi-threaded runtime it runs on that runtime under
    /// `block_in_place`. Anywhere else (no runtime, or a current-thread
    /// runtime, whose thread must not block) it runs on a private runtime.
    fn block_on<F>(future: F) -> F::Output
    where
        F: Future + Send,
        F::Output: Send,
    {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| handle.block_on(future))
            }
            Ok(_) => std::thread::scope(|scope| {
                match scope.spawn(|| private_runtime().block_on(future)).join() {
                    Ok(output) => output,
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }),
            Err(_) => private_runtime().block_on(future),
        }
    }

    /// A runtime shared by all callers outside a multi-threaded runtime. It
    /// lives for the whole process so the client's pooled connections, which
    /// run on it, stay usable between calls.
    fn private_runtime() -> &'static tokio::runtime::Runtime {
        static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        RUNTIME.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("pklr-http")
                .enable_all()
                .build()
                .expect("failed to build pklr's HTTP runtime")
        })
    }
}

#[cfg(feature = "native-io")]
static TEMP_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "native-io")]
fn unique_temp_dir(prefix: &str) -> Result<PathBuf> {
    let base = std::env::temp_dir();
    for _ in 0..100 {
        let counter = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("{prefix}-{}-{counter}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(crate::Error::eval(format!(
                    "mkdir failed for {}: {error}",
                    dir.display()
                )));
            }
        }
    }
    Err(crate::Error::eval(format!(
        "mkdir failed for {}: unable to create a unique directory",
        base.join(prefix).display()
    )))
}

#[cfg(feature = "package-zip")]
fn extract_zip_sync(bytes: Vec<u8>, destination: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|error| crate::Error::eval(format!("zip error: {error}")))?;
    archive
        .extract(destination)
        .map_err(|error| crate::Error::eval(format!("zip extract error: {error}")))?;
    Ok(())
}

#[cfg(all(test, feature = "native-io"))]
mod tests {
    use super::{EvalCapabilities, NativeCapabilities};

    #[cfg(feature = "http")]
    #[test]
    fn native_capabilities_install_a_crypto_provider() {
        let _ = NativeCapabilities::new();

        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }

    #[test]
    fn native_temp_dirs_are_unique_and_empty() {
        let mut capabilities = NativeCapabilities::new();
        let first = capabilities.temp_dir("pklr-capabilities-test").unwrap();
        let second = capabilities.temp_dir("pklr-capabilities-test").unwrap();

        assert_ne!(first, second);
        assert!(std::fs::read_dir(&first).unwrap().next().is_none());
        assert!(std::fs::read_dir(&second).unwrap().next().is_none());

        std::fs::remove_dir(&first).unwrap();
        std::fs::remove_dir(&second).unwrap();
    }

    #[test]
    fn native_path_exists_treats_metadata_errors_as_missing() {
        let mut capabilities = NativeCapabilities::new();

        assert!(
            !capabilities
                .path_exists(std::path::Path::new("invalid\0path"))
                .unwrap()
        );
    }
}
