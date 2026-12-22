//! Resource readers.  Resolution and authorization happen before any host IO.

use super::*;

pub(crate) const DEFAULT_ALLOWED_RESOURCES: &[&str] = &[
    "prop:",
    "env:",
    "file:",
    "modulepath:",
    "package:",
    "projectpackage:",
    "https:",
];

impl Evaluator {
    pub(super) fn eval_read(&mut self, uri: &str, module: &Path, nullable: bool) -> Result<Value> {
        match self.read_resource(uri, module)? {
            Some(value) => Ok(value),
            None if nullable => Ok(Value::Null),
            None => Err(Error::Eval(format!("Cannot find resource `{uri}`."))),
        }
    }

    fn read_resource(&mut self, uri: &str, module: &Path) -> Result<Option<Value>> {
        let target = self.resolve_resource(uri, module)?;
        // Absence never comes from the cache: a reader may serve a URI whose
        // cache key matches the fixed key an unreadable target would use.
        if matches!(target, Target::Unreadable) {
            return Ok(None);
        }
        // Recorded before the lookup, so that a missing file is reported too:
        // creating it changes what the evaluation sees.
        if let Target::File { path, .. } = &target {
            self.record_resource_file(path);
        }
        let cache_key = target.cache_key();
        if let Some(value) = self.resource_cache.get(&cache_key) {
            return Ok(Some(value.clone()));
        }
        let value = match target {
            Target::Env(name) => Ok(self.env_var(&name)?.map(|v| Value::String(v.into()))),
            Target::Prop(name) => Ok(self
                .external_properties
                .get(&name)
                .cloned()
                .map(|v| Value::String(v.into()))),
            Target::File { path, uri } => {
                if !self.resource_path_exists_io(&path)? {
                    return Ok(None);
                }
                match self.resource_read_bytes_io(&path) {
                    Ok(bytes) => Ok(Some(resource_value(&uri, &bytes))),
                    Err(Error::Io(_, error)) if error.kind() == std::io::ErrorKind::NotFound => {
                        Ok(None)
                    }
                    Err(error) => Err(error),
                }
            }
            Target::Remote(uri) => match self.read_remote_resource(&uri) {
                Ok(bytes) => Ok(Some(resource_value(&uri, &bytes))),
                Err(Error::ImportNotFound(_)) => Ok(None),
                Err(Error::Io(_, error)) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(None)
                }
                Err(error) => Err(error),
            },
            Target::Reader(uri) => {
                let scheme = uri_scheme(&uri).unwrap_or_default();
                let reader = Arc::clone(&self.resource_readers[scheme]);
                self.check_cancelled()?;
                Ok(reader
                    .read_resource(&uri)?
                    .map(|bytes| resource_value(&uri, &bytes)))
            }
            Target::Unreadable => Ok(None),
        };
        if let Some(value) = value? {
            self.resource_cache.insert(cache_key, value.clone());
            Ok(Some(value))
        } else {
            Ok(None)
        }
    }

    fn read_remote_resource(&mut self, uri: &str) -> Result<Vec<u8>> {
        if !uri.starts_with("package://") {
            if self.offline {
                return Err(Error::Eval(format!(
                    "offline mode prevented HTTP fetch for {uri}"
                )));
            }
            return self.fetch_bytes_io(self.rewrite_url(uri).as_ref());
        }
        match self.resolve_package(uri)? {
            PackageSource::Direct { url, .. } => self.fetch_package_bytes(&url, "pkl"),
            PackageSource::Zip(zip_url, entry) => {
                #[cfg(feature = "package-zip")]
                {
                    let dir = self.extract_package_zip(&zip_url)?;
                    self.resource_read_bytes_io(&dir.join(entry))
                }
                #[cfg(not(feature = "package-zip"))]
                {
                    let _ = (zip_url, entry);
                    Err(Error::Unsupported(
                        "package zip resources require pklr's 'package-zip' feature".into(),
                    ))
                }
            }
        }
    }

    fn resolve_resource(&mut self, uri: &str, module: &Path) -> Result<Target> {
        // Parse and normalize explicit file URIs before their allowlist check.
        // Checking the spelling first would let `/safe/../secret` (including
        // percent-encoded dot segments) escape an allowed directory.
        if uri_scheme(uri) == Some("file") {
            let path = absolute_clean(&self.host_absolute_path(file_uri_path(uri)?));
            let normalized = file_uri(&path);
            self.check_resource_allowed(&normalized)?;
            return Ok(Target::File {
                path,
                uri: normalized,
            });
        }
        let absolute = match uri_scheme(uri) {
            Some(_) => uri.to_string(),
            None => match resolve_remote_relative(module, uri)
                .or_else(|| self.reader_relative_uri(module, uri))
            {
                Some(remote) => remote,
                None => {
                    // When no file URI can possibly be allowed, fail before
                    // resolving a relative path through a capability.
                    if !self
                        .allowed_resources
                        .iter()
                        .any(|prefix| uri_scheme(prefix) == Some("file"))
                    {
                        self.check_resource_allowed("file:")?;
                    }
                    let path = self.resolve_resource_local_path(module, uri)?;
                    let path = absolute_clean(&self.host_absolute_path(path));
                    let normalized = file_uri(&path);
                    self.check_resource_allowed(&normalized)?;
                    return Ok(Target::File {
                        path,
                        uri: normalized,
                    });
                }
            },
        };
        // Pkl matches a `modulepath:` URI in its normalized spelling, so that
        // `modulepath:/sub/../x` cannot escape an allowed `modulepath:/sub/`.
        let absolute = match uri_scheme(&absolute) {
            Some("modulepath") => normalize_module_path_uri(&absolute)?.unwrap_or(absolute),
            _ => absolute,
        };
        self.check_resource_allowed(&absolute)?;
        let scheme = uri_scheme(&absolute).unwrap_or_default();
        let value = &absolute[scheme.len() + 1..];
        Ok(match scheme {
            "env" => Target::Env(percent_decode(value)),
            "prop" => Target::Prop(percent_decode(value)),
            "file" => Target::File {
                path: file_uri_path(&absolute)?,
                uri: absolute,
            },
            "http" | "https" | "package" => Target::Remote(absolute),
            "modulepath" => match self.module_path_resource(&absolute)? {
                Some((path, uri)) => Target::File { path, uri },
                None => Target::Unreadable,
            },
            scheme if self.resource_readers.contains_key(scheme) => Target::Reader(absolute),
            _ => Target::Unreadable,
        })
    }

    pub(super) fn check_resource_allowed(&self, uri: &str) -> Result<()> {
        // Schemes are case-sensitive in Pkl.  A prefix is compared after a
        // file URI has been normalized; this prevents `../` allowlist escapes.
        if self.allowed_resources.iter().any(|prefix| {
            if uri_scheme(uri) == Some("file") && uri_scheme(prefix) == Some("file") {
                return file_allowlist_matches(uri, prefix);
            }
            if uri.starts_with(prefix) {
                return true;
            }
            false
        }) {
            return Ok(());
        }
        Err(Error::Eval(format!(
            "Refusing to read resource `{uri}` because it does not match any entry in the resource allowlist."
        )))
    }

    fn env_var(&mut self, name: &str) -> Result<Option<String>> {
        let value = match &self.environment {
            Some(env) => env.get(name).cloned(),
            None => self.read_env_io(name)?,
        };
        self.env_reads.insert(name.to_string(), value.clone());
        Ok(value)
    }

    /// Give native paths their canonical absolute spelling while leaving a
    /// capability's virtual relative namespace untouched. Native
    /// canonicalization produces an absolute path; sandbox capabilities can
    /// return their own virtual path unchanged.
    pub(super) fn host_absolute_path(&mut self, path: PathBuf) -> PathBuf {
        if path.is_absolute() {
            path
        } else {
            self.canonicalize_io(&path).unwrap_or(path)
        }
    }

    /// Reports `path` as looked for, under an absolute spelling. Files inside
    /// an extracted package are left out: their directory is removed with the
    /// evaluator, and the package's version already pins their contents.
    pub(super) fn record_resource_file(&mut self, path: &Path) {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            // Not by canonicalizing `path`, which fails for a missing file.
            self.host_absolute_path(PathBuf::from(".")).join(path)
        };
        if self.in_extracted_package(&path) {
            return;
        }
        // Kept as looked up, as cleaning `link/..` would name another file,
        // unless that spelling runs through a package's temporary directory.
        let path = if self.spelled_in_package(&path) {
            self.resolve_as_far_as_exists(&path)
        } else {
            path
        };
        self.resource_reads.files.insert(path);
    }

    /// Whether `path` is written as going through a package's temporary
    /// directory, wherever it leads.
    fn spelled_in_package(&self, path: &Path) -> bool {
        #[cfg(feature = "package-zip")]
        return self.package_dirs.values().any(|dir| path.starts_with(dir));
        #[cfg(not(feature = "package-zip"))]
        {
            let _ = path;
            false
        }
    }

    /// `path` with links and `..` resolved as the file system would, as far
    /// as it exists.
    #[cfg_attr(not(feature = "package-zip"), allow(dead_code))]
    fn resolve_as_far_as_exists(&mut self, path: &Path) -> PathBuf {
        for ancestor in path.ancestors() {
            if let Ok(found) = self.canonicalize_io(ancestor) {
                let rest = path.strip_prefix(ancestor).unwrap_or(Path::new(""));
                return absolute_clean(&found.join(rest));
            }
        }
        absolute_clean(path)
    }

    /// Reports a `read*` glob. One that starts inside an extracted package is
    /// reported only if it searches outside, from the directory it reaches.
    fn record_resource_glob(&mut self, base: &Path, pattern: &str) -> Result<()> {
        if !self.spelled_in_package(base) && !self.in_extracted_package(base) {
            self.resource_reads
                .globs
                .insert((base.to_path_buf(), pattern.to_string()));
            return Ok(());
        }
        let (prefix, parts) = split_glob_pattern(pattern)?;
        // Resolved, since the package directory will not be there later to
        // climb out of, or to hold the link that led out.
        if parts.is_empty() {
            let file = self.resolve_as_far_as_exists(&base.join(pattern));
            self.record_resource_file(&file);
            return Ok(());
        }
        let start = self.resolve_as_far_as_exists(&base.join(prefix));
        if !self.in_extracted_package(&start) {
            let rest: Vec<&str> = parts.iter().map(|(part, _)| *part).collect();
            self.resource_reads.globs.insert((start, rest.join("/")));
        }
        Ok(())
    }

    fn in_extracted_package(&mut self, path: &Path) -> bool {
        #[cfg(feature = "package-zip")]
        {
            if self.package_dirs.is_empty() {
                return false;
            }
            let path = self.resolve_as_far_as_exists(path);
            let dirs: Vec<PathBuf> = self.package_dirs.values().cloned().collect();
            dirs.iter().any(|dir| {
                path.starts_with(dir)
                    || self
                        .canonicalize_io(dir)
                        .is_ok_and(|dir| path.starts_with(dir))
            })
        }
        #[cfg(not(feature = "package-zip"))]
        {
            let _ = path;
            false
        }
    }

    /// Resolve a triple-dot resource while checking each actual candidate
    /// before asking the host whether that candidate exists.
    fn resolve_resource_local_path(&mut self, module: &Path, uri: &str) -> Result<PathBuf> {
        let Some(triple_dot) = parse_triple_dot_path(uri)? else {
            // Resolve the module's directory, not the target: canonicalizing a
            // missing resource would fail and lose a valid native base path.
            // As in pkl, an absolute path keeps its spelling: resolving its
            // symlinks would move it out of an allowlist that names it.
            let parent = module_dir(module.parent().unwrap_or(Path::new(".")));
            return Ok(self.host_absolute_path(parent.to_path_buf()).join(uri));
        };
        #[cfg_attr(not(feature = "package-zip"), allow(unused_mut))]
        let mut module = self.host_absolute_path(module.to_path_buf());
        #[cfg(feature = "package-zip")]
        let root = {
            // A package is a temporary directory no allowlist names by its
            // spelling, so search it by resolved paths: a module in it may
            // be spelled through symlinks or `..`, which cannot bound a
            // search.
            let resolved = self
                .canonicalize_io(&module)
                .unwrap_or_else(|_| module.clone());
            let spelled = absolute_clean(&module);
            let roots: Vec<PathBuf> = self.package_dirs.values().cloned().collect();
            let mut bound = None;
            // A link in a package may lead out of it: such a module is
            // searched from where it resolves to, never upward from inside.
            let mut in_package = false;
            for dir in roots {
                let root = self.canonicalize_io(&dir).unwrap_or_else(|_| dir.clone());
                in_package |= spelled.starts_with(&dir) || spelled.starts_with(&root);
                if bound.is_none() && resolved.starts_with(&root) {
                    bound = Some(root);
                }
            }
            if in_package || bound.is_some() {
                module = resolved;
            }
            bound
        };
        #[cfg(not(feature = "package-zip"))]
        let root: Option<PathBuf> = None;
        let found = resolve_triple_dot(&module, triple_dot, root.as_deref(), |candidate| {
            self.check_resource_allowed(&file_uri(&absolute_clean(candidate)))?;
            self.record_resource_file(candidate);
            self.resource_path_exists_io(candidate)
        })?;
        Ok(found.unwrap_or_else(|| module.parent().unwrap_or(Path::new(".")).join(uri)))
    }

    pub(super) fn eval_read_glob(&mut self, pattern: &str, module: &Path) -> Result<Value> {
        // Resource globs never support triple-dot lookup; reject it before
        // resolving a path or listing any ancestor directory.
        if parse_triple_dot_path(pattern)?.is_some() {
            return Err(Error::Eval(
                "Cannot combine resource globs with triple-dot module URIs.".into(),
            ));
        }
        // Relative resources in an HTTP/package module are remote-relative,
        // never paths in the evaluator process' filesystem namespace.
        let resolved_remote = uri_scheme(pattern)
            .is_none()
            .then(|| {
                resolve_remote_relative(module, pattern)
                    .or_else(|| self.reader_relative_uri(module, pattern))
            })
            .flatten();
        let pattern = resolved_remote.as_deref().unwrap_or(pattern);
        let mut out = ObjectMap::default();
        match uri_scheme(pattern) {
            Some("env") | Some("prop") => {
                self.check_resource_allowed(pattern)?;
                let glob = GlobPart::compile(pattern, pattern)?;
                let env = uri_scheme(pattern) == Some("env");
                let entries: Vec<(String, String)> = if env {
                    match &self.environment {
                        Some(values) => {
                            values.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
                        }
                        None => self.capabilities.env_vars()?,
                    }
                } else {
                    self.external_properties
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                };
                for (name, value) in entries {
                    if env {
                        self.env_reads.insert(name.clone(), Some(value.clone()));
                    }
                    let key = format!(
                        "{}:{}",
                        if env { "env" } else { "prop" },
                        percent_encode(&name)
                    );
                    if glob.matches(&key) {
                        out.insert(key.into(), Value::String(value.into()));
                    }
                }
            }
            None | Some("file") => {
                let (base, glob, file_keys) = if uri_scheme(pattern) == Some("file") {
                    let path = file_uri_path(pattern)?;
                    let normalized = file_uri(&absolute_clean(&path));
                    self.check_resource_allowed(&normalized)?;
                    let (base, glob) = file_glob_base_and_pattern(&path);
                    (base, glob, true)
                } else {
                    let base = absolute_clean(&self.host_absolute_path(
                        module_dir(module.parent().unwrap_or(Path::new("."))).to_path_buf(),
                    ));
                    // Validate the resolved, normalized pattern before globbing.
                    self.check_resource_allowed(&file_uri(&absolute_clean(&base.join(pattern))))?;
                    (base, pattern.to_string(), false)
                };
                self.record_resource_glob(&base, &glob)?;
                for path in self.resource_glob_io(&base, &glob)? {
                    let path = absolute_clean(&self.host_absolute_path(path));
                    let uri = file_uri(&path);
                    self.check_resource_allowed(&uri)?;
                    // Pkl keys explicit file globs by the same normalized,
                    // percent-encoded URI exposed by the resource itself.
                    let key = if file_keys {
                        uri.clone()
                    } else if pattern.starts_with("./") {
                        // Keys keep the pattern's own `./` prefix.
                        format!("./{}", relative_glob_key(&path, &base))
                    } else {
                        relative_glob_key(&path, &base)
                    };
                    self.record_resource_file(&path);
                    out.insert(
                        key.into(),
                        resource_value(&uri, &self.resource_read_bytes_io(&path)?),
                    );
                }
            }
            Some(scheme) => {
                self.check_resource_allowed(pattern)?;
                return Err(Error::Eval(format!(
                    "Cannot expand glob pattern `{pattern}` because scheme `{scheme}` is not globbable."
                )));
            }
        }
        Ok(Value::Object(Arc::new(out), None))
    }
}

