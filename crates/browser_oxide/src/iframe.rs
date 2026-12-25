//! Iframe support for browser_oxide.
//!
//! Each iframe with `srcdoc` gets its own DOM tree, V8 runtime, and event loop.
//! Communication between parent and child is via serialized postMessage.

use crate::dom::node::{NodeData, NodeId};
use crate::dom::Dom;
use crate::event_loop::BrowserEventLoop;
use crate::js_runtime::runtime::BrowserRuntimeOptions;
use crate::js_runtime::BrowserJsRuntime;
use std::time::Duration;
use tracing;

/// Info about an iframe found in the DOM.
pub struct IframeInfo {
    pub node_id: NodeId,
    pub srcdoc: Option<String>,
    pub src: Option<String>,
}

/// A child iframe with its own V8 runtime and DOM.
pub struct ChildIframe {
    pub node_id: NodeId,
    pub event_loop: BrowserEventLoop,
    pub client: crate::net::HttpClient,
}

impl ChildIframe {
    /// Create a child iframe from srcdoc HTML.
    pub async fn from_srcdoc(
        node_id: NodeId,
        html: &str,
        profile: &crate::stealth::StealthProfile,
        init_scripts: &[String],
    ) -> Result<Self, deno_core::error::AnyError> {
        let dom = crate::html_parser::parse_html(html);
        let scripts = crate::script_runner::find_scripts(&dom);
        let stylesheet_entries = crate::stylesheet_collector::find_stylesheets(&dom);
        let stylesheets = crate::stylesheet_collector::resolve_inline_only(&stylesheet_entries);

        let runtime = BrowserJsRuntime::with_options(
            dom,
            BrowserRuntimeOptions {
                stealth_profile: Some(profile.clone()),
                stylesheets,
                init_scripts: init_scripts.to_vec(),
                ..Default::default()
            },
        );
        let mut event_loop = BrowserEventLoop::new(runtime);

        // Execute scripts in the child's own V8 context. W2.7 — Chrome
        // reports `about:srcdoc` for srcdoc iframe stack frames.
        for (i, script) in scripts.iter().enumerate() {
            if script.src.is_some() {
                continue;
            } // Skip external scripts in srcdoc
            if script.code.trim().is_empty() {
                continue;
            }
            if let Err(e) = event_loop.execute_script_with_name(&script.code, "about:srcdoc") {
                tracing::warn!(script_index = i, error = %e, "iframe script error");
                event_loop.report_uncaught(&e);
            }
        }

        // No settle here: the embedder ticks the child alongside the parent
        // (`Page::pump`), or calls [`ChildIframe::settle`] at build time.

        let client = crate::net::HttpClient::shared(profile)
            .map_err(|e| deno_core::error::AnyError::msg(e.to_string()))?;
        Ok(Self {
            node_id,
            event_loop,
            client,
        })
    }

