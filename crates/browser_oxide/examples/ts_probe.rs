//! Turnstile probe: load a minimal host page (explicit render) under the demo origin and pump until a token
//! or error callback, printing timeline + console. Usage: ts_probe [sitekey] [secs]
use std::time::{Duration, Instant};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let sitekey = args.next().unwrap_or_else(|| "0x4AAAAAAAA6ulk8fhx8AjD-".to_string());
    let secs: u64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(40);
    let url = "https://turnstile-demo.pages.dev/";
    let html = format!(
        r#"<!DOCTYPE html><html><head><meta charset="utf-8"><title>Turnstile Demo</title>
<script>window.__ts={{token:null,err:null,ev:[]}};window.onTok=function(t){{window.__ts.token=t}};window.onErr=function(e){{window.__ts.err=String(e)}};
window.cf__reactTurnstileOnLoad=function(){{window.__ts.ev.push('loaded');window.turnstile.render('#w',{{sitekey:'{sitekey}',action:'demo',cData:'customerdata',retry:'never',callback:window.onTok,'error-callback':window.onErr}})}};</script>
<script src="https://challenges.cloudflare.com/turnstile/v0/api.js?onload=cf__reactTurnstileOnLoad&render=explicit" async defer></script>
</head><body><main><h1>Turnstile Demo</h1><form><div id="w"></div></form></main></body></html>"#
    );
    let profile = browser_oxide::stealth::presets::chrome_148_windows();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let t0 = Instant::now();
            let init: Vec<String> = std::env::var("TS_INIT").ok().and_then(|p| std::fs::read_to_string(p).ok()).into_iter().collect();
            let client = browser_oxide::net::HttpClient::shared(&profile).expect("client");
            browser_oxide::js_runtime::extensions::fetch_ext::set_fetch_client(client.clone());
            let built = if std::env::var("TS_DIRECT").is_ok() {
                browser_oxide::Page::build_page_with_scripts_init_and_storage(&html, url, &profile, &client, &init, None).await
            } else {
                browser_oxide::Page::navigate_loop_internal(html.clone(), url.to_string(), profile, client, 1, 0, init, std::env::var("BROWSER_OXIDE_DEBUG_NAV").is_ok(), vec![], vec![], false, browser_oxide::Page::default_solvers()).await
            };
            let mut page = match built {
                Ok(p) => p,
                Err(e) => { eprintln!("navigate error: {e}"); return; }
            };
            let slice_ms: u64 = std::env::var("TS_SLICE").ok().and_then(|s| s.parse().ok()).unwrap_or(250);
            eprintln!("[probe] built in {} ms, frames={}", t0.elapsed().as_millis(), page.frame_count());
            let deadline = Instant::now() + Duration::from_secs(secs);
            let mut last = String::new();
            while Instant::now() < deadline {
                page.pump(Duration::from_millis(slice_ms)).await;
                let nm = page.pump_iframe_messages().await;
                if std::env::var("TS_PM").is_ok() {
                    let q = page.evaluate("String((globalThis._toChildMessages||[]).length)").unwrap_or_default();
                    eprintln!("[probe] pm pumped={nm} parentQ={q}");
                }
                let st = page.evaluate("JSON.stringify(window.__ts)").unwrap_or_default();
                if st != last {
                    eprintln!("[probe] +{}ms frames={} state={}", t0.elapsed().as_millis(), page.frame_count(), &st.chars().take(300).collect::<String>());
                    last = st.clone();
                }
                if st.contains("\"token\":\"") || st.contains("\"err\":\"") { break; }
            }
            if let Some(msgs) = page.console_messages(None) {
                for (lvl, m) in msgs.iter().take(80) { eprintln!("[console {lvl}] {}", m.chars().take(300).collect::<String>()); }
            }
            for i in 0..page.frame_count() {
                if let Some(msgs) = page.console_messages(Some(i)) {
                    for (lvl, m) in msgs.iter().take(80) { eprintln!("[frame{i} {lvl}] {}", m.chars().take(300).collect::<String>()); }
                }
            }
            if let Ok(path) = std::env::var("TS_FRAME_EVAL") {
                let js = std::fs::read_to_string(&path).unwrap_or_default();
                for i in 0..page.frame_count() {
                    match page.evaluate_in_frame(i, &js) {
                        Ok(v) => println!("FRAME_EVAL {i} {v}"),
                        Err(e) => println!("FRAME_EVAL {i} ERR {e}"),
                    }
                }
            }
            if let Ok(path) = std::env::var("TS_MAIN_EVAL") {
                let js = std::fs::read_to_string(&path).unwrap_or_default();
                println!("MAIN_EVAL {}", page.evaluate(&js).unwrap_or_else(|e| format!("ERR {e}")));
            }
            eprintln!("[probe] done in {} ms", t0.elapsed().as_millis());
        })
        .await;
}
