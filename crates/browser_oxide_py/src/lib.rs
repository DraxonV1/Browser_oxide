//! Python bindings for browser_oxide (PyO3).
//!
//! Idiomatic Python surface over [`browser_oxide_host`]: `Browser`, `Page`,
//! `Profile`. The engine is `!Send` (per-thread V8); `browser_oxide_host` runs
//! it on a dedicated thread, so the `Browser`/`Page` objects are ordinary
//! GIL-friendly Python objects and the GIL is released during navigation.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use browser_oxide::host::{stealth::presets, EngineHandle, PageSnapshot, StealthProfile};
use browser_oxide::net::HttpClient;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;

fn to_pyerr<E: std::fmt::Display>(e: E) -> PyErr {
    PyRuntimeError::new_err(e.to_string())
}

fn header_pairs(headers: Option<HashMap<String, String>>) -> Vec<(String, String)> {
    headers.unwrap_or_default().into_iter().collect()
}

fn run_http<T, F, Fut>(fut_factory: F) -> PyResult<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, browser_oxide::net::error::NetError>>,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(to_pyerr)?;
    let local = tokio::task::LocalSet::new();
    local.block_on(&rt, fut_factory()).map_err(to_pyerr)
}

fn response_to_py(resp: browser_oxide::net::Response) -> HttpResponse {
    HttpResponse {
        status: resp.status,
        url: resp.url,
        headers: resp.headers,
        set_cookies: resp.set_cookies,
        body: resp.body,
    }
}

fn normalize_proxy(raw: &str) -> String {
    let s = raw.trim();
    if s.contains("://") {
        s.to_string()
    } else {
        format!("http://{s}")
    }
}

fn apply_proxy(profile: &mut StealthProfile, proxy: Option<String>) -> PyResult<()> {
    if let Some(raw) = proxy {
        if !raw.trim().is_empty() {
            let url = normalize_proxy(&raw);
            browser_oxide::net::proxy::ProxyConfig::parse(&url).map_err(to_pyerr)?;
            profile.proxy = Some(url);
        }
    }
    Ok(())
}

/// A browser identity (TLS + headers + navigator + GPU + fingerprint seeds).
#[pyclass(module = "browser_oxide._native", from_py_object)]
#[derive(Clone)]
struct Profile {
    inner: StealthProfile,
}

#[pymethods]
impl Profile {
    /// Chrome 148 on macOS (the default).
    #[staticmethod]
    fn chrome() -> Self {
        Self {
            inner: presets::chrome_148_macos(),
        }
    }
    /// Firefox 135 on macOS (real NSS ClientHello).
    #[staticmethod]
    fn firefox() -> Self {
        Self {
            inner: presets::firefox_135_macos(),
        }
    }
    /// Safari 18 on iPhone 15 Pro.
    #[staticmethod]
    fn iphone() -> Self {
        Self {
            inner: presets::iphone_15_pro_safari_18(),
        }
    }
    /// Chrome 148 on Pixel 9 Pro (Android).
    #[staticmethod]
    fn pixel() -> Self {
        Self {
            inner: presets::pixel_9_pro_chrome_148(),
        }
    }
    /// Chrome on Windows 10.
    #[staticmethod]
    fn chrome_windows() -> Self {
        Self { inner: presets::chrome_148_windows() }
    }
    /// Chrome 150 on Windows 10.
    #[staticmethod]
    fn chrome_150() -> Self {
        Self { inner: presets::chrome_150_windows() }
    }
    /// Chrome 150 on macOS.
    #[staticmethod]
    fn chrome_150_macos() -> Self {
        Self { inner: presets::chrome_150_macos() }
    }
    /// Firefox on Windows 10.
    #[staticmethod]
    fn firefox_windows() -> Self {
        Self { inner: presets::firefox_135_windows() }
    }
    /// Random desktop browser profile.
    #[staticmethod]
    fn random_desktop() -> Self {
        Self { inner: presets::random_desktop() }
    }
    /// Load a custom profile from a YAML or JSON file.
    #[staticmethod]
    fn from_file(path: &str) -> PyResult<Self> {
        StealthProfile::load_from_file(path)
            .map(|inner| Self { inner })
            .map_err(to_pyerr)
    }

