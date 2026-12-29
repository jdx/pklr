#[cfg(feature = "eval-core")]
pub mod capabilities;
pub mod error;
#[cfg(feature = "eval-core")]
pub mod eval;
#[cfg(feature = "external-readers")]
pub mod external_reader;
pub mod lexer;
pub mod parser;
#[cfg(feature = "eval-core")]
pub mod reader;
mod stack;
#[cfg(feature = "eval-core")]
pub mod value;

#[cfg(feature = "native-io")]
pub use capabilities::NativeCapabilities;
#[cfg(feature = "eval-core")]
pub use capabilities::{EvalCapabilities, FetchBudget};
pub use error::{Error, EvalError, Result};
#[cfg(feature = "eval-core")]
pub use eval::{Evaluator, GlobAccess, NativeGlobAccess, expand_glob, expand_glob_with};
#[cfg(feature = "eval-core")]
pub use reader::{ModuleReader, ResourceReader};
#[cfg(feature = "eval-core")]
pub use value::Value;

/// Re-export reqwest so consumers can build a client for
/// [`EvaluatorBuilder::http_client`] without a separate dependency.
#[cfg(feature = "reqwest")]
pub use reqwest;
/// Re-export ureq so consumers can configure an HTTP agent without a separate
/// dependency.
#[cfg(feature = "http")]
pub use ureq;

#[cfg(feature = "native-io")]
use std::path::Path;

/// The result of an evaluation together with its environment dependencies.
#[cfg(feature = "native-io")]
#[derive(Debug, Clone, PartialEq)]
pub struct EvalOutcome {
    /// The evaluated pkl document as JSON.
    pub json: serde_json::Value,
    /// Environment variables read during evaluation (name → observed value).
    ///
    /// Missing variables are included with a `None` value. Entries are ordered
    /// by variable name so callers can serialize or hash them deterministically.
    pub env_reads: std::collections::BTreeMap<String, Option<String>>,
}

/// The files an evaluation read as resources, with `read`, `read?` and `read*`.
///
/// A host that caches results can treat these as inputs: the result may differ
/// once one of `files` is created, changed or removed, or once one of `globs`
/// matches a different set of files. Resources that are not local files
/// (`env:`, `prop:`, HTTP and custom readers) are not listed, and neither are
/// imported modules (see [`analyze_imports`]). Files inside an extracted
/// package are not listed either, since the package version pins them.
///
/// A result with [`incomplete`](Self::incomplete) set should not be cached.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResourceReads {
    /// Paths looked for, including those where no file was found, such as the
    /// earlier module path directories of a `modulepath:` read.
    pub files: std::collections::BTreeSet<std::path::PathBuf>,
    /// `read*` globs as (base directory, pattern), for [`expand_glob`]. A host
    /// with its own capabilities should repeat them the way the evaluation
    /// ran them, with [`EvalCapabilities::resource_glob`].
    pub globs: std::collections::BTreeSet<(std::path::PathBuf, String)>,
    /// Set when a read may have depended on files that are not listed: one
    /// through an extracted package that uses `..`, or that is in a package
    /// holding symbolic links.
    pub incomplete: bool,
}

/// Evaluate a Pkl file and return its contents as JSON.
#[cfg(feature = "native-io")]
pub fn eval_to_json(path: &Path) -> Result<serde_json::Value> {
    EvaluatorBuilder::new().eval_to_json(path)
}

/// Evaluate a Pkl file and render its `output.text`, or its default PCF output.
#[cfg(feature = "native-io")]
pub fn eval_to_text(path: &Path) -> Result<String> {
    EvaluatorBuilder::new().eval_to_text(path)
}

/// Evaluate a Pkl file on tokio's blocking thread pool and return its
/// contents as JSON. Must be called from within a tokio runtime.
#[cfg(feature = "async")]
pub async fn eval_to_json_async(path: &Path) -> Result<serde_json::Value> {
    EvaluatorBuilder::new().eval_to_json_async(path).await
}

/// Options for [`eval_with_options`].
#[cfg(feature = "native-io")]
#[derive(Default)]
pub struct EvalOptions {
    /// Custom HTTP agent for proxy, CA, or timeout configuration.
    #[cfg(feature = "http")]
    pub agent: Option<ureq::Agent>,
    /// HTTP URL rewrite rules in `"source_prefix=target_prefix"` format.
    /// Matches pkl CLI's `--http-rewrite` behavior: longest matching prefix wins.
    pub http_rewrites: Vec<String>,
}

