mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use pklr::{EvalCapabilities, Evaluator};

#[derive(Clone, Default)]
struct MemoryCacheCapabilities {
    files: Arc<Mutex<HashMap<PathBuf, Vec<u8>>>>,
}

fn not_found(path: &Path) -> pklr::Error {
    pklr::Error::Io(
        path.to_path_buf(),
        std::io::Error::from(std::io::ErrorKind::NotFound),
    )
}

impl EvalCapabilities for MemoryCacheCapabilities {
    fn read_to_string(&mut self, path: &Path) -> pklr::Result<String> {
        let bytes = self.read_bytes(path)?;
        String::from_utf8(bytes).map_err(|error| pklr::Error::Eval(error.to_string()))
    }

    fn path_exists(&mut self, path: &Path) -> pklr::Result<bool> {
        Ok(self.files.lock().unwrap().contains_key(path))
    }

    fn canonicalize(&mut self, path: &Path) -> pklr::Result<PathBuf> {
        Ok(path.to_path_buf())
    }

    fn read_bytes(&mut self, path: &Path) -> pklr::Result<Vec<u8>> {
        let bytes = self.files.lock().unwrap().get(path).cloned();
        bytes.ok_or_else(|| not_found(path))
    }

    fn create_dir_all(&mut self, _path: &Path) -> pklr::Result<()> {
        Ok(())
    }

    fn write_atomic(&mut self, path: &Path, bytes: &[u8]) -> pklr::Result<()> {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), bytes.to_vec());
        Ok(())
    }

    fn read_env(&mut self, _name: &str) -> pklr::Result<Option<String>> {
        Ok(None)
    }

    fn fetch_text(&mut self, url: &str) -> pklr::Result<String> {
        Err(pklr::Error::Unsupported(url.to_string()))
    }

    fn fetch_bytes(&mut self, url: &str) -> pklr::Result<Vec<u8>> {
        Err(pklr::Error::Unsupported(url.to_string()))
    }

    fn temp_dir(&mut self, prefix: &str) -> pklr::Result<PathBuf> {
        Ok(PathBuf::from(prefix))
    }

    fn glob(&mut self, _base: &Path, _pattern: &str) -> pklr::Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }
}

fn spawn_test_http_server(path: &'static str, body: &'static str) -> String {
    spawn_test_http_bytes_server(path, body.as_bytes().to_vec())
}

fn spawn_test_http_bytes_server(path: &'static str, body: Vec<u8>) -> String {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let request_path = request_line.split_whitespace().nth(1).unwrap_or("/");
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
        }
        let response = if request_path == path {
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .into_bytes();
            response.extend_from_slice(&body);
            response
        } else {
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        };
        stream.write_all(&response).unwrap();
    });
    format!("http://127.0.0.1:{port}")
}

fn package_zip(name: &str, contents: &str) -> Vec<u8> {
    package_zip_entries(&[(name, contents)])
}

fn package_zip_entries(entries: &[(&str, &str)]) -> Vec<u8> {
    use std::io::Write;

    let mut bytes = Vec::new();
    let mut archive = zip::ZipWriter::new(std::io::Cursor::new(&mut bytes));
    for (name, contents) in entries {
        archive
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(contents.as_bytes()).unwrap();
    }
    archive.finish().unwrap();
    bytes
}