    /// Create a child iframe by navigating to `url` from the document at
    /// `parent_url`, the way Chrome loads a subframe: subframe navigation
    /// headers, the child document's scripts run in its own isolate, and a
    /// `window.parent`/`top` that behaves like a cross-origin WindowProxy
    /// when the origins differ. `init_scripts` run in the frame before its
    /// own scripts (CDP `addScriptToEvaluateOnNewDocument` semantics).
    pub async fn from_url(
        node_id: NodeId,
        url: &str,
        parent_url: &str,
        client: &crate::net::HttpClient,
        stealth_profile: Option<&crate::stealth::StealthProfile>,
        init_scripts: &[String],
    ) -> Result<Self, deno_core::error::AnyError> {
        // CSP `frame-src` enforcement (falls back to child-src then
        // default-src). Real Chrome refuses to navigate iframes whose
        // src violates the parent's CSP, surfacing the same network-
        // error shape we return on op_fetch blocks.
        if let Ok(parsed_url) = url::Url::parse(url) {
            if let Err(violated) = crate::js_runtime::extensions::fetch_ext::check_csp(
                crate::net::csp::Directive::FrameSrc,
                &parsed_url,
                None,
                false,
            ) {
                eprintln!(
                    "[csp] Refused to frame '{}' because it violates the following Content Security Policy directive: \"{}\".",
                    url, violated
                );
                return Err(deno_core::error::AnyError::msg(format!(
                    "iframe blocked by CSP: {}",
                    url
                )));
            }
        }

        let resp = client
            .get_subframe(url, parent_url)
            .await
            .map_err(|e| deno_core::error::AnyError::msg(format!("iframe fetch error: {}", e)))?;

        if !resp.ok() {
            return Err(deno_core::error::AnyError::msg(format!(
                "iframe fetch {} returned {}",
                url, resp.status
            )));
        }
        // After redirects, the document URL is the final response URL.
        let doc_url = if resp.url.is_empty() {
            url.to_string()
        } else {
            resp.url.clone()
        };
        let base = url::Url::parse(&doc_url)
            .map_err(|e| deno_core::error::AnyError::msg(format!("iframe url: {e}")))?;
        let profile = stealth_profile.cloned().unwrap_or_else(|| client.profile().clone());

        let html = resp.text();
        let html = if html.trim().is_empty() {
            "<html><head></head><body></body></html>".to_string()
        } else {
            html
        };
        // DEBUG: BROWSER_OXIDE_IFRAME_REWRITE=<file of "regex\n=>\nreplacement" blocks separated by "\n%%\n">
        // applied to the fetched frame HTML (reverse-engineering hook; off by default).
        let html = match std::env::var("BROWSER_OXIDE_IFRAME_REWRITE").ok().and_then(|p| std::fs::read_to_string(p).ok()) {
            Some(spec) => {
                let mut h = html;
                for block in spec.split("\n%%\n") {
                    if let Some((pat, rep)) = block.split_once("\n=>\n") {
                        if let Ok(re) = regex::Regex::new(pat.trim()) {
                            let n = re.find_iter(&h).count();
                            h = re.replace(&h, rep.trim_end_matches('\n')).into_owned();
                            eprintln!("[iframe-rewrite] {} match(es) for {}", n, &pat.trim().chars().take(60).collect::<String>());
                        }
                    }
                }
                h
            }
            None => html,
        };

        let dom = crate::html_parser::parse_html(&html);
        let scripts = crate::script_runner::find_scripts(&dom);
        let stylesheet_entries = crate::stylesheet_collector::find_stylesheets(&dom);

        let mut stylesheets = Vec::new();
        for entry in &stylesheet_entries {
            match entry {
                crate::stylesheet_collector::StylesheetEntry::Inline(css) => {
                    stylesheets.push(css.clone());
                }
                crate::stylesheet_collector::StylesheetEntry::External(href) => {
                    let Ok(full_url) = base.join(href) else { continue };
                    let mut hdrs = crate::net::headers::script_subresource_headers(
                        &profile,
                        full_url.as_str(),
                        &doc_url,
                    );
                    for (k, v) in hdrs.iter_mut() {
                        if k.eq_ignore_ascii_case("sec-fetch-dest") {
                            *v = "style".to_string();
                        } else if k.eq_ignore_ascii_case("accept") {
                            *v = "text/css,*/*;q=0.1".to_string();
                        }
                    }
                    if let Ok(resp) = client
                        .get_follow_exact_headers(full_url.as_str(), &hdrs, 10)
                        .await
                    {
                        if resp.ok() {
                            let text = resp.text();
                            if !text.trim_start().starts_with("<!") {
                                stylesheets.push(text);
                            }
                        }
                    }
                }
            }
        }

        let options = BrowserRuntimeOptions {
            stylesheets,
            is_secure_context: crate::page::is_secure_url(&doc_url),
            stealth_profile: Some(profile.clone()),
            ..Default::default()
        };

        let runtime = BrowserJsRuntime::with_options(dom, options);
        let mut event_loop = BrowserEventLoop::new(runtime);

        // Initial document URL — URL-state setup, not a navigation.
        let url_js = serde_json::to_string(&doc_url)?;
        event_loop
            .execute_script(&format!("location.href = {url_js};"))
            .ok();
        event_loop.reset_nav_pending();

        let parent_origin = url::Url::parse(parent_url)
            .map(|u| u.origin().ascii_serialization())
            .unwrap_or_else(|_| "null".to_string());
        let cross_origin = parent_origin != base.origin().ascii_serialization();
        let referrer = crate::net::headers::default_referrer(parent_url, &doc_url).unwrap_or_default();
        let bootstrap = frame_bootstrap_js(&parent_origin, cross_origin, &referrer)?;
        let _ = event_loop.execute_script_with_name(&bootstrap, "frame_bootstrap");
        for code in init_scripts {
            if let Err(e) = event_loop.execute_script(code) {
                event_loop.report_uncaught(&e);
            }
        }

        for (i, script) in scripts.iter().enumerate() {
            let (code, name) = match &script.src {
                Some(src) => {
                    let Ok(full_url) = base.join(src) else { continue };
                    let Some(code) = fetch_classic_script(client, &profile, &full_url, &doc_url).await
                    else {
                        continue;
                    };
                    (code, full_url.to_string())
                }
                None => (script.code.clone(), doc_url.clone()),
            };
            if code.trim().is_empty() {
                continue;
            }
            // W2.7 — scripts are named by their URL (external src, or the
            // frame document URL for inline): Chrome stack frames are
            // URL-tagged, not anonymous.
            if let Err(e) = event_loop.execute_script_with_name(&code, &name) {
                tracing::warn!(script_index = i, error = %e, "iframe script error");
                event_loop.report_uncaught(&e);
            }
        }

        // Fire DOMContentLoaded and load lifecycle events inside the iframe context
        let lifecycle_js = r#"
            if (globalThis._browser_oxide) {
                globalThis._browser_oxide.__documentReadyState = 'complete';
            }
            document.dispatchEvent(new Event('DOMContentLoaded', { bubbles: true }));
            window.dispatchEvent(new Event('load'));
        "#;
        let _ = event_loop.execute_script_with_name(lifecycle_js, "lifecycle");

        Ok(Self {
            node_id,
            event_loop,
            client: client.clone(),
        })
    }