    fn __repr__(&self) -> String {
        format!("Profile(user_agent={:?})", self.inner.user_agent)
    }
}

/// A stealth headless browser. Spawns the engine thread on construction; the
/// thread is shut down when the object (and any pages from it) are dropped.
#[pyclass(module = "browser_oxide._native")]
struct Browser {
    engine: Arc<EngineHandle>,
    profile: StealthProfile,
    init_scripts: std::sync::Mutex<Vec<String>>,
}

#[pymethods]
impl Browser {
    #[new]
    #[pyo3(signature = (profile=None, proxy=None))]
    fn new(profile: Option<Profile>, proxy: Option<String>) -> PyResult<Self> {
        let mut inner = profile
            .map(|p| p.inner)
            .unwrap_or_else(presets::chrome_148_macos);
        apply_proxy(&mut inner, proxy)?;
        Ok(Browser {
            engine: Arc::new(EngineHandle::spawn()),
            profile: inner,
            init_scripts: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// Register JS evaluated in every document of subsequent navigations —
    /// the top document and each child frame — before the document's own
    /// scripts (like Playwright's `add_init_script`).
    fn add_init_script(&self, js: &str) {
        self.init_scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(js.to_string());
    }

    /// Navigate to `url` and return a `Page`. Releases the GIL while the engine
    /// thread does the work.
    #[pyo3(signature = (url, max_iterations=5))]
    fn navigate(&self, py: Python<'_>, url: &str, max_iterations: u8) -> PyResult<Page> {
        let engine = Arc::clone(&self.engine);
        let profile = self.profile.clone();
        let url = url.to_string();
        let scripts = self
            .init_scripts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let snap = py
            .detach(move || engine.navigate_with_scripts(&url, profile, max_iterations, scripts))
            .map_err(to_pyerr)?;
        Ok(Page {
            engine: Arc::clone(&self.engine),
            snap,
        })
    }

    /// Console messages `(level, text)` of the current page's top document,
    /// or of child frame `frame`; includes uncaught exceptions.
    #[pyo3(signature = (frame=None))]
    fn console_messages(&self, py: Python<'_>, frame: Option<usize>) -> PyResult<Vec<(String, String)>> {
        let engine = Arc::clone(&self.engine);
        py.detach(move || engine.console_messages(frame)).map_err(to_pyerr)
    }

    /// Evaluate JS against the most recently navigated page.
    /// If `await_promise=true`, waits for any returned Promise to resolve and returns its JSON value.
    #[pyo3(signature = (js, await_promise=false, timeout_ms=15000))]
    fn evaluate(
        &self,
        py: Python<'_>,
        js: &str,
        await_promise: bool,
        timeout_ms: u64,
    ) -> PyResult<String> {
        let engine = Arc::clone(&self.engine);
        let js = js.to_string();
        if await_promise {
            py.detach(move || engine.evaluate_async(&js, timeout_ms))
                .map_err(to_pyerr)
        } else {
            py.detach(move || engine.evaluate(&js)).map_err(to_pyerr)
        }
    }

    /// Evaluate JS and wait if it returns a Promise. Result is JSON text.
    #[pyo3(signature = (js, timeout_ms=15000))]
    fn evaluate_async(&self, py: Python<'_>, js: &str, timeout_ms: u64) -> PyResult<String> {
        let engine = Arc::clone(&self.engine);
        let js = js.to_string();
        py.detach(move || engine.evaluate_async(&js, timeout_ms))
            .map_err(to_pyerr)
    }

    #[getter]
    fn proxy(&self) -> Option<String> {
        self.profile.proxy.clone()
    }

    /// Total number of active child iframes in the current page.
    fn frame_count(&self, py: Python<'_>) -> PyResult<usize> {
        let engine = Arc::clone(&self.engine);
        py.detach(move || engine.frame_count()).map_err(to_pyerr)
    }

    /// Evaluate JS inside a child iframe by 0-based index.
    fn evaluate_frame(&self, py: Python<'_>, index: usize, js: &str) -> PyResult<String> {
        let engine = Arc::clone(&self.engine);
        let js = js.to_string();
        py.detach(move || engine.evaluate_frame(index, &js)).map_err(to_pyerr)
    }

    /// `querySelector(selector).textContent` against the current page.
    fn query_text(&self, py: Python<'_>, selector: &str) -> PyResult<Option<String>> {
        let engine = Arc::clone(&self.engine);
        let selector = selector.to_string();
        py.detach(move || engine.query_text(&selector))
            .map_err(to_pyerr)
    }

    /// Return all captured network requests made by the page as a JSON string.
    fn network_log(&self, py: Python<'_>) -> PyResult<String> {
        let engine = Arc::clone(&self.engine);
        py.detach(move || engine.evaluate("JSON.stringify(window._browser_oxide?.__fetchLog || window.__fetchLog || [])"))
            .map_err(to_pyerr)
    }

    /// Fingerprinted GET (same TLS/H2/cookies as this Browser profile).
    #[pyo3(signature = (url, headers=None, follow=true))]
    fn get(
        &self,
        py: Python<'_>,
        url: &str,
        headers: Option<HashMap<String, String>>,
        follow: bool,
    ) -> PyResult<HttpResponse> {
        let profile = self.profile.clone();
        let url = url.to_string();
        let extra = header_pairs(headers);
        py.detach(move || {
            run_http(|| async move {
                let client = HttpClient::shared(&profile)?;
                if follow {
                    if extra.is_empty() {
                        client.get_follow(&url, 10).await
                    } else {
                        client.get_follow_with_headers(&url, &extra, 10).await
                    }
                } else if extra.is_empty() {
                    client.get(&url).await
                } else {
                    client.get_with_headers(&url, &extra).await
                }
            })
            .map(response_to_py)
        })
    }

    /// Fingerprinted POST (same TLS/H2/cookies as this Browser profile).
    #[pyo3(signature = (url, body=None, headers=None, follow=true))]
    fn post(
        &self,
        py: Python<'_>,
        url: &str,
        body: Option<&str>,
        headers: Option<HashMap<String, String>>,
        follow: bool,
    ) -> PyResult<HttpResponse> {
        let profile = self.profile.clone();
        let url = url.to_string();
        let body = body.unwrap_or("").to_string();
        let extra = header_pairs(headers);
        py.detach(move || {
            run_http(|| async move {
                let client = HttpClient::shared(&profile)?;
                if follow {
                    client
                        .post_bytes_follow(&url, body.as_bytes(), &extra, 10)
                        .await
                } else {
                    client
                        .post_bytes_with_headers(&url, body.as_bytes(), &extra)
                        .await
                }
            })
            .map(response_to_py)
        })
    }

    /// Idempotent; the engine thread is also stopped on drop.
    fn close(&self) {}

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_value=None, _traceback=None))]
    fn __exit__(
        &self,
        _exc_type: Option<Py<pyo3::PyAny>>,
        _exc_value: Option<Py<pyo3::PyAny>>,
        _traceback: Option<Py<pyo3::PyAny>>,
    ) -> bool {
        false
    }
}