/// Builder for configuring a Pkl evaluator with the native host capabilities.
#[cfg(feature = "native-io")]
#[derive(Default)]
pub struct EvaluatorBuilder {
    #[cfg(feature = "http")]
    agent: Option<ureq::Agent>,
    #[cfg(feature = "reqwest")]
    client: Option<capabilities::LazyClient>,
    http_rewrites: Vec<String>,
    package_cache_dir: Option<std::path::PathBuf>,
    offline: bool,
    allowed_resources: Option<Vec<String>>,
    module_path: Vec<std::path::PathBuf>,
    allowed_modules: Option<Vec<String>>,
    environment: Option<std::collections::BTreeMap<String, String>>,
    external_properties: std::collections::BTreeMap<String, String>,
    preloaded_packages: Vec<PreloadedPackage>,
    module_readers: Vec<(String, std::sync::Arc<dyn ModuleReader>)>,
    resource_readers: Vec<(String, std::sync::Arc<dyn ResourceReader>)>,
}

/// Package content a host supplies up front instead of fetching it.
#[cfg(feature = "native-io")]
struct PreloadedPackage {
    url: String,
    extension: String,
    bytes: std::borrow::Cow<'static, [u8]>,
}

#[cfg(feature = "native-io")]
impl EvaluatorBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Use a custom HTTP agent for proxy, certificate, or timeout configuration.
    #[cfg(feature = "http")]
    pub fn http_agent(mut self, agent: ureq::Agent) -> Self {
        self.agent = Some(agent);
        self
    }

    /// Fetch over HTTP with a `reqwest` client on tokio instead of ureq.
    /// With both backends enabled, this takes precedence over
    /// [`http_agent`](Self::http_agent).
    #[cfg(feature = "reqwest")]
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.client = Some(capabilities::LazyClient::ready(client));
        self
    }

    /// Like [`http_client`](Self::http_client), but `factory` builds the
    /// client on the first HTTP request. Building a `reqwest` client loads the
    /// platform's root certificates, which an evaluation that reads only local
    /// files never needs. A factory error fails that request with an
    /// evaluation error.
    #[cfg(feature = "reqwest")]
    pub fn http_client_with(
        mut self,
        factory: impl Fn() -> std::result::Result<reqwest::Client, String> + Send + Sync + 'static,
    ) -> Self {
        self.client = Some(capabilities::LazyClient::from_factory(factory));
        self
    }

    /// Add HTTP URL rewrite rules in `"source_prefix=target_prefix"` format.
    pub fn http_rewrites(mut self, rules: impl IntoIterator<Item = String>) -> Self {
        self.http_rewrites.extend(rules);
        self
    }

    /// Persist downloaded `package://` content under `path`.
    pub fn package_cache_dir(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.package_cache_dir = Some(path.into());
        self
    }

    /// Disable network access while allowing cached packages to load.
    pub fn offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    /// Directories to search, in order, when resolving `modulepath:` module
    /// URIs, like `pkl eval --module-path`. The first directory holding the
    /// requested file wins; relative directories are relative to the working
    /// directory. Zip and jar archives are not supported.
    pub fn module_path(
        mut self,
        dirs: impl IntoIterator<Item = impl Into<std::path::PathBuf>>,
    ) -> Self {
        self.module_path = dirs.into_iter().map(Into::into).collect();
        self
    }

    /// Restrict resource reads to URI prefixes.
    pub fn allowed_resources(mut self, resources: impl IntoIterator<Item = String>) -> Self {
        self.allowed_resources = Some(resources.into_iter().collect());
        self
    }

    /// Restrict which modules may be loaded, like `pkl --allowed-modules`.
    ///
    /// Each pattern is a regular expression matched against the start of a
    /// module URI, for the entry module and every `import`, `import*`,
    /// `amends` and `extends` target (for example `file:///project/`). `pkl:`
    /// standard library modules are always allowed. Without this call every
    /// module may load; an empty list denies all others.
    pub fn allowed_modules(mut self, patterns: impl IntoIterator<Item = String>) -> Self {
        self.allowed_modules = Some(patterns.into_iter().collect());
        self
    }

    /// Replace the environment visible through `env:` resources.
    pub fn environment_variables(
        mut self,
        vars: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        self.environment = Some(vars.into_iter().collect());
        self
    }

    /// Add properties visible through `prop:` resources.
    pub fn external_properties(
        mut self,
        properties: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        self.external_properties.extend(properties);
        self
    }

    /// Read modules under `scheme` (as in `import "myapp:/Lib.pkl"`) from
    /// `reader`. Module URIs must be hierarchical (`myapp:/path/Module.pkl`).
    /// See [`reader`] and, for a reader process that speaks Pkl's external
    /// reader protocol, `external_module_reader`.
    pub fn module_reader(
        mut self,
        scheme: impl Into<String>,
        reader: impl ModuleReader + 'static,
    ) -> Self {
        self.module_readers
            .push((scheme.into(), std::sync::Arc::new(reader)));
        self
    }

    /// Read resources under `scheme` (as in `read("myapp:/data.txt")`) from
    /// `reader`. Unless [`allowed_resources`](Self::allowed_resources) is
    /// set, the scheme is allowed as a resource, as Pkl allows the schemes of
    /// external resource readers.
    pub fn resource_reader(
        mut self,
        scheme: impl Into<String>,
        reader: impl ResourceReader + 'static,
    ) -> Self {
        self.resource_readers
            .push((scheme.into(), std::sync::Arc::new(reader)));
        self
    }

    /// Read modules under `scheme` from an external reader process, like
    /// `pkl eval --external-module-reader scheme='executable arguments...'`.
    /// The process starts on the first read and is shared by every scheme
    /// registered with the same executable and arguments on this builder.
    #[cfg(feature = "external-readers")]
    pub fn external_module_reader(
        self,
        scheme: impl Into<String>,
        executable: impl Into<std::path::PathBuf>,
        arguments: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let scheme = scheme.into();
        let process = self.external_process(executable.into(), arguments);
        let reader = external_reader::ExternalModuleReader::new(process, &scheme);
        self.module_reader(scheme, reader)
    }

    /// Read resources under `scheme` from an external reader process, like
    /// `pkl eval --external-resource-reader scheme='executable arguments...'`.
    #[cfg(feature = "external-readers")]
    pub fn external_resource_reader(
        self,
        scheme: impl Into<String>,
        executable: impl Into<std::path::PathBuf>,
        arguments: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        let scheme = scheme.into();
        let process = self.external_process(executable.into(), arguments);
        let reader = external_reader::ExternalResourceReader::new(process, &scheme);
        self.resource_reader(scheme, reader)
    }

    /// The reader process for `executable` and `arguments`, shared with the
    /// readers already registered for the same command.
    #[cfg(feature = "external-readers")]
    fn external_process(
        &self,
        executable: std::path::PathBuf,
        arguments: impl IntoIterator<Item = impl Into<String>>,
    ) -> std::sync::Arc<external_reader::ExternalReaderProcess> {
        let arguments: Vec<String> = arguments.into_iter().map(Into::into).collect();
        let existing = self
            .module_readers
            .iter()
            .map(|(_, reader)| reader.external_process())
            .chain(
                self.resource_readers
                    .iter()
                    .map(|(_, reader)| reader.external_process()),
            )
            .flatten()
            .find(|process| process.command() == (&executable, arguments.as_slice()));
        existing.unwrap_or_else(|| {
            std::sync::Arc::new(external_reader::ExternalReaderProcess::new(
                executable, arguments,
            ))
        })
    }

    /// Seed the package cache with content the host already has, instead of
    /// fetching it. Requires [`package_cache_dir`](Self::package_cache_dir).
    pub fn preload_package(
        mut self,
        url: impl Into<String>,
        extension: impl Into<String>,
        bytes: impl Into<std::borrow::Cow<'static, [u8]>>,
    ) -> Self {
        self.preloaded_packages.push(PreloadedPackage {
            url: url.into(),
            extension: extension.into(),
            bytes: bytes.into(),
        });
        self
    }

    /// Build a configured evaluator for direct source evaluation.
    ///
    /// A package that fails to preload is skipped and fetched normally.
    pub fn build(self) -> Evaluator {
        #[cfg(all(feature = "reqwest", feature = "http"))]
        let (capabilities, agent) = match self.client {
            Some(client) => (Some(NativeCapabilities::with_lazy_client(client)), None),
            None => (None, self.agent),
        };
        #[cfg(all(feature = "reqwest", not(feature = "http")))]
        let capabilities = match self.client {
            Some(client) => NativeCapabilities::with_lazy_client(client),
            None => NativeCapabilities::new(),
        };
        #[cfg(all(feature = "http", not(feature = "reqwest")))]
        let agent = self.agent;
        #[cfg(all(feature = "http", feature = "reqwest"))]
        let capabilities = capabilities.unwrap_or_else(|| match agent {
            Some(agent) => NativeCapabilities::with_http_agent(agent),
            None => NativeCapabilities::new(),
        });
        #[cfg(all(feature = "http", not(feature = "reqwest")))]
        let capabilities = match agent {
            Some(agent) => NativeCapabilities::with_http_agent(agent),
            None => NativeCapabilities::new(),
        };
        #[cfg(not(any(feature = "http", feature = "reqwest")))]
        let capabilities = NativeCapabilities::new();
        let mut evaluator = Evaluator::with_capabilities(capabilities);
        evaluator.set_http_rewrites(&self.http_rewrites);
        if let Some(cache_dir) = self.package_cache_dir {
            evaluator.set_package_cache_dir(cache_dir);
        }
        evaluator.set_offline(self.offline);
        evaluator.set_module_path(self.module_path);
        if let Some(resources) = self.allowed_resources {
            evaluator.set_allowed_resources(resources);
        } else if !self.resource_readers.is_empty() {
            let mut resources: Vec<String> = eval::DEFAULT_ALLOWED_RESOURCES
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            for (scheme, _) in &self.resource_readers {
                resources.push(format!("{scheme}:"));
            }
            evaluator.set_allowed_resources(resources);
        }
        if let Some(modules) = self.allowed_modules {
            evaluator.set_allowed_modules(modules);
        }
        if let Some(environment) = self.environment {
            evaluator.set_environment_variables(environment);
        }
        evaluator.set_external_properties(self.external_properties);
        for package in &self.preloaded_packages {
            let _ = evaluator.preload_package(&package.url, &package.extension, &package.bytes);
        }
        for (scheme, reader) in self.module_readers {
            if let Err(error) = evaluator.set_module_reader_arc(&scheme, reader) {
                evaluator.set_setup_error(error);
            }
        }
        for (scheme, reader) in self.resource_readers {
            if let Err(error) = evaluator.set_resource_reader_arc(&scheme, reader) {
                evaluator.set_setup_error(error);
            }
        }
        evaluator
    }

    /// Evaluate a Pkl file and return its JSON value.
    pub fn eval_to_json(self, path: &Path) -> Result<serde_json::Value> {
        Ok(self.eval(path)?.json)
    }

    /// Evaluate a Pkl file and render its `output.text`, or its default PCF output.
    pub fn eval_to_text(self, path: &Path) -> Result<String> {
        let mut evaluator = self.build();
        evaluator.set_base_path(path.parent().unwrap_or(Path::new(".")));
        evaluator.eval_file_text_blocking(path)
    }

    /// Evaluate a Pkl file and return its JSON and environment dependencies.
    pub fn eval(self, path: &Path) -> Result<EvalOutcome> {
        Ok(self.eval_with_cancel(path, None)?.0)
    }

    /// Like [`eval`](Self::eval), also returning the files the evaluation
    /// read as resources.
    pub fn eval_with_resource_reads(self, path: &Path) -> Result<(EvalOutcome, ResourceReads)> {
        self.eval_with_cancel(path, None)
    }

    fn eval_with_cancel(
        self,
        path: &Path,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<(EvalOutcome, ResourceReads)> {
        let mut evaluator = self.build();
        if let Some(cancel) = cancel {
            evaluator.set_cancel_flag(cancel);
        }
        evaluator.set_base_path(path.parent().unwrap_or(Path::new(".")));
        let json = evaluator.eval_file_json_blocking(path)?;
        let reads = evaluator.take_resource_reads();
        let outcome = EvalOutcome {
            json,
            env_reads: evaluator.take_env_reads(),
        };
        Ok((outcome, reads))
    }

    /// [`eval_to_json`](Self::eval_to_json) on tokio's blocking thread pool.
    /// Must be called from within a tokio runtime.
    #[cfg(feature = "async")]
    pub async fn eval_to_json_async(self, path: &Path) -> Result<serde_json::Value> {
        Ok(self.eval_async(path).await?.json)
    }

    /// [`eval`](Self::eval) on tokio's blocking thread pool, so the
    /// synchronous evaluation does not block the caller's runtime. Must be
    /// called from within a tokio runtime.
    ///
    /// Dropping the returned future (for example on a timeout) cancels the
    /// evaluation: it stops at its next expression, read or fetch, and starts
    /// no further downloads.
    #[cfg(feature = "async")]
    pub async fn eval_async(self, path: &Path) -> Result<EvalOutcome> {
        /// Cancels the evaluation when the future holding it is dropped.
        struct CancelOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);

        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }

        let path = path.to_path_buf();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _guard = CancelOnDrop(cancel.clone());
        let task = tokio::task::spawn_blocking(move || self.eval_with_cancel(&path, Some(cancel)));
        match task.await {
            Ok(result) => result.map(|(outcome, _)| outcome),
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => Err(Error::eval(format!("evaluation task failed: {error}"))),
        }
    }
}