    /// Run the child's event loop until idle or `timeout` — the build-time
    /// settle for frames present in the initial document.
    pub async fn settle(&mut self, timeout: Duration) {
        crate::js_runtime::extensions::fetch_ext::set_fetch_client(self.client.clone());
        if let Err(e) = self.event_loop.run_until_idle(timeout).await {
            tracing::warn!(error = %e, "iframe settle error");
            self.event_loop.report_uncaught(&e);
        }
    }

    /// Evaluate JS in the child's V8 context.
    pub fn evaluate(&mut self, js: &str) -> Result<String, deno_core::error::AnyError> {
        crate::js_runtime::extensions::fetch_ext::set_fetch_client(self.client.clone());
        self.event_loop.execute_script(js)
    }

    /// Query the child's DOM for text content of a selector match.
    pub fn query_text(&mut self, selector: &str) -> Option<String> {
        self.evaluate(&format!(
            r#"(() => {{ const el = document.querySelector("{}"); return el ? el.textContent : ""; }})()"#,
            selector.replace('"', "\\\"")
        )).ok().filter(|s| !s.is_empty())
    }
}

/// Fetch a classic `<script src>` for a frame document. `data:` URLs are
/// decoded in place; network URLs get script-subresource headers. Returns
/// `None` on failure or when the server answered with an HTML error page.
async fn fetch_classic_script(
    client: &crate::net::HttpClient,
    profile: &crate::stealth::StealthProfile,
    url: &url::Url,
    document_url: &str,
) -> Option<String> {
    match url.scheme() {
        "data" => crate::net::data_url::decode_text(url.as_str()),
        "http" | "https" => {
            let hdrs =
                crate::net::headers::script_subresource_headers(profile, url.as_str(), document_url);
            let resp = client
                .get_follow_exact_headers(url.as_str(), &hdrs, 10)
                .await
                .ok()?;
            let text = resp.text();
            (resp.ok() && !text.trim_start().starts_with("<!")).then_some(text)
        }
        _ => None,
    }
}