/// A rendered page. Accessors are properties; `evaluate`/`query_text` run
/// against the engine's current page.
#[pyclass(module = "browser_oxide._native")]
struct Page {
    engine: Arc<EngineHandle>,
    snap: PageSnapshot,
}

#[pymethods]
impl Page {
    #[getter]
    fn url(&self) -> &str {
        &self.snap.url
    }
    #[getter]
    fn title(&self) -> &str {
        &self.snap.title
    }
    #[getter]
    fn html(&self) -> &str {
        &self.snap.html
    }
    #[getter]
    fn text(&self) -> &str {
        &self.snap.text
    }
    /// One of: pass / thin-shell / render-incomplete / edge-block / sensor-fail
    /// / challenge-incomplete (compares equal to the Python `Verdict` enum).
    #[getter]
    fn verdict(&self) -> &str {
        &self.snap.verdict
    }
    #[getter]
    fn is_challenge(&self) -> bool {
        self.snap.is_challenge
    }
    /// Evaluate JS in this page.
    /// If `await_promise=true`, waits for any returned Promise to resolve and returns its JSON value.
    #[pyo3(signature = (js, await_promise=false, timeout_ms=15000))]
    fn evaluate(
        &self,
        py: Python<'_>,
        js: &str,
        await_promise: bool,
        timeout_ms: u64,
    ) -> PyResult<String> {
        let engine = Arc::clone(&self.engine);
        let js = js.to_string();
        if await_promise {
            py.detach(move || engine.evaluate_async(&js, timeout_ms))
                .map_err(to_pyerr)
        } else {
            py.detach(move || engine.evaluate(&js)).map_err(to_pyerr)
        }
    }