/// Evaluate a Pkl file with options and return its result and dependencies.
#[cfg(feature = "native-io")]
pub fn eval_with_options(path: &Path, options: EvalOptions) -> Result<EvalOutcome> {
    let builder = EvaluatorBuilder::new().http_rewrites(options.http_rewrites);
    #[cfg(feature = "http")]
    let builder = match options.agent {
        Some(agent) => builder.http_agent(agent),
        None => builder,
    };
    builder.eval(path)
}

/// Analyze imports of a pkl file, returning all transitive local file dependencies.
#[cfg(feature = "native-io")]
pub fn analyze_imports(path: &Path) -> Result<Vec<std::path::PathBuf>> {
    let mut results = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut seen_results = std::collections::HashSet::new();
    analyze_imports_inner(path, &mut visited, &mut seen_results, &mut results)?;
    Ok(results)
}

#[cfg(feature = "native-io")]
fn analyze_imports_inner(
    path: &Path,
    visited: &mut std::collections::HashSet<std::path::PathBuf>,
    seen_results: &mut std::collections::HashSet<std::path::PathBuf>,
    results: &mut Vec<std::path::PathBuf>,
) -> Result<()> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canonical) {
        return Ok(());
    }
    let source = std::fs::read_to_string(path).map_err(|e| Error::Io(path.to_path_buf(), e))?;
    let tokens = lexer::lex_named(&source, &path.display().to_string())?;
    let imports = parser::collect_imports(&tokens);
    let base = path.parent().unwrap_or(Path::new("."));
    for uri in imports {
        let mut local_imports = Vec::new();
        if uri.starts_with("file:") {
            local_imports.push(eval::file_uri_path(&uri)?);
        } else if !uri.contains("://") {
            if uri.contains('*') {
                // Expand glob patterns to actual files
                if let Ok(expanded) = eval::expand_glob(base, &uri) {
                    local_imports.extend(expanded);
                }
            } else if let Some(triple_dot) = eval::parse_triple_dot_path(&uri)? {
                let exists = |candidate: &Path| Ok(candidate.exists());
                // `analyze_imports` uses the native file system, so resolve a
                // relative entry path before walking its ancestor directories.
                let path = if path.is_relative() {
                    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
                } else {
                    path.to_path_buf()
                };
                local_imports.extend(eval::resolve_triple_dot(&path, triple_dot, None, exists)?);
            } else {
                local_imports.push(base.join(&uri));
            }
        }
        for import_path in local_imports {
            if !import_path.exists() {
                continue;
            }
            let result_key = import_path
                .canonicalize()
                .unwrap_or_else(|_| import_path.clone());
            if seen_results.insert(result_key) {
                results.push(import_path.clone());
            }
            analyze_imports_inner(&import_path, visited, seen_results, results)?;
        }
    }
    Ok(())
}