/// Child-realm setup for a frame embedded by a document of `parent_origin`.
///
/// - `location.ancestorOrigins` / `document.referrer` reflect the embedder.
/// - `window.parent` / `window.top` are a WindowProxy for the embedder. When
///   cross-origin it exposes only the cross-origin-accessible members
///   (`postMessage`, `closed`, `length`, `window`/`self`/`frames`/`top`/
///   `parent`, `focus`/`blur`/`close`, a write-only `location`); anything
///   else throws `SecurityError`, as in Chrome. `postMessage` queues to
///   `_toParentMessages`, drained by `Page::pump_iframe_messages`.
/// - `window.frameElement` is `null`. Chrome returns `null` for a
///   cross-origin embedder; a same-origin embedder's element lives in
///   another isolate here and cannot be exposed.
/// - `document.hasFocus()` is `false` (focus stays in the top document).
fn frame_bootstrap_js(
    parent_origin: &str,
    cross_origin: bool,
    referrer: &str,
) -> Result<String, serde_json::Error> {
    const TEMPLATE: &str = r#"(function () {
    const PARENT_ORIGIN = __PARENT_ORIGIN__;
    const CROSS_ORIGIN = __CROSS_ORIGIN__;
    const TAG = Symbol.for('__browser_oxide_native__');
    const bo = globalThis._browser_oxide;
    if (bo) {
        bo.__ancestorOrigins = [PARENT_ORIGIN];
        bo.__documentReferrer = __REFERRER__;
    }
    const queue = [];
    Object.defineProperty(globalThis, '_toParentMessages', { value: queue, configurable: true, enumerable: false, writable: true });
    const selfOrigin = () => (globalThis.location && globalThis.location.origin) || 'null';
    const native = (fn, name) => {
        Object.defineProperty(fn, 'name', { value: name, configurable: true });
        Object.defineProperty(fn, TAG, { value: name, configurable: true });
        return fn;
    };
    const blocked = () => new DOMException(
        'Blocked a frame with origin "' + selfOrigin() + '" from accessing a cross-origin frame.',
        'SecurityError');
    const postMessage = native({ postMessage(message, targetOrigin) {
        let t = targetOrigin;
        if (t !== null && typeof t === 'object') t = t.targetOrigin;
        t = t === undefined ? '/' : String(t);
        if (t === '/') t = selfOrigin();
        if (t !== '*') {
            let origin;
            try { origin = new URL(t).origin; } catch (_) {
                throw new DOMException("Failed to execute 'postMessage' on 'Window': Invalid target origin '" + t + "' in a call to 'postMessage'.", 'SyntaxError');
            }
            if (origin !== PARENT_ORIGIN) return;
        }
        queue.push({ data: message, origin: selfOrigin(), targetOrigin: t });
    } }.postMessage, 'postMessage');
    const noop = (name) => native({ [name]() {} }[name], name);
    // Cross-origin Location: only `replace()` and the `href` setter are
    // accessible; any read throws SecurityError.
    const locReplace = native({ replace() {} }.replace, 'replace');
    const crossLocation = new Proxy(Object.create(null), {
        get(_t, p) {
            if (p === 'replace') return locReplace;
            if (p === 'then' || typeof p === 'symbol') return undefined;
            throw blocked();
        },
        set(_t, p) { if (p === 'href') return true; throw blocked(); },
        ownKeys() { throw blocked(); },
        getOwnPropertyDescriptor() { throw blocked(); },
        getPrototypeOf() { return null; },
    });
    let proxy;
    const allowed = {
        postMessage,
        closed: false,
        length: 0,
        focus: noop('focus'),
        blur: noop('blur'),
        close: noop('close'),
        opener: null,
    };
    proxy = new Proxy(Object.create(null), {
        get(_t, p) {
            if (p === 'window' || p === 'self' || p === 'frames' || p === 'top' || p === 'parent') return proxy;
            if (p === 'location') {
                if (CROSS_ORIGIN) return crossLocation;
                return { href: PARENT_ORIGIN + '/', origin: PARENT_ORIGIN };
            }
            if (Object.prototype.hasOwnProperty.call(allowed, p)) return allowed[p];
            if (p === 'then' || typeof p === 'symbol') return undefined;
            if (CROSS_ORIGIN) throw blocked();
            return undefined;
        },
        set(_t, p) {
            if (p === 'location') return true;
            if (CROSS_ORIGIN) throw blocked();
            return false;
        },
        has(_t, p) { return p in allowed || p === 'window' || p === 'self' || p === 'frames' || p === 'top' || p === 'parent' || p === 'location'; },
        ownKeys() { if (CROSS_ORIGIN) throw blocked(); return []; },
        getOwnPropertyDescriptor(_t, p) { if (CROSS_ORIGIN) throw blocked(); return undefined; },
        getPrototypeOf() { return null; },
        setPrototypeOf() { if (CROSS_ORIGIN) throw blocked(); return false; },
        defineProperty() { if (CROSS_ORIGIN) throw blocked(); return false; },
        deleteProperty() { if (CROSS_ORIGIN) throw blocked(); return false; },
    });
    const accessor = (name, value) => Object.defineProperty(globalThis, name, {
        get: native({ get [name]() { return value; } }.__lookupGetter__(name), 'get ' + name),
        set: undefined,
        configurable: true,
        enumerable: true,
    });
    accessor('parent', proxy);
    accessor('top', proxy);
    accessor('frameElement', null);
    // A frame's document does not have focus unless the user focused into
    // it; the top-level document keeps it.
    for (let o = document; o; o = Object.getPrototypeOf(o)) {
        const d = Object.getOwnPropertyDescriptor(o, 'hasFocus');
        if (d) {
            Object.defineProperty(o, 'hasFocus', Object.assign(d, {
                value: native({ hasFocus() { return false; } }.hasFocus, 'hasFocus'),
            }));
            break;
        }
    }
})();"#;
    Ok(TEMPLATE
        .replace("__PARENT_ORIGIN__", &serde_json::to_string(parent_origin)?)
        .replace("__CROSS_ORIGIN__", if cross_origin { "true" } else { "false" })
        .replace("__REFERRER__", &serde_json::to_string(referrer)?))
}

/// Find all `<iframe>` elements in the DOM.
pub fn find_iframes(dom: &Dom) -> Vec<IframeInfo> {
    let mut iframes = Vec::new();
    collect_iframes(dom, NodeId::DOCUMENT, &mut iframes);
    iframes
}

fn collect_iframes(dom: &Dom, node_id: NodeId, iframes: &mut Vec<IframeInfo>) {
    let children = dom.children(node_id);
    for child_id in children {
        if let Some(node) = dom.get(child_id) {
            if let NodeData::Element(elem) = &node.data {
                if elem.name.local.eq_ignore_ascii_case("iframe") {
                    let srcdoc = elem
                        .attrs
                        .iter()
                        .find(|a| a.name.local == "srcdoc")
                        .map(|a| a.value.clone());
                    let src = elem
                        .attrs
                        .iter()
                        .find(|a| a.name.local == "src")
                        .map(|a| a.value.clone());
                    iframes.push(IframeInfo {
                        node_id: child_id,
                        srcdoc,
                        src,
                    });
                }
                if let Some(sr) = elem.shadow_root {
                    collect_iframes(dom, sr, iframes);
                }
            }
            collect_iframes(dom, child_id, iframes);
        }
    }
}