    /// Evaluate JS and wait if it returns a Promise. Result is JSON text.
    #[pyo3(signature = (js, timeout_ms=15000))]
    fn evaluate_async(&self, py: Python<'_>, js: &str, timeout_ms: u64) -> PyResult<String> {
        let engine = Arc::clone(&self.engine);
        let js = js.to_string();
        py.detach(move || engine.evaluate_async(&js, timeout_ms))
            .map_err(to_pyerr)
    }

    /// Console messages `(level, text)` of this page's top document, or of
    /// child frame `frame`; includes uncaught exceptions.
    #[pyo3(signature = (frame=None))]
    fn console_messages(&self, py: Python<'_>, frame: Option<usize>) -> PyResult<Vec<(String, String)>> {
        let engine = Arc::clone(&self.engine);
        py.detach(move || engine.console_messages(frame)).map_err(to_pyerr)
    }

    /// Total number of active child iframes in this page.
    fn frame_count(&self, py: Python<'_>) -> PyResult<usize> {
        let engine = Arc::clone(&self.engine);
        py.detach(move || engine.frame_count()).map_err(to_pyerr)
    }

    /// Evaluate JS directly inside a child iframe by 0-based index.
    fn evaluate_frame(&self, py: Python<'_>, index: usize, js: &str) -> PyResult<String> {
        let engine = Arc::clone(&self.engine);
        let js = js.to_string();
        py.detach(move || engine.evaluate_frame(index, &js)).map_err(to_pyerr)
    }

    fn query_text(&self, py: Python<'_>, selector: &str) -> PyResult<Option<String>> {
        let engine = Arc::clone(&self.engine);
        let selector = selector.to_string();
        py.detach(move || engine.query_text(&selector))
            .map_err(to_pyerr)
    }

    /// Return all captured network requests made by the page as a JSON string.
    fn network_log(&self, py: Python<'_>) -> PyResult<String> {
        let engine = Arc::clone(&self.engine);
        py.detach(move || engine.evaluate("JSON.stringify(window._browser_oxide?.__fetchLog || window.__fetchLog || [])"))
            .map_err(to_pyerr)
    }

    fn __repr__(&self) -> String {
        format!(
            "Page(url={:?}, verdict={:?}, bytes={})",
            self.snap.url,
            self.snap.verdict,
            self.snap.html.len()
        )
    }
}
#[pyclass(module = "browser_oxide._native")]
struct HttpResponse {
    status: u16,
    url: String,
    headers: HashMap<String, String>,
    set_cookies: Vec<String>,
    body: Vec<u8>,
}

#[pymethods]
impl HttpResponse {
    #[getter]
    fn status(&self) -> u16 {
        self.status
    }
    #[getter]
    fn url(&self) -> &str {
        &self.url
    }
    #[getter]
    fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    #[getter]
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    #[getter]
    fn content(&self) -> Vec<u8> {
        self.body.clone()
    }
    #[getter]
    fn headers(&self) -> HashMap<String, String> {
        self.headers.clone()
    }
    #[getter]
    fn cookies(&self) -> Vec<String> {
        self.set_cookies.clone()
    }
    fn __repr__(&self) -> String {
        format!(
            "HttpResponse(status={}, url={:?}, bytes={})",
            self.status,
            self.url,
            self.body.len()
        )
    }
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<Browser>()?;
    m.add_class::<Page>()?;
    m.add_class::<Profile>()?;
    m.add_class::<HttpResponse>()?;
    Ok(())
}