enum Target {
    Env(String),
    Prop(String),
    File {
        path: PathBuf,
        uri: String,
    },
    Remote(String),
    /// A URI under a scheme with a resource reader.
    Reader(String),
    Unreadable,
}

impl Target {
    fn cache_key(&self) -> String {
        match self {
            Self::Env(name) => format!("env:{name}"),
            Self::Prop(name) => format!("prop:{name}"),
            Self::File { uri, .. } | Self::Remote(uri) | Self::Reader(uri) => uri.clone(),
            Self::Unreadable => "unreadable:".to_string(),
        }
    }
}

pub(super) fn uri_scheme(uri: &str) -> Option<&str> {
    let colon = uri.find(':')?;
    let scheme = &uri[..colon];
    (scheme
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
    .then_some(scheme)
}

/// Convert a Pkl `file:` URI to its host path.
///
/// Module resolution uses the same conversion as resources so percent escapes,
/// Windows drive URIs, and file authorities have one consistent meaning.
pub(crate) fn file_uri_path(uri: &str) -> Result<PathBuf> {
    let rest = uri
        .strip_prefix("file:")
        .ok_or_else(|| Error::Eval(format!("Resource URI `{uri}` has invalid syntax.")))?;
    let path = rest
        .strip_prefix("//")
        .and_then(|s| s.find('/').map(|i| &s[i..]))
        .unwrap_or(rest);
    // `file://server/share` identifies a UNC path on Windows. Keep the
    // authority in that case; `localhost` remains the local host and keeps
    // the pre-existing absolute-path interpretation. Other platforms retain
    // their existing resource URI behavior.
    #[cfg(windows)]
    let path = rest
        .strip_prefix("//")
        .and_then(|authority_and_path| authority_and_path.split_once('/'))
        .filter(|(authority, _)| {
            !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost")
        })
        .map(|(authority, path)| format!("//{authority}/{path}"))
        .unwrap_or_else(|| path.to_owned());
    if !path.starts_with('/') {
        return Err(Error::Eval(format!(
            "Resource URI `{uri}` has invalid syntax. File URIs must have a path that starts with `/` (e.g. file:/path/to/my_resource)."
        )));
    }
    #[cfg(windows)]
    let path = percent_decode(&path);
    #[cfg(not(windows))]
    let path = percent_decode(path);
    #[cfg(windows)]
    let path = path
        .strip_prefix('/')
        .filter(|path| {
            path.as_bytes().len() >= 2
                && path.as_bytes()[0].is_ascii_alphabetic()
                && path.as_bytes()[1] == b':'
        })
        .unwrap_or(&path);
    Ok(PathBuf::from(path))
}

pub(super) fn file_uri(path: &Path) -> String {
    let path = percent_encode(&normalize_pkl_path(&path.to_string_lossy()));
    if path.len() >= 2 && path.as_bytes()[0].is_ascii_alphabetic() && path.as_bytes()[1] == b':' {
        format!("file:///{path}")
    } else {
        format!("file://{path}")
    }
}

fn file_glob_base_and_pattern(path: &Path) -> (PathBuf, String) {
    #[cfg(windows)]
    {
        use std::path::Component;

        let mut base = PathBuf::new();
        let mut components = path.components();
        if let Some(Component::Prefix(prefix)) = components.next() {
            base.push(prefix.as_os_str());
        }
        if let Some(Component::RootDir) = components.next() {
            base.push(Path::new("\\"));
        }
        return (
            base,
            normalize_pkl_path(&components.as_path().to_string_lossy()),
        );
    }
    #[cfg(not(windows))]
    {
        (
            PathBuf::from("/"),
            path.strip_prefix("/")
                .unwrap_or(path)
                .to_string_lossy()
                .to_string(),
        )
    }
}
pub(super) fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric()
                || matches!(b, b'/' | b'.' | b'-' | b'_' | b'~' | b'*' | b':')
            {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
pub(super) fn percent_decode(text: &str) -> String {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            let b = high << 4 | low;
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
pub(super) fn absolute_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                if out.components().next_back().is_some_and(|component| {
                    !matches!(
                        component,
                        std::path::Component::ParentDir
                            | std::path::Component::RootDir
                            | std::path::Component::Prefix(_)
                    )
                }) {
                    out.pop();
                } else if !out.has_root() {
                    out.push(component);
                }
            }
            std::path::Component::CurDir => {}
            _ => out.push(component),
        }
    }
    out
}