#[test]
fn import_analysis_is_synchronous() {
    let dir = std::env::temp_dir().join(format!("pklr_test_native_imports_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dependency = dir.join("dependency.pkl");
    let main = dir.join("main.pkl");
    std::fs::write(&dependency, "answer = 42\n").unwrap();
    std::fs::write(
        &main,
        "import \"dependency.pkl\" as dependency\nanswer = dependency.answer\n",
    )
    .unwrap();

    let imports = pklr::analyze_imports(&main).unwrap();

    assert_eq!(imports, vec![dependency]);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn configured_evaluation_returns_environment_reads() {
    let base = spawn_test_http_server("/Imported.pkl", "value = 42\n");
    let dir = std::env::temp_dir().join(format!("pklr_test_native_http_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.pkl");
    std::fs::write(
        &path,
        "import \"https://example.com/Imported.pkl\" as Imported\nresult = Imported.value\nenvironment = read?(\"env:PATH\")\n",
    )
    .unwrap();

    let outcome = pklr::eval_with_options(
        &path,
        pklr::EvalOptions {
            http_rewrites: vec![format!("https://example.com/={base}/")],
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(outcome.json["result"], 42);
    assert_eq!(
        outcome.env_reads.get("PATH"),
        Some(&std::env::var("PATH").ok())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn default_evaluator_fetches_http() {
    let base = spawn_test_http_server("/Imported.pkl", "value = 42\n");
    let dir = std::env::temp_dir().join(format!(
        "pklr_test_default_evaluator_http_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.pkl");
    std::fs::write(
        &path,
        "import \"https://example.com/Imported.pkl\" as Imported\nresult = Imported.value\n",
    )
    .unwrap();
    let mut evaluator = Evaluator::new();
    evaluator.set_http_rewrites(&[format!("https://example.com/={base}/")]);

    let value = evaluator.eval_file(&path).unwrap();

    assert_eq!(value.to_json()["result"], 42);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_entry_read_resets_evaluation_state() {
    let mut evaluator = Evaluator::new();
    evaluator
        .eval_source("value = read?(\"env:PATH\")\n", Path::new("first.pkl"))
        .unwrap();
    assert!(evaluator.env_reads().contains_key("PATH"));

    let missing = std::env::temp_dir().join(format!(
        "pklr_test_missing_entry_{}_{}",
        std::process::id(),
        std::thread::current().name().unwrap_or("unnamed")
    ));
    let _ = std::fs::remove_file(&missing);
    let result = evaluator.eval_file(&missing);

    assert!(result.is_err());
    assert!(evaluator.env_reads().is_empty());
}

#[test]
fn http_rejects_invalid_utf8() {
    let base = spawn_test_http_bytes_server("/invalid.pkl", b"value = \"\xff\"\n".to_vec());
    let mut capabilities = pklr::NativeCapabilities::new();

    let error = capabilities
        .fetch_text(&format!("{base}/invalid.pkl"))
        .unwrap_err()
        .to_string();

    assert!(error.contains("HTTP read failed"), "{error}");
}

#[test]
fn evaluation_loads_preloaded_package_archives() {
    let dir = std::env::temp_dir().join(format!("pklr_test_native_package_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.pkl");
    std::fs::write(
        &path,
        "amends \"package://example.com/pkg@1.0.0#/Config.pkl\"\n",
    )
    .unwrap();

    let json = pklr::EvaluatorBuilder::new()
        .package_cache_dir(dir.join("cache"))
        .offline(true)
        .preload_package(
            "https://example.com/pkg@1.0.0.zip",
            "zip",
            package_zip("Config.pkl", "answer = 42\n"),
        )
        .eval_to_json(&path)
        .unwrap();

    assert_eq!(json["answer"], 42);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn package_root_imports_work_in_default_builds() {
    let dir = std::env::temp_dir().join(format!(
        "pklr_test_native_package_root_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.pkl");
    std::fs::write(
        &path,
        "amends \"package://example.com/pkg@1.0.0#/nested/Config.pkl\"\n",
    )
    .unwrap();

    let json = pklr::EvaluatorBuilder::new()
        .package_cache_dir(dir.join("cache"))
        .offline(true)
        .preload_package(
            "https://example.com/pkg@1.0.0.zip",
            "zip",
            package_zip_entries(&[
                ("Base.pkl", "answer = 42\n"),
                ("nested/Config.pkl", "amends \".../Base.pkl\"\n"),
            ]),
        )
        .eval_to_json(&path)
        .unwrap();

    assert_eq!(json["answer"], 42);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn preload_uses_custom_capabilities() {
    let capabilities = MemoryCacheCapabilities::default();
    let files = capabilities.files.clone();
    let mut evaluator = Evaluator::with_capabilities(capabilities);
    evaluator.set_package_cache_dir("virtual-cache");

    evaluator
        .preload_package("https://example.com/pkg@1.0.0.pkl", "pkl", b"answer = 42\n")
        .unwrap();

    let files = files.lock().unwrap();
    assert_eq!(files.len(), 2);
    assert!(files.values().any(|value| value == b"answer = 42\n"));
    assert!(
        files
            .values()
            .any(|value| value == b"https://example.com/pkg@1.0.0.pkl")
    );
}

/// Native capabilities without batch fetching, so every remote module is
/// fetched when evaluation reaches it, as it was before prefetching.
struct NoPrefetch(pklr::NativeCapabilities);

impl EvalCapabilities for NoPrefetch {
    fn read_to_string(&mut self, path: &Path) -> pklr::Result<String> {
        self.0.read_to_string(path)
    }

    fn path_exists(&mut self, path: &Path) -> pklr::Result<bool> {
        self.0.path_exists(path)
    }

    fn canonicalize(&mut self, path: &Path) -> pklr::Result<PathBuf> {
        self.0.canonicalize(path)
    }

    fn read_env(&mut self, name: &str) -> pklr::Result<Option<String>> {
        self.0.read_env(name)
    }

    fn fetch_text(&mut self, url: &str) -> pklr::Result<String> {
        self.0.fetch_text(url)
    }

    fn fetch_bytes(&mut self, url: &str) -> pklr::Result<Vec<u8>> {
        self.0.fetch_bytes(url)
    }

    fn fetch_text_many(
        &mut self,
        urls: &[String],
        _budget: &pklr::FetchBudget,
    ) -> Vec<pklr::Result<String>> {
        urls.iter()
            .map(|url| Err(pklr::Error::Unsupported(url.clone())))
            .collect()
    }

    fn fetch_bytes_many(
        &mut self,
        urls: &[String],
        _budget: &pklr::FetchBudget,
    ) -> Vec<pklr::Result<Vec<u8>>> {
        urls.iter()
            .map(|url| Err(pklr::Error::Unsupported(url.clone())))
            .collect()
    }

    fn temp_dir(&mut self, prefix: &str) -> pklr::Result<PathBuf> {
        self.0.temp_dir(prefix)
    }

    fn glob(&mut self, base: &Path, pattern: &str) -> pklr::Result<Vec<PathBuf>> {
        self.0.glob(base, pattern)
    }
}

#[test]
fn remote_imports_are_prefetched_concurrently() {
    const DEPS: usize = 6;
    let (routes, expected) = common::fan_out_routes(DEPS);
    let server = common::DelayedServer::start(&common::borrow_routes(&routes), common::DELAY);
    let path = common::write_entry(
        "prefetch_concurrent",
        "main.pkl",
        "import \"https://example.com/Main.pkl\"\nresult = Main.total\n",
    );

    let started = std::time::Instant::now();
    let json = pklr::EvaluatorBuilder::new()
        .http_rewrites([format!("https://example.com/={}/", server.base)])
        .eval_to_json(&path)
        .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(json["result"], expected);
    assert_eq!(server.requests(), DEPS + 1);
    // Fetched one after another this takes (DEPS + 1) delays; prefetching
    // fetches Main, then all of its imports at once.
    let sequential = common::DELAY * (DEPS as u32 + 1);
    assert!(
        elapsed < sequential * 6 / 10,
        "took {elapsed:?}; sequential fetching takes {sequential:?}"
    );
}

#[test]
fn prefetching_does_not_change_results() {
    let (routes, _) = common::fan_out_routes(3);
    let server =
        common::DelayedServer::start(&common::borrow_routes(&routes), std::time::Duration::ZERO);
    let source = format!("import \"{}/Main.pkl\"\nresult = Main.total\n", server.base);

    let prefetched = Evaluator::new()
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap()
        .to_json();
    let fetched = Evaluator::with_capabilities(NoPrefetch(pklr::NativeCapabilities::new()))
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap()
        .to_json();

    assert_eq!(prefetched, fetched);
    assert_eq!(prefetched["result"], 3);
}

#[test]
fn unused_remote_import_that_fails_to_prefetch_is_not_an_error() {
    let server = common::DelayedServer::start(
        &[
            (
                "/Main.pkl",
                "import \"Used.pkl\"\nimport \"Missing.pkl\"\nresult = Used.value\n",
            ),
            ("/Used.pkl", "value = 42\n"),
        ],
        std::time::Duration::ZERO,
    );
    let source = format!(
        "import \"{}/Main.pkl\"\nresult = Main.result\n",
        server.base
    );

    let json = Evaluator::new()
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap()
        .to_json();

    assert_eq!(json["result"], 42);
}

#[test]
fn used_remote_import_that_fails_to_prefetch_reports_the_fetch_error() {
    let server = common::DelayedServer::start(
        &[(
            "/Main.pkl",
            "import \"Missing.pkl\"\nresult = Missing.value\n",
        )],
        std::time::Duration::ZERO,
    );
    let source = format!(
        "import \"{}/Main.pkl\"\nresult = Main.result\n",
        server.base
    );

    let prefetched = Evaluator::new()
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap_err()
        .to_string();
    let fetched = Evaluator::with_capabilities(NoPrefetch(pklr::NativeCapabilities::new()))
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap_err()
        .to_string();

    assert_eq!(prefetched, fetched);
    assert!(prefetched.contains("Missing.pkl"), "{prefetched}");
}

#[test]
fn offline_evaluation_does_not_prefetch() {
    let (routes, _) = common::fan_out_routes(2);
    let server =
        common::DelayedServer::start(&common::borrow_routes(&routes), std::time::Duration::ZERO);
    let path = common::write_entry(
        "prefetch_offline",
        "main.pkl",
        &format!("import \"{}/Main.pkl\"\nresult = Main.total\n", server.base),
    );

    let error = pklr::EvaluatorBuilder::new()
        .offline(true)
        .eval_to_json(&path)
        .unwrap_err()
        .to_string();

    assert!(
        error.contains("offline mode prevented HTTP fetch"),
        "{error}"
    );
    assert_eq!(server.requests(), 0);
}

#[test]
fn native_batch_fetch_returns_results_in_order() {
    let server = common::DelayedServer::start(
        &[("/a", "first"), ("/c", "third")],
        std::time::Duration::from_millis(20),
    );
    let urls: Vec<String> = ["a", "b", "c"]
        .iter()
        .map(|path| format!("{}/{path}", server.base))
        .collect();

    let results =
        pklr::NativeCapabilities::new().fetch_text_many(&urls, &pklr::FetchBudget::unlimited());

    assert_eq!(results.len(), 3);
    assert_eq!(results[0].as_ref().unwrap(), "first");
    assert!(matches!(results[1], Err(pklr::Error::ImportNotFound(_))));
    assert_eq!(results[2].as_ref().unwrap(), "third");
}

#[test]
fn remote_imports_of_local_modules_are_prefetched() {
    const DEPS: usize = 4;
    let (routes, expected) = common::fan_out_routes(DEPS);
    let server = common::DelayedServer::start(&common::borrow_routes(&routes), common::DELAY);
    let mut lib = String::new();
    let mut sum = Vec::new();
    for index in 0..DEPS {
        lib.push_str(&format!(
            "import \"{}/Dep{index}.pkl\" as Dep{index}\n",
            server.base
        ));
        sum.push(format!("Dep{index}.value"));
    }
    lib.push_str(&format!("total = {}\n", sum.join(" + ")));
    let lib_path = common::write_entry("prefetch_local", "lib.pkl", &lib);
    let path = lib_path.with_file_name("main.pkl");
    std::fs::write(&path, "amends \"lib.pkl\"\n").unwrap();

    let started = std::time::Instant::now();
    let json = pklr::eval_to_json(&path).unwrap();
    let elapsed = started.elapsed();

    assert_eq!(json["total"], expected);
    let sequential = common::DELAY * DEPS as u32;
    assert!(
        elapsed < sequential * 6 / 10,
        "took {elapsed:?}; sequential fetching takes {sequential:?}"
    );
}

#[test]
fn prefetching_an_endless_import_chain_stops_within_its_budget() {
    let server = common::endless_chain_server();
    let source = format!(
        "import \"{}/0.pkl\" as Zero\nresult = Zero.value\n",
        server.base
    );

    let json = Evaluator::new()
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap()
        .to_json();

    assert_eq!(json["result"], 0);
    // Prefetching follows at most eight levels of imports; evaluation uses
    // none of them past 0.pkl.
    assert!(server.requests() <= 8, "{} requests", server.requests());
}

#[test]
fn prefetching_stops_at_its_request_budget() {
    const DEPS: usize = 300;
    let mut main = String::new();
    for index in 0..DEPS {
        main.push_str(&format!("import \"Dep{index}.pkl\"\n"));
    }
    main.push_str("value = 42\n");
    let server = common::DelayedServer::start_with(
        move |path| match path {
            "/Main.pkl" => Some(main.clone()),
            _ => Some("value = 1\n".to_string()),
        },
        std::time::Duration::ZERO,
    );
    let source = format!("import \"{}/Main.pkl\"\nresult = Main.value\n", server.base);

    let json = Evaluator::new()
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap()
        .to_json();

    assert_eq!(json["result"], 42);
    assert_eq!(server.requests(), 256);
}

fn delayed(routes: &[(&str, &str)]) -> common::DelayedServer {
    common::DelayedServer::start(routes, std::time::Duration::from_millis(100))
}

#[test]
fn amends_and_import_expressions_are_prefetched_in_the_first_batch() {
    let server = delayed(&[
        ("/Base.pkl", "a = 0\nb = 0\n"),
        ("/A.pkl", "value = 1\n"),
        ("/B.pkl", "value = 2\n"),
    ]);
    let source = format!(
        "amends \"{0}/Base.pkl\"\na = import(\"{0}/A.pkl\").value\nb = \"\\(import(\"{0}/B.pkl\").value)\"\n",
        server.base
    );

    let json = Evaluator::new()
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap()
        .to_json();

    assert_eq!(json["a"], 1);
    assert_eq!(json["b"], "2");
    assert_eq!(server.requests(), 3);
    assert_eq!(server.peak_in_flight(), 3);
}

#[test]
fn extends_and_imports_are_prefetched_in_the_first_batch() {
    let server = delayed(&[
        ("/Base.pkl", "open module base\nbase = 0\n"),
        ("/A.pkl", "value = 1\n"),
        ("/B.pkl", "value = 2\n"),
    ]);
    let source = format!(
        "extends \"{0}/Base.pkl\"\nimport \"{0}/A.pkl\"\na = A.value\nb = import(\"{0}/B.pkl\").value\n",
        server.base
    );

    let json = Evaluator::new()
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap()
        .to_json();

    assert_eq!(json["a"], 1);
    assert_eq!(json["b"], 2);
    assert_eq!(server.requests(), 3);
    assert_eq!(server.peak_in_flight(), 3);
}

#[test]
fn every_import_form_of_a_fetched_module_is_in_one_batch() {
    let server = delayed(&[
        (
            "/Main.pkl",
            "extends \"Base.pkl\"\nimport \"Y.pkl\"\nx = import(\"X.pkl\").value\ny = Y.value\n",
        ),
        ("/Base.pkl", "open module base\nbase = 0\n"),
        ("/X.pkl", "value = 1\n"),
        ("/Y.pkl", "value = 2\n"),
    ]);
    let source = format!(
        "import \"{}/Main.pkl\"\nx = Main.x\ny = Main.y\n",
        server.base
    );

    let json = Evaluator::new()
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap()
        .to_json();

    assert_eq!(json["x"], 1);
    assert_eq!(json["y"], 2);
    assert_eq!(server.requests(), 4);
    assert_eq!(server.peak_in_flight(), 3);
}

#[test]
fn native_batch_fetch_is_bounded() {
    let server = common::DelayedServer::start_with(
        |_| Some("value = 1\n".to_string()),
        std::time::Duration::from_millis(50),
    );
    let urls: Vec<String> = (0..20)
        .map(|index| format!("{}/{index}.pkl", server.base))
        .collect();

    let results =
        pklr::NativeCapabilities::new().fetch_text_many(&urls, &pklr::FetchBudget::unlimited());

    assert!(results.iter().all(|result| result.is_ok()));
    assert!(server.peak_in_flight() <= 8, "{}", server.peak_in_flight());
    assert!(server.peak_in_flight() > 1, "{}", server.peak_in_flight());
}

/// Native capabilities that record every batch fetch and zip extraction.
#[derive(Default)]
struct Recording {
    native: pklr::NativeCapabilities,
    text_batches: Arc<Mutex<Vec<Vec<String>>>>,
    bytes_batches: Arc<Mutex<Vec<Vec<String>>>>,
    extractions: Arc<Mutex<usize>>,
}

impl EvalCapabilities for Recording {
    fn read_to_string(&mut self, path: &Path) -> pklr::Result<String> {
        self.native.read_to_string(path)
    }

    fn path_exists(&mut self, path: &Path) -> pklr::Result<bool> {
        self.native.path_exists(path)
    }

    fn canonicalize(&mut self, path: &Path) -> pklr::Result<PathBuf> {
        self.native.canonicalize(path)
    }

    fn extract_zip(&mut self, bytes: Vec<u8>, destination: &Path) -> pklr::Result<()> {
        *self.extractions.lock().unwrap() += 1;
        self.native.extract_zip(bytes, destination)
    }

    fn read_env(&mut self, name: &str) -> pklr::Result<Option<String>> {
        self.native.read_env(name)
    }

    fn fetch_text(&mut self, url: &str) -> pklr::Result<String> {
        self.native.fetch_text(url)
    }

    fn fetch_bytes(&mut self, url: &str) -> pklr::Result<Vec<u8>> {
        self.native.fetch_bytes(url)
    }

    fn fetch_text_many(
        &mut self,
        urls: &[String],
        budget: &pklr::FetchBudget,
    ) -> Vec<pklr::Result<String>> {
        self.text_batches.lock().unwrap().push(urls.to_vec());
        self.native.fetch_text_many(urls, budget)
    }

    fn fetch_bytes_many(
        &mut self,
        urls: &[String],
        budget: &pklr::FetchBudget,
    ) -> Vec<pklr::Result<Vec<u8>>> {
        self.bytes_batches.lock().unwrap().push(urls.to_vec());
        self.native.fetch_bytes_many(urls, budget)
    }

    fn temp_dir(&mut self, prefix: &str) -> pklr::Result<PathBuf> {
        self.native.temp_dir(prefix)
    }

    fn glob(&mut self, base: &Path, pattern: &str) -> pklr::Result<Vec<PathBuf>> {
        self.native.glob(base, pattern)
    }
}

#[test]
fn entries_of_one_package_zip_share_one_fetch_and_extraction() {
    let zip = package_zip_entries(&[
        (
            "A.pkl",
            "import \"https://example.com/X.pkl\"\nvalue = X.value\n",
        ),
        (
            "B.pkl",
            "import \"https://example.com/Y.pkl\"\nvalue = Y.value\n",
        ),
    ]);
    let server = common::DelayedServer::start_bytes(
        move |path| match path {
            "/pkg@1.0.0.zip" => Some(zip.clone()),
            "/X.pkl" => Some(b"value = 1\n".to_vec()),
            "/Y.pkl" => Some(b"value = 2\n".to_vec()),
            _ => None,
        },
        std::time::Duration::ZERO,
    );
    let capabilities = Recording::default();
    let text_batches = capabilities.text_batches.clone();
    let bytes_batches = capabilities.bytes_batches.clone();
    let extractions = capabilities.extractions.clone();
    let mut evaluator = Evaluator::with_capabilities(capabilities);
    evaluator.set_http_rewrites(&[format!("https://example.com/={}/", server.base)]);

    let json = evaluator
        .eval_source(
            "import \"package://example.com/pkg@1.0.0#/A.pkl\"\nimport \"package://example.com/pkg@1.0.0#/B.pkl\"\na = A.value\nb = B.value\n",
            Path::new("entry.pkl"),
        )
        .unwrap()
        .to_json();

    assert_eq!(json["a"], 1);
    assert_eq!(json["b"], 2);
    assert_eq!(server.requests(), 3);
    assert_eq!(*extractions.lock().unwrap(), 1);
    assert_eq!(
        *bytes_batches.lock().unwrap(),
        vec![vec![format!("{}/pkg@1.0.0.zip", server.base)]]
    );
    let text_batches = text_batches.lock().unwrap();
    assert_eq!(text_batches.len(), 1);
    let mut next_level = text_batches[0].clone();
    next_level.sort();
    assert_eq!(
        next_level,
        vec![
            format!("{}/X.pkl", server.base),
            format!("{}/Y.pkl", server.base)
        ]
    );
}

#[test]
fn a_declaration_and_an_import_expression_of_one_url_share_one_request() {
    let server =
        common::DelayedServer::start(&[("/A.pkl", "value = 1\n")], std::time::Duration::ZERO);
    let source = format!(
        "import \"{0}/A.pkl\"\na = A.value\nb = import(\"{0}/A.pkl\").value\n",
        server.base
    );

    let json = Evaluator::new()
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap()
        .to_json();

    assert_eq!(json["a"], 1);
    assert_eq!(json["b"], 1);
    assert_eq!(server.requests(), 1);
}

#[test]
fn deeply_nested_unused_remote_modules_do_not_crash_prefetching() {
    const DEPTH: usize = 100_000;
    let parens = format!("value = {}1{}\n", "(".repeat(DEPTH), ")".repeat(DEPTH));
    let interpolations = format!(
        "value = {}1{}\n",
        "\"\\(".repeat(DEPTH),
        ")\"".repeat(DEPTH)
    );
    let server = common::DelayedServer::start_with(
        move |path| match path {
            "/Main.pkl" => Some(
                "import \"Parens.pkl\"\nimport \"Interpolations.pkl\"\nvalue = 42\n".to_string(),
            ),
            "/Parens.pkl" => Some(parens.clone()),
            "/Interpolations.pkl" => Some(interpolations.clone()),
            _ => None,
        },
        std::time::Duration::ZERO,
    );
    let source = format!("import \"{}/Main.pkl\"\nresult = Main.value\n", server.base);

    let json = Evaluator::new()
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap()
        .to_json();

    assert_eq!(json["result"], 42);
    assert_eq!(server.requests(), 3);
}

#[test]
fn nesting_past_the_limit_is_a_parse_error() {
    // Far past what any stack holds; `tests/nesting.rs` covers depths that evaluate.
    let depth = 1_000_000;
    let path = common::write_entry(
        "nesting_limit",
        "main.pkl",
        &format!("value = {}1{}\n", "(".repeat(depth), ")".repeat(depth)),
    );

    let error = on_large_stack(move || pklr::eval_to_json(&path))
        .unwrap_err()
        .to_string();

    assert!(error.contains("levels deep"), "{error}");
}

#[test]
fn nesting_up_to_the_limit_parses() {
    // The module body and the property's value take two levels.
    let depth = pklr::parser::MAX_NESTING_DEPTH - 2;
    let path = common::write_entry(
        "nesting_below_limit",
        "main.pkl",
        &format!("value = {}1{}\n", "(".repeat(depth), ")".repeat(depth)),
    );

    let json = on_large_stack(move || pklr::eval_to_json(&path)).unwrap();

    assert_eq!(json["value"], 1);
}

#[test]
fn interpolation_nesting_past_the_limit_is_a_lex_error() {
    let depth = pklr::parser::MAX_NESTING_DEPTH + 1;
    let path = common::write_entry(
        "interpolation_limit",
        "main.pkl",
        &format!(
            "value = {}1{}\n",
            "\"\\(".repeat(depth),
            ")\"".repeat(depth)
        ),
    );

    let error = on_large_stack(move || pklr::eval_to_json(&path))
        .unwrap_err()
        .to_string();

    assert!(error.contains("levels deep"), "{error}");
}

/// Run `f` on a thread with a large stack: a debug build of the parser uses
/// many times the stack per nesting level that an optimized build does.
fn on_large_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(64 * 1024 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

#[test]
fn a_shared_download_fills_the_package_cache_for_offline_use() {
    let server = common::DelayedServer::start(
        &[("/o/r/releases/download/v1/Config.pkl", "value = 21\n")],
        std::time::Duration::ZERO,
    );
    let rewrite = format!("https://github.com/={}/", server.base);
    let path = common::write_entry(
        "shared_download_cache",
        "main.pkl",
        "import \"https://github.com/o/r/releases/download/v1/Config.pkl\" as Direct\nimport \"package://pkg.pkl-lang.org/github.com/o/r@v1#/Config.pkl\" as Pkg\nresult = Direct.value + Pkg.value\n",
    );
    let cache_dir = path.with_file_name("cache");

    let json = pklr::EvaluatorBuilder::new()
        .http_rewrites([rewrite.clone()])
        .package_cache_dir(&cache_dir)
        .eval_to_json(&path)
        .unwrap();
    assert_eq!(json["result"], 42);
    assert_eq!(server.requests(), 1);

    let offline_path = path.with_file_name("offline.pkl");
    std::fs::write(
        &offline_path,
        "import \"package://pkg.pkl-lang.org/github.com/o/r@v1#/Config.pkl\" as Pkg\nresult = Pkg.value\n",
    )
    .unwrap();
    let json = pklr::EvaluatorBuilder::new()
        .http_rewrites([rewrite])
        .package_cache_dir(&cache_dir)
        .offline(true)
        .eval_to_json(&offline_path)
        .unwrap();
    assert_eq!(json["result"], 21);
    assert_eq!(server.requests(), 1);
}

#[test]
fn glob_imports_in_fetched_modules_are_not_prefetched() {
    let server = common::DelayedServer::start(
        &[
            (
                "/Main.pkl",
                "import* \"https://example.com/a.pkl\" as Globbed\nvalue = 1\n",
            ),
            ("/a.pkl", "value = 2\n"),
        ],
        std::time::Duration::ZERO,
    );
    let mut evaluator = Evaluator::new();
    evaluator.set_http_rewrites(&[format!("https://example.com/={}/", server.base)]);

    let json = evaluator
        .eval_source(
            "import \"https://example.com/Main.pkl\"\nresult = Main.value\n",
            Path::new("entry.pkl"),
        )
        .unwrap()
        .to_json();

    assert_eq!(json["result"], 1);
    assert_eq!(server.requests(), 1);
}

/// Native capabilities that add up the response bytes batch fetches return.
#[derive(Default)]
struct CountingBatches {
    native: pklr::NativeCapabilities,
    held: Arc<Mutex<usize>>,
}

impl EvalCapabilities for CountingBatches {
    fn read_to_string(&mut self, path: &Path) -> pklr::Result<String> {
        self.native.read_to_string(path)
    }

    fn path_exists(&mut self, path: &Path) -> pklr::Result<bool> {
        self.native.path_exists(path)
    }

    fn canonicalize(&mut self, path: &Path) -> pklr::Result<PathBuf> {
        self.native.canonicalize(path)
    }

    fn read_env(&mut self, name: &str) -> pklr::Result<Option<String>> {
        self.native.read_env(name)
    }

    fn fetch_text(&mut self, url: &str) -> pklr::Result<String> {
        self.native.fetch_text(url)
    }

    fn fetch_bytes(&mut self, url: &str) -> pklr::Result<Vec<u8>> {
        self.native.fetch_bytes(url)
    }

    fn fetch_text_many(
        &mut self,
        urls: &[String],
        budget: &pklr::FetchBudget,
    ) -> Vec<pklr::Result<String>> {
        let results = self.native.fetch_text_many(urls, budget);
        *self.held.lock().unwrap() += results
            .iter()
            .filter_map(|result| result.as_ref().ok())
            .map(String::len)
            .sum::<usize>();
        results
    }

    fn temp_dir(&mut self, prefix: &str) -> pklr::Result<PathBuf> {
        self.native.temp_dir(prefix)
    }

    fn glob(&mut self, base: &Path, pattern: &str) -> pklr::Result<Vec<PathBuf>> {
        self.native.glob(base, pattern)
    }
}

#[test]
fn prefetching_large_unused_imports_stays_within_the_byte_budget() {
    const BUDGET: usize = 64 * 1024 * 1024;
    const RESPONSE: usize = 4 * 1024 * 1024;
    const DEPS: usize = 40;
    let big = format!("// {}\nvalue = 1\n", "x".repeat(RESPONSE));
    let mut main = String::new();
    for index in 0..DEPS {
        main.push_str(&format!("import \"Big{index}.pkl\"\n"));
    }
    main.push_str("import \"Used.pkl\"\nresult = Used.value\n");
    let server = common::DelayedServer::start_with(
        move |path| match path {
            "/Main.pkl" => Some(main.clone()),
            "/Used.pkl" => Some("value = 42\n".to_string()),
            _ => Some(big.clone()),
        },
        std::time::Duration::ZERO,
    );
    let source = format!(
        "import \"{}/Main.pkl\"\nresult = Main.result\n",
        server.base
    );

    let capabilities = CountingBatches::default();
    let held = capabilities.held.clone();

    let json = Evaluator::with_capabilities(capabilities)
        .eval_source(&source, Path::new("entry.pkl"))
        .unwrap()
        .to_json();

    // The import that evaluation uses still evaluates once prefetching has
    // spent its budget.
    assert_eq!(json["result"], 42);
    // Downloading every import would take DEPS * RESPONSE (160 MiB). The
    // bodies prefetching keeps stay within the budget.
    let held = *held.lock().unwrap();
    assert!(
        held <= BUDGET,
        "prefetch kept {held} bytes; budget {BUDGET}"
    );
    // On the wire, each of the at most eight requests in flight when the
    // budget ran out may have sent up to one response into socket buffers.
    let served = server.bytes_served();
    let bound = BUDGET + 8 * (RESPONSE + 1024) + 64 * 1024;
    assert!(served <= bound, "served {served} bytes; bound {bound}");
}

/// Evaluate `source` as a local file on a large stack and return the error.
fn deep_source_error(name: &str, source: String) -> String {
    let path = common::write_entry(name, "main.pkl", &source);
    on_large_stack(move || pklr::eval_to_json(&path))
        .unwrap_err()
        .to_string()
}

#[test]
fn long_operator_chains_are_parse_errors() {
    const TERMS: usize = 100_000;
    let chains = [
        (
            "chain_pow",
            format!("value = {}\n", vec!["1"; TERMS].join(" ** ")),
        ),
        (
            "chain_add",
            format!("value = {}\n", vec!["1"; TERMS].join(" + ")),
        ),
        (
            "chain_coalesce",
            format!("value = {}\n", vec!["1"; TERMS].join(" ?? ")),
        ),
        (
            "chain_field",
            format!(
                "local o = new {{ a = 1 }}\nvalue = o{}\n",
                ".a".repeat(TERMS)
            ),
        ),
        (
            "chain_null_safe",
            format!(
                "local o = new {{ a = 1 }}\nvalue = o{}\n",
                "?.a".repeat(TERMS)
            ),
        ),
        (
            "chain_index",
            format!("value = List(1){}\n", "[0]".repeat(TERMS)),
        ),
        (
            "chain_non_null",
            format!("value = 1{}\n", "!!".repeat(TERMS)),
        ),
        (
            "chain_amend",
            format!("value = new {{}}{}\n", " {}".repeat(TERMS)),
        ),
        (
            "chain_constraint",
            format!("value: Int({}) = 1\n", vec!["true"; TERMS].join(", ")),
        ),
    ];
    for (name, source) in chains {
        let error = deep_source_error(name, source);
        assert!(error.contains("levels deep"), "{name}: {error}");
    }
}

#[test]
fn long_prefix_and_body_chains_do_not_crash() {
    const TERMS: usize = 100_000;
    // `- - x` and `! ! x` are Pkl syntax; long runs of them hit the nesting
    // limit, not the stack.
    for (name, source) in [
        ("prefix_neg", format!("value = {}1\n", "- ".repeat(TERMS))),
        (
            "prefix_not",
            format!("value = {}true\n", "! ".repeat(TERMS)),
        ),
    ] {
        let error = deep_source_error(name, source);
        assert!(error.contains("levels deep"), "{name}: {error}");
    }
    for (name, source) in [
        (
            "nested_neg",
            format!("value = {}1{}\n", "-(".repeat(TERMS), ")".repeat(TERMS)),
        ),
        (
            "nested_not",
            format!("value = {}true{}\n", "!(".repeat(TERMS), ")".repeat(TERMS)),
        ),
        (
            "nested_if",
            format!(
                "value = {}1{}\n",
                "if (true) ".repeat(TERMS),
                " else 0".repeat(TERMS)
            ),
        ),
        (
            "nested_let",
            format!(
                "value = {}1\n",
                (0..TERMS)
                    .map(|i| format!("let (x{i} = 1) "))
                    .collect::<String>()
            ),
        ),
        (
            "nested_lambda",
            format!("value = {}1\n", "(x) -> ".repeat(TERMS)),
        ),
        (
            "nested_type",
            format!(
                "value: {}Int{} = List()\n",
                "List<".repeat(TERMS),
                ">".repeat(TERMS)
            ),
        ),
    ] {
        let error = deep_source_error(name, source);
        assert!(error.contains("levels deep"), "{name}: {error}");
    }
}

#[test]
fn short_operator_chains_still_parse() {
    let json = pklr::Evaluator::new()
        .eval_source(
            "pow = 2 ** 3 ** 2\nsum = 1 + 2 + 3 + 4\nfield = new { a = new { b = 5 } }.a.b\n",
            Path::new("entry.pkl"),
        )
        .unwrap()
        .to_json();

    assert_eq!(json["pow"], 512);
    assert_eq!(json["sum"], 10);
    assert_eq!(json["field"], 5);
}

#[test]
fn an_unused_package_import_does_not_change_how_a_used_import_is_cached() {
    let used_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = used_requests.clone();
    let server = common::DelayedServer::start_with(
        move |path| match path {
            "/o/r/releases/download/v1/Unused.pkl" => Some("value = 1\n".to_string()),
            "/o/r/releases/download/v1/Used.pkl" => {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some("value = 42\n".to_string())
            }
            _ => None,
        },
        std::time::Duration::ZERO,
    );
    let mut evaluator = Evaluator::new();
    evaluator.set_http_rewrites(&[format!("https://github.com/={}/", server.base)]);

    let json = evaluator
        .eval_source(
            "import \"package://pkg.pkl-lang.org/github.com/o/r@v1#/Unused.pkl\" as Unused\nimport \"https://github.com/o/r/releases/download/v1/Used.pkl\" as Used\nresult = Used.value\n",
            Path::new("entry.pkl"),
        )
        .unwrap()
        .to_json();

    assert_eq!(json["result"], 42);
    assert_eq!(
        used_requests.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the used file was fetched again during evaluation"
    );
}

#[test]
fn a_direct_package_files_own_imports_are_prefetched_under_its_root() {
    let server = delayed(&[
        (
            "/o/r/releases/download/v1/Config.pkl",
            "import \"A.pkl\"\nimport \"B.pkl\"\nvalue = A.value + B.value\n",
        ),
        ("/o/r/releases/download/v1/A.pkl", "value = 1\n"),
        ("/o/r/releases/download/v1/B.pkl", "value = 2\n"),
    ]);
    let mut evaluator = Evaluator::new();
    evaluator.set_http_rewrites(&[format!("https://github.com/={}/", server.base)]);

    let json = evaluator
        .eval_source(
            "import \"package://pkg.pkl-lang.org/github.com/o/r@v1#/Config.pkl\" as Config\nresult = Config.value\n",
            Path::new("entry.pkl"),
        )
        .unwrap()
        .to_json();

    assert_eq!(json["result"], 3);
    assert_eq!(server.requests(), 3);
    assert_eq!(server.peak_in_flight(), 2);
}

#[test]
fn amended_object_sees_override_in_a_later_module() {
    let base = common::write_entry(
        "amended_object_late",
        "m0.pkl",
        "p3 = new { a = 3; b = p5 }\np5 = 3\n",
    );
    let dir = base.parent().unwrap();
    std::fs::write(dir.join("m1.pkl"), "amends \"m0.pkl\"\np3 { a = 4 }\n").unwrap();
    std::fs::write(dir.join("m2.pkl"), "amends \"m1.pkl\"\np5 = 6\n").unwrap();
    std::fs::write(
        dir.join("m3.pkl"),
        "amends \"m2.pkl\"\np3 { c = 7 }\np5 = 8\n",
    )
    .unwrap();

    std::fs::write(
        dir.join("m2c.pkl"),
        "amends \"m1.pkl\"\np3 { c = 7 }\np5 = 8\n",
    )
    .unwrap();

    let json = pklr::eval_to_json(&dir.join("m2c.pkl")).unwrap();
    assert_eq!(json["p3"], serde_json::json!({ "a": 4, "b": 8, "c": 7 }));
    let json = pklr::eval_to_json(&dir.join("m2.pkl")).unwrap();
    assert_eq!(json["p3"], serde_json::json!({ "a": 4, "b": 6 }));
    let json = pklr::eval_to_json(&dir.join("m3.pkl")).unwrap();
    assert_eq!(json["p3"], serde_json::json!({ "a": 4, "b": 8, "c": 7 }));
}

#[test]
fn amending_a_long_template_settles_in_either_declaration_order() {
    const N: usize = 150;
    let mut forward = String::from("base = 1\n");
    let mut reverse = String::from("base = 1\n");
    for i in 1..=N {
        let prev = if i == 1 {
            "base".to_string()
        } else {
            format!("p{}", i - 1)
        };
        forward.push_str(&format!("p{i} = {prev} + 1\n"));
    }
    for i in (1..=N).rev() {
        let prev = if i == 1 {
            "base".to_string()
        } else {
            format!("p{}", i - 1)
        };
        reverse.push_str(&format!("p{i} = {prev} + 1\n"));
    }
    for (name, template) in [("forward", forward), ("reverse", reverse)] {
        let path = common::write_entry(&format!("late_order_{name}"), "Template.pkl", &template);
        let child = path.with_file_name("Child.pkl");
        std::fs::write(&child, "amends \"Template.pkl\"\nbase = 10\n").unwrap();
        let json = pklr::eval_to_json(&child).unwrap();
        assert_eq!(json["p1"], 11, "{name}");
        assert_eq!(json[format!("p{N}")], 10 + N as i64, "{name}");
    }
}

#[test]
fn late_binding_keeps_going_when_only_the_sign_of_zero_changes() {
    let template = common::write_entry(
        "late_negative_zero",
        "Template.pkl",
        "base = 1.0\nresult = (1.0 / a) < 0\na = b\nb = c\nc = base * 0.0\n",
    );
    let child = template.with_file_name("Child.pkl");
    std::fs::write(&child, "amends \"Template.pkl\"\nbase = -1.0\n").unwrap();

    let json = pklr::eval_to_json(&child).unwrap();
    assert_eq!(json["result"], true);
}

#[test]
fn late_binding_keeps_going_when_only_the_entry_order_changes() {
    let template = common::write_entry(
        "late_map_order",
        "Template.pkl",
        "base = true\nresult = a.values\na = b\nb = c\nc = d\nd = if (base) Map(\"x\", 1, \"y\", 2) else Map(\"y\", 2, \"x\", 1)\n",
    );
    let child = template.with_file_name("Child.pkl");
    std::fs::write(&child, "amends \"Template.pkl\"\nbase = false\n").unwrap();

    let json = pklr::eval_to_json(&child).unwrap();
    assert_eq!(json["result"], serde_json::json!([2, 1]));
}

fn amended_pair(name: &str, template: &str, config: &str) -> serde_json::Value {
    let base = common::write_entry(name, "Template.pkl", template);
    let dir = base.parent().unwrap();
    std::fs::write(
        dir.join("Config.pkl"),
        format!("amends \"Template.pkl\"\n{config}"),
    )
    .unwrap();
    pklr::eval_to_json(&dir.join("Config.pkl")).unwrap()
}

#[test]
fn amendment_does_not_evaluate_the_base_members_it_overrides() {
    let json = amended_pair(
        "amend_overridden_throw",
        "server = new {\n  name = throw(\"name must be set\")\n  port = 80\n}\n",
        "server {\n  name = \"web\"\n}\n",
    );
    assert_eq!(
        json,
        serde_json::json!({ "server": { "name": "web", "port": 80 } })
    );
    assert_eq!(
        json["server"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["name", "port"]
    );

    let json = amended_pair(
        "amend_overridden_missing",
        "a = new { e = missing }\n",
        "a { e = 0 }\n",
    );
    assert_eq!(json, serde_json::json!({ "a": { "e": 0 } }));

    let json = amended_pair(
        "amend_overridden_mapping",
        "p5 = 1\np4 = new Mapping { [\"a\"] = outer.p5 }\n",
        "p4 { [\"a\"] = 6 }\n",
    );
    assert_eq!(json, serde_json::json!({ "p5": 1, "p4": { "a": 6 } }));

    let json = amended_pair(
        "amend_overridden_super",
        "p = new Mapping { [\"a\"] = 1 }\nq = new { n = 1 }\n",
        "p { [\"a\"] = super[\"a\"] + 1 }\nq { n = super.n + 1 }\n",
    );
    assert_eq!(
        json,
        serde_json::json!({ "p": { "a": 2 }, "q": { "n": 2 } })
    );
}

#[test]
fn amendment_skips_a_replaced_default_outside_a_mapping() {
    let json = amended_pair(
        "amend_dynamic_default",
        "p = new Dynamic {\n  default = throw(\"unused\")\n  n = 1\n}\n",
        "p { default = 0 }\n",
    );
    assert_eq!(json, serde_json::json!({ "p": { "n": 1 } }));
}

#[test]
fn amended_base_reads_the_templates_locals() {
    let json = amended_pair(
        "amend_template_local",
        "local k = 1\np3 = new { a = k }\n",
        "local k = 100\np3 {\n  b = k\n}\n",
    );
    assert_eq!(json, serde_json::json!({ "p3": { "a": 1, "b": 100 } }));

    let json = amended_pair(
        "amend_template_local_function",
        "local function f(x) = x + 1\na = new { v = f(1) }\n",
        "local function f(x) = x * 100\na { b = f(1) }\n",
    );
    assert_eq!(json, serde_json::json!({ "a": { "v": 2, "b": 100 } }));
}

fn amended_pair_dir(name: &str, template: &str, config: &str) -> serde_json::Value {
    let base = common::write_entry(name, "Template.pkl", template);
    let dir = base.parent().unwrap();
    std::fs::write(dir.join("Config.pkl"), config).unwrap();
    pklr::eval_to_json(&dir.join("Config.pkl")).unwrap()
}

#[test]
fn amended_mapping_default_applies_to_entries_the_base_declared() {
    let template = "v = new Mapping {\n  default = new { inherited = 1 }\n  [\"a\"] {}\n  [\"b\"] { own = true }\n  [\"c\"] = new { explicit = 1 }\n}\n";
    let json = amended_pair_dir(
        "amend_mapping_default",
        template,
        "amends \"Template.pkl\"\nv { default = new { inherited = 2 } }\n",
    );
    assert_eq!(
        json,
        serde_json::json!({ "v": {
            "a": { "inherited": 2 },
            "b": { "inherited": 2, "own": true },
            "c": { "inherited": 2, "explicit": 1 },
        } })
    );
    let json = amended_pair_dir(
        "amend_mapping_default_override",
        template,
        "amends \"Template.pkl\"\nv {\n  default = new { inherited = 2 }\n  [\"a\"] { extra = 1 }\n}\n",
    );
    assert_eq!(
        json["v"]["a"],
        serde_json::json!({ "inherited": 2, "extra": 1 })
    );
}

#[test]
fn amended_mapping_default_keeps_locals_and_earlier_amendments() {
    let template = "v = new Mapping {\n  local helper = 7\n  default = new { inherited = 1 }\n  [\"a\"] { own = helper }\n  [(\"b\" + \"c\")] {}\n}\n";
    let json = amended_pair_dir(
        "amend_mapping_default_locals",
        template,
        "amends \"Template.pkl\"\nv { default = new { inherited = 2 } }\n",
    );
    assert_eq!(json["v"]["a"]["own"], 7);

    let base = common::write_entry(
        "amend_mapping_default_earlier",
        "Template.pkl",
        "v = new Mapping {\n  default = new { inherited = 1 }\n  [\"a\"] {}\n}\n",
    );
    let dir = base.parent().unwrap();
    std::fs::write(
        dir.join("Middle.pkl"),
        "amends \"Template.pkl\"\nv { [\"a\"] { extra = 1 } }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("Config.pkl"),
        "amends \"Middle.pkl\"\nv { default = new { inherited = 2 } }\n",
    )
    .unwrap();
    let json = pklr::eval_to_json(&dir.join("Config.pkl")).unwrap();
    assert_eq!(json["v"]["a"]["extra"], 1);
}

#[test]
fn successive_amended_mapping_defaults_each_apply_to_the_base_entries() {
    let base = common::write_entry(
        "amend_mapping_default_chain",
        "Template.pkl",
        "v = new Mapping {\n  default = new { inherited = 1 }\n  [\"a\"] {}\n}\n",
    );
    let dir = base.parent().unwrap();
    std::fs::write(
        dir.join("Middle.pkl"),
        "amends \"Template.pkl\"\nv { default = new { inherited = 2 } }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("Config.pkl"),
        "amends \"Middle.pkl\"\nv { default = new { inherited = 3 } }\n",
    )
    .unwrap();
    let json = pklr::eval_to_json(&dir.join("Config.pkl")).unwrap();
    assert_eq!(json["v"]["a"]["inherited"], 3);
}

#[test]
fn amended_mapping_default_rebuild_skips_replaced_entries() {
    let json = amended_pair_dir(
        "amend_mapping_default_replaced",
        "v = new Mapping {\n  default = new { inherited = 1 }\n  [\"a\"] { x = super.inherited }\n}\n",
        "amends \"Template.pkl\"\nv {\n  default = new { other = 2 }\n  [\"a\"] = new { ok = true }\n}\n",
    );
    assert_eq!(json["v"]["a"]["ok"], true);
}

#[test]
fn amended_mapping_default_is_kept_when_every_base_entry_is_replaced() {
    let base = common::write_entry(
        "amend_mapping_default_all_replaced",
        "Template.pkl",
        "v = new Mapping {\n  default = new { inherited = 1 }\n  [\"a\"] {}\n}\n",
    );
    let dir = base.parent().unwrap();
    std::fs::write(
        dir.join("Middle.pkl"),
        "amends \"Template.pkl\"\nv {\n  default = new { inherited = 2 }\n  [\"a\"] = new { ok = true }\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("Config.pkl"),
        "amends \"Middle.pkl\"\nv { [\"b\"] {} }\n",
    )
    .unwrap();
    let json = pklr::eval_to_json(&dir.join("Config.pkl")).unwrap();
    assert_eq!(json["v"]["b"]["inherited"], 2);

    std::fs::write(
        dir.join("Template.pkl"),
        "v = new Mapping {\n  default = new { inherited = 1 }\n  [\"a\"] { x = super.inherited + 1 }\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("Middle.pkl"),
        "amends \"Template.pkl\"\nv {\n  default = new { other = 2 }\n  [\"a\"] = new { ok = true }\n}\n",
    )
    .unwrap();
    let json = pklr::eval_to_json(&dir.join("Config.pkl")).unwrap();
    assert_eq!(json["v"]["a"]["ok"], true);
    assert_eq!(json["v"]["b"]["other"], 2);
}

#[test]
fn amended_mapping_default_replay_keeps_replaced_values_readable() {
    let base = common::write_entry(
        "amend_mapping_default_replay",
        "Template.pkl",
        "v = new Mapping {\n  default = new {}\n  [\"a\"] = 1\n  [\"b\"] = this[\"a\"] + 1\n}\n",
    );
    let dir = base.parent().unwrap();
    std::fs::write(
        dir.join("Middle.pkl"),
        "amends \"Template.pkl\"\nv {\n  default = new { other = 2 }\n  [\"a\"] = 3\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("Config.pkl"),
        "amends \"Middle.pkl\"\nv { [\"c\"] = 4 }\n",
    )
    .unwrap();
    let json = pklr::eval_to_json(&dir.join("Config.pkl")).unwrap();
    assert_eq!(json["v"]["a"], 3);
    assert_eq!(json["v"]["c"], 4);
}

#[test]
fn a_module_that_amends_a_remote_base_exports_the_types_of_that_base() {
    let base = spawn_test_http_server(
        "/Base.pkl",
        "typealias A = Int\nlocal typealias LA = Int\nclass C {}\nx = 1\n",
    );
    let dir = std::env::temp_dir().join(format!(
        "pklr_test_remote_base_exports_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("m.pkl"),
        "amends \"https://example.com/Base.pkl\"\nx = 2\n",
    )
    .unwrap();
    let path = dir.join("main.pkl");
    std::fs::write(
        &path,
        "import \"m.pkl\"\na = 1 is m.A\nb = \"x\" is m.A\nc = new m.C {} is m.C\n",
    )
    .unwrap();
    let mut evaluator = Evaluator::new();
    evaluator.set_http_rewrites(&[format!("https://example.com/={base}/")]);
    let value = evaluator.eval_file(&path).unwrap();
    assert_eq!(
        value.to_json(),
        serde_json::json!({"a": true, "b": false, "c": true})
    );
    // A local alias of the base is no member an importer can name.
    std::fs::write(&path, "import \"m.pkl\"\na = 1 is m.LA\n").unwrap();
    let base = spawn_test_http_server(
        "/Base.pkl",
        "typealias A = Int\nlocal typealias LA = Int\nclass C {}\nx = 1\n",
    );
    let mut evaluator = Evaluator::new();
    evaluator.set_http_rewrites(&[format!("https://example.com/={base}/")]);
    assert!(evaluator.eval_file(&path).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Native capabilities that hand out temporary directories through a symlink.
#[cfg(all(unix, feature = "package-zip"))]
struct LinkedTempDir {
    native: pklr::NativeCapabilities,
    dir: PathBuf,
}

#[cfg(all(unix, feature = "package-zip"))]
impl EvalCapabilities for LinkedTempDir {
    fn read_to_string(&mut self, path: &Path) -> pklr::Result<String> {
        self.native.read_to_string(path)
    }

    fn read_bytes(&mut self, path: &Path) -> pklr::Result<Vec<u8>> {
        self.native.read_bytes(path)
    }

    fn path_exists(&mut self, path: &Path) -> pklr::Result<bool> {
        self.native.path_exists(path)
    }

    fn canonicalize(&mut self, path: &Path) -> pklr::Result<PathBuf> {
        self.native.canonicalize(path)
    }

    fn extract_zip(&mut self, bytes: Vec<u8>, destination: &Path) -> pklr::Result<()> {
        self.native.extract_zip(bytes, destination)?;
        // A link in the package that leads out of it.
        std::os::unix::fs::symlink("../../other/elsewhere", destination.join("away"))
            .map_err(|error| pklr::Error::Io(destination.to_path_buf(), error))
    }

    fn read_env(&mut self, name: &str) -> pklr::Result<Option<String>> {
        self.native.read_env(name)
    }

    fn fetch_text(&mut self, url: &str) -> pklr::Result<String> {
        self.native.fetch_text(url)
    }

    fn fetch_bytes(&mut self, url: &str) -> pklr::Result<Vec<u8>> {
        self.native.fetch_bytes(url)
    }

    fn temp_dir(&mut self, _prefix: &str) -> pklr::Result<PathBuf> {
        Ok(self.dir.clone())
    }

    fn glob(&mut self, base: &Path, pattern: &str) -> pklr::Result<Vec<PathBuf>> {
        self.native.glob(base, pattern)
    }
}

/// The `found` property of `nested/Main.pkl` in a package of `entries`,
/// extracted to `link/pkg` beside an `outside.txt`.
#[cfg(all(unix, feature = "package-zip"))]
fn found_in_linked_package(tag: &str, entries: &[(&str, &str)]) -> serde_json::Value {
    let dir = std::env::temp_dir().join(format!(
        "pklr_test_native_linked_package_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("real/pkg")).unwrap();
    std::os::unix::fs::symlink("real", dir.join("link")).unwrap();
    std::fs::write(dir.join("real/outside.txt"), "outside").unwrap();
    std::fs::create_dir_all(dir.join("other/elsewhere")).unwrap();
    std::fs::write(
        dir.join("other/elsewhere/helper.pkl"),
        "found = read?(\".../outside.txt\")?.text ?? \"bounded\"\n",
    )
    .unwrap();
    let zip = package_zip_entries(entries);
    let server = common::DelayedServer::start_bytes(
        move |path| (path == "/pkg@1.0.0.zip").then(|| zip.clone()),
        std::time::Duration::ZERO,
    );
    let mut evaluator = Evaluator::with_capabilities(LinkedTempDir {
        native: Default::default(),
        dir: dir.join("link/pkg"),
    });
    evaluator.set_http_rewrites(&[format!("https://example.com/={}/", server.base)]);

    let json = evaluator
        .eval_source(
            "import \"package://example.com/pkg@1.0.0#/nested/Main.pkl\"\nfound = Main.found\n",
            Path::new("entry.pkl"),
        )
        .unwrap()
        .to_json();

    let _ = std::fs::remove_dir_all(&dir);
    json["found"].clone()
}

#[cfg(all(unix, feature = "package-zip"))]
#[test]
fn triple_dot_reads_stay_inside_a_package_extracted_through_a_symlink() {
    // The triple-dot import loads `helper.pkl` by its resolved path.
    let found = found_in_linked_package(
        "bound",
        &[
            (
                "helper.pkl",
                "found = read?(\".../outside.txt\")?.text ?? \"bounded\"\n",
            ),
            (
                "nested/Main.pkl",
                "import \".../helper.pkl\"\nfound = helper.found\n",
            ),
        ],
    );
    assert_eq!(found, "bounded");
}

#[cfg(all(unix, feature = "package-zip"))]
#[test]
fn triple_dot_reads_in_a_package_find_the_nearest_file_past_dot_segments() {
    let found = found_in_linked_package(
        "nearest",
        &[
            ("value.txt", "far"),
            ("sub/value.txt", "near"),
            (
                "sub/dir/helper.pkl",
                "found = read(\".../value.txt\").text\n",
            ),
            (
                "nested/Main.pkl",
                "import \"../sub/dir/helper.pkl\"\nfound = helper.found\n",
            ),
        ],
    );
    assert_eq!(found, "near");
}

#[cfg(all(unix, feature = "package-zip"))]
#[test]
fn triple_dot_reads_through_a_link_out_of_a_package_do_not_walk_up_from_inside_it() {
    let found = found_in_linked_package(
        "away",
        &[(
            "nested/Main.pkl",
            "import \"../away/helper.pkl\"\nfound = helper.found\n",
        )],
    );
    assert_eq!(found, "bounded");
}

// Making a link on Windows needs a privilege it does not grant by default.
#[cfg(all(unix, feature = "package-zip"))]
#[test]
fn package_uri_resource_reads_that_may_leave_the_package_are_incomplete() {
    let dir = std::env::temp_dir().join(format!(
        "pklr_test_native_package_reads_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("main.pkl");

    let linked = {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("data.txt", options).unwrap();
        writer.add_symlink("link", "data.txt", options).unwrap();
        writer.finish().unwrap().into_inner()
    };
    for (zip, incomplete) in [(package_zip("data.txt", "hi"), false), (linked, true)] {
        std::fs::write(
            &path,
            "a = read(\"package://example.com/pkg@1.0.0#/data.txt\").text\n",
        )
        .unwrap();
        let (_, reads) = pklr::EvaluatorBuilder::new()
            .package_cache_dir(dir.join("cache"))
            .offline(true)
            .preload_package("https://example.com/pkg@1.0.0.zip", "zip", zip)
            .eval_with_resource_reads(&path)
            .unwrap();
        assert_eq!(reads.incomplete, incomplete);
        assert!(reads.files.is_empty());
        let _ = std::fs::remove_dir_all(dir.join("cache"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