/// A resource glob key remains relative to its importing module, even when a
/// literal `..` prefix walks above that directory.
fn relative_glob_key(path: &Path, base: &Path) -> String {
    let path: Vec<_> = path.components().collect();
    let base: Vec<_> = base.components().collect();
    let shared = path.iter().zip(&base).take_while(|(a, b)| a == b).count();
    let mut key = PathBuf::new();
    for _ in shared..base.len() {
        key.push("..");
    }
    for component in &path[shared..] {
        key.push(component.as_os_str());
    }
    normalize_pkl_path(&key.to_string_lossy())
}

/// Match normalized file allowlist entries. A trailing slash declares a
/// directory prefix; other prefixes retain the builder's documented URI
/// prefix semantics.
fn file_allowlist_matches(uri: &str, prefix: &str) -> bool {
    if prefix == "file:" {
        return true;
    }
    let Ok(path) = file_uri_path(prefix) else {
        return false;
    };
    let directory = prefix.ends_with('/');
    let prefix = file_uri(&absolute_clean(&path));
    if !directory || prefix == "file:///" || prefix.ends_with(":/") {
        return uri.starts_with(&prefix);
    }
    uri == prefix
        || uri
            .strip_prefix(&prefix)
            .is_some_and(|remaining| remaining.starts_with('/'))
}
pub(super) fn resource_value(uri: &str, bytes: &[u8]) -> Value {
    let mut map = ObjectMap::default();
    map.insert("uri".into(), Value::String(uri.into()));
    map.insert(
        "text".into(),
        Value::String(String::from_utf8_lossy(bytes).into()),
    );
    map.insert("base64".into(), Value::String(base64(bytes).into()));
    super::stdlib::typed_object("Resource", map)
}
fn base64(bytes: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut o = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16
            | ((c.get(1).copied().unwrap_or(0) as u32) << 8)
            | c.get(2).copied().unwrap_or(0) as u32;
        o.push(A[(n >> 18) as usize & 63] as char);
        o.push(A[(n >> 12) as usize & 63] as char);
        o.push(if c.len() > 1 {
            A[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        o.push(if c.len() > 2 {
            A[n as usize & 63] as char
        } else {
            '='
        });
    }
    o
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn file_uri_path_preserves_unc_authority() {
        let path = super::file_uri_path("file://server/share/Config%20One.pkl").unwrap();
        assert_eq!(
            path,
            std::path::PathBuf::from(r"\\server\share\Config One.pkl")
        );
    }
}

#[cfg(all(test, feature = "native-io", feature = "package-zip"))]
mod package_read_tests {
    use super::*;

    #[test]
    fn package_reads_report_only_what_lies_outside_the_package() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let root = temp.join("pklr_package_reads");
        let package = root.join("package");
        let mut evaluator = Evaluator::new();
        evaluator
            .package_dirs
            .insert("package.zip".into(), package.clone());

        evaluator.record_resource_file(&package.join("inside.txt"));
        evaluator.record_resource_glob(&package, "*.txt").unwrap();
        evaluator
            .record_resource_glob(&package, "data/*.txt")
            .unwrap();
        assert_eq!(*evaluator.resource_reads(), Default::default());

        evaluator
            .record_resource_glob(&package, "../shared/*.txt")
            .unwrap();
        evaluator
            .record_resource_glob(&package, "../literal.txt")
            .unwrap();
        let reads = evaluator.resource_reads();
        assert_eq!(
            reads.globs,
            [(root.join("shared"), "*.txt".to_string())].into()
        );
        assert_eq!(reads.files, [root.join("literal.txt")].into());
    }

    #[cfg(unix)]
    #[test]
    fn package_links_are_followed_before_climbing_out() {
        let root = std::env::temp_dir().join(format!("pklr_package_links_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("package")).unwrap();
        std::fs::create_dir_all(root.join("outside/dir")).unwrap();
        let root = root.canonicalize().unwrap();
        let package = root.join("package");
        std::os::unix::fs::symlink(root.join("outside/dir"), package.join("link")).unwrap();
        let mut evaluator = Evaluator::new();
        evaluator
            .package_dirs
            .insert("package.zip".into(), package.clone());

        let linked = package.join("link");
        evaluator.record_resource_glob(&linked, "../*.txt").unwrap();
        evaluator
            .record_resource_glob(&linked, "../literal.txt")
            .unwrap();
        evaluator.record_resource_file(&linked.join("../read.txt"));

        let reads = evaluator.resource_reads();
        assert_eq!(
            reads.globs,
            [(root.join("outside"), "*.txt".to_string())].into()
        );
        assert_eq!(
            reads.files,
            [
                root.join("outside/literal.txt"),
                root.join("outside/read.txt")
            ]
            .into()
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
