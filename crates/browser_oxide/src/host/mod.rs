//! `browser_oxide_host` — a `Send + Sync` handle over the `!Send` engine.
//!
//! `crate::Page` and the V8 isolate it owns are per-thread (`!Send`), so they
//! can never cross a thread boundary. Language bindings (Python, MCP, any FFI)
//! still need a *movable, shareable* handle they can call from an arbitrary
//! caller thread. This crate is that bridge: it owns one dedicated OS thread
//! running a current-thread tokio runtime + `LocalSet`, keeps the live `Page`
//! there, and marshals requests/results across channels. The `Page` never
//! moves; only `Send` snapshots cross back.
//!
//! ```no_run
//! let engine = browser_oxide::host::EngineHandle::spawn();
//! let snap = engine.navigate("https://example.com",
//!                            browser_oxide::stealth::presets::chrome_148_macos(), 5).unwrap();
//! println!("{} ({} bytes, {})", snap.title, snap.html.len(), snap.verdict);
//! let ua = engine.evaluate("navigator.userAgent").unwrap();
//! ```

use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Mutex;
use std::thread::JoinHandle;

pub use crate::stealth::{self, StealthProfile};

/// A `Send` snapshot of a rendered page (the `Page` itself stays on the engine
/// thread).
#[derive(Debug, Clone)]
pub struct PageSnapshot {
    pub url: String,
    pub title: String,
    pub html: String,
    pub text: String,
    /// Honest outcome tag: `pass`, `thin-shell`, `render-incomplete`,
    /// `edge-block`, `sensor-fail`, `challenge-incomplete`.
    pub verdict: String,
    /// Whether `verdict` is one of the challenge classes.
    pub is_challenge: bool,
}

/// Errors surfaced across the channel boundary (all `Send`).
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("engine thread is no longer running")]
    Disconnected,
    #[error("no current page — call navigate() first")]
    NoPage,
    #[error("engine error: {0}")]
    Engine(String),
}

enum Cmd {
    Navigate {
        url: String,
        profile: Box<StealthProfile>,
        max_iter: u8,
        init_scripts: Vec<String>,
        reply: Sender<Result<PageSnapshot, HostError>>,
    },
    ConsoleMessages {
        frame: Option<usize>,
        reply: Sender<Result<Vec<(String, String)>, HostError>>,
    },
    Evaluate {
        js: String,
        reply: Sender<Result<String, HostError>>,
    },
    EvaluateAsync {
        js: String,
        timeout_ms: u64,
        reply: Sender<Result<String, HostError>>,
    },
    QueryText {
        selector: String,
        reply: Sender<Result<Option<String>, HostError>>,
    },
    FrameCount {
        reply: Sender<Result<usize, HostError>>,
    },
    EvaluateFrame {
        index: usize,
        js: String,
        reply: Sender<Result<String, HostError>>,
    },
    Shutdown,
}

/// A movable, cloneable* handle to the engine thread.
///
/// \*Clone the inner `Sender` if you need multiple producers; the bundled
/// thread join lives on the original handle and runs on `Drop`.
pub struct EngineHandle {
    // `Mutex` makes the handle `Sync` (a bare `mpsc::Sender` is `!Sync`), so it
    // can sit behind an `Arc` shared by the Python `Browser`/`Page` objects and
    // be borrowed across `Python::allow_threads`.
    tx: Mutex<Sender<Cmd>>,
    thread: Option<JoinHandle<()>>,
}

impl EngineHandle {
    /// Spawn the dedicated engine thread and return a handle to it.
    pub fn spawn() -> Self {
        let (tx, rx) = channel::<Cmd>();
        let thread = std::thread::Builder::new()
            .name("browser-oxide-engine".into()).stack_size(16 * 1024 * 1024)
            .spawn(move || engine_loop(rx))
            .expect("failed to spawn browser_oxide engine thread");
        EngineHandle {
            tx: Mutex::new(tx),
            thread: Some(thread),
        }
    }

    /// Navigate (cold path, humanized) and return a snapshot. Blocks the caller
    /// until the engine thread finishes the navigation.
    pub fn navigate(
        &self,
        url: &str,
        profile: StealthProfile,
        max_iter: u8,
    ) -> Result<PageSnapshot, HostError> {
        self.navigate_with_scripts(url, profile, max_iter, Vec::new())
    }

    /// [`EngineHandle::navigate`] with `init_scripts` evaluated in every
    /// document of the page (top document and child frames) before the
    /// document's own scripts.
    pub fn navigate_with_scripts(
        &self,
        url: &str,
        profile: StealthProfile,
        max_iter: u8,
        init_scripts: Vec<String>,
    ) -> Result<PageSnapshot, HostError> {
        let (reply, rx) = channel();
        self.tx
            .lock()
            .map_err(|_| HostError::Disconnected)?
            .send(Cmd::Navigate {
                url: url.to_string(),
                profile: Box::new(profile),
                max_iter,
                init_scripts,
                reply,
            })
            .map_err(|_| HostError::Disconnected)?;
        rx.recv().map_err(|_| HostError::Disconnected)?
    }

    /// Console messages `(level, text)` of the top document (`frame =
    /// None`) or child frame `frame`, including uncaught exceptions.
    pub fn console_messages(&self, frame: Option<usize>) -> Result<Vec<(String, String)>, HostError> {
        let (reply, rx) = channel();
        self.tx
            .lock()
            .map_err(|_| HostError::Disconnected)?
            .send(Cmd::ConsoleMessages { frame, reply })
            .map_err(|_| HostError::Disconnected)?;
        rx.recv().map_err(|_| HostError::Disconnected)?
    }

    /// Evaluate JS against the page from the most recent `navigate`.
    pub fn evaluate(&self, js: &str) -> Result<String, HostError> {
        let (reply, rx) = channel();
        self.tx
            .lock()
            .map_err(|_| HostError::Disconnected)?
            .send(Cmd::Evaluate {
                js: js.to_string(),
                reply,
            })
            .map_err(|_| HostError::Disconnected)?;
        rx.recv().map_err(|_| HostError::Disconnected)?
    }

    /// Evaluate JS and wait for a Promise. `timeout_ms` caps the wait.
    pub fn evaluate_async(&self, js: &str, timeout_ms: u64) -> Result<String, HostError> {
        let (reply, rx) = channel();
        self.tx
            .lock()
            .map_err(|_| HostError::Disconnected)?
            .send(Cmd::EvaluateAsync {
                js: js.to_string(),
                timeout_ms,
                reply,
            })
            .map_err(|_| HostError::Disconnected)?;
        rx.recv().map_err(|_| HostError::Disconnected)?
    }

    /// `querySelector(selector)?.textContent` against the current page.
    pub fn query_text(&self, selector: &str) -> Result<Option<String>, HostError> {
        let (reply, rx) = channel();
        self.tx
            .lock()
            .map_err(|_| HostError::Disconnected)?
            .send(Cmd::QueryText {
                selector: selector.to_string(),
                reply,
            })
            .map_err(|_| HostError::Disconnected)?;
        rx.recv().map_err(|_| HostError::Disconnected)?
    }

    /// Get number of child iframes on the current page.
    pub fn frame_count(&self) -> Result<usize, HostError> {
        let (reply, rx) = channel();
        self.tx
            .lock()
            .map_err(|_| HostError::Disconnected)?
            .send(Cmd::FrameCount { reply })
            .map_err(|_| HostError::Disconnected)?;
        rx.recv().map_err(|_| HostError::Disconnected)?
    }

    /// Evaluate JS inside a child iframe by 0-based index.
    pub fn evaluate_frame(&self, index: usize, js: &str) -> Result<String, HostError> {
        let (reply, rx) = channel();
        self.tx
            .lock()
            .map_err(|_| HostError::Disconnected)?
            .send(Cmd::EvaluateFrame {
                index,
                js: js.to_string(),
                reply,
            })
            .map_err(|_| HostError::Disconnected)?;
        rx.recv().map_err(|_| HostError::Disconnected)?
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(Cmd::Shutdown);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The engine thread's main loop. Owns the live `Page` and a current-thread
/// runtime + `LocalSet` (required because the engine spawns `!Send` tasks).
///
/// Between commands the live page keeps running like a browser tab
/// (`Page::pump`: timers, fetches, script-inserted iframes, postMessage),
/// so work a page schedules after `navigate` returns — widgets, frames —
/// progresses without the caller having to poll through `evaluate_async`.
fn engine_loop(rx: Receiver<Cmd>) {
    /// Pump slice while the page has work in flight.
    const PUMP_SLICE: std::time::Duration = std::time::Duration::from_millis(50);
    /// How long to block for a command once the page is idle before
    /// re-checking it (a quiescent page may still get script-inserted work).
    const IDLE_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build engine runtime");
    let local = tokio::task::LocalSet::new();

    local.block_on(&rt, async move {
        let mut current: Option<crate::Page> = None;
        let mut busy = false;

        // Commands are processed strictly one at a time. While the page is
        // busy we poll the channel between pump slices; once idle we block on
        // it (with a timeout) — nothing is pending then, so blocking the
        // thread stalls no engine task.
        loop {
            let cmd = match current.as_mut() {
                Some(page) if busy => match rx.try_recv() {
                    Ok(cmd) => cmd,
                    Err(TryRecvError::Empty) => {
                        busy = page.pump(PUMP_SLICE).await;
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => break,
                },
                _ => match rx.recv_timeout(IDLE_WAIT) {
                    Ok(cmd) => cmd,
                    Err(RecvTimeoutError::Timeout) => {
                        if let Some(page) = current.as_mut() {
                            busy = page.pump(PUMP_SLICE).await;
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                },
            };
            // Any command may schedule page work.
            busy = true;
            match cmd {
                Cmd::Shutdown => break,
                Cmd::Navigate {
                    url,
                    profile,
                    max_iter,
                    init_scripts,
                    reply,
                } => {
                    let res = match crate::Page::navigate_with_scripts(&url, *profile, max_iter, init_scripts).await {
                        Ok(mut page) => {
                            let verdict = page.challenge_verdict();
                            let snap = PageSnapshot {
                                url: page.url().to_string(),
                                title: page.title(),
                                html: page.content(),
                                text: page.text_content(),
                                verdict: verdict.as_str().to_string(),
                                is_challenge: verdict.is_challenge(),
                            };
                            current = Some(page);
                            Ok(snap)
                        }
                        Err(e) => Err(HostError::Engine(e.to_string())),
                    };
                    let _ = reply.send(res);
                }
                Cmd::ConsoleMessages { frame, reply } => {
                    let res = match current.as_mut() {
                        Some(p) => p
                            .console_messages(frame)
                            .map(|msgs| msgs.into_iter().map(|(l, t)| (l.to_string(), t)).collect())
                            .ok_or_else(|| HostError::Engine(format!("no frame {}", frame.unwrap_or(0)))),
                        None => Err(HostError::NoPage),
                    };
                    let _ = reply.send(res);
                }
                Cmd::Evaluate { js, reply } => {
                    let res = match current.as_mut() {
                        Some(p) => p
                            .evaluate(&js)
                            .map_err(|e| HostError::Engine(e.to_string())),
                        None => Err(HostError::NoPage),
                    };
                    let _ = reply.send(res);
                }
                Cmd::EvaluateAsync {
                    js,
                    timeout_ms,
                    reply,
                } => {
                    let res = match current.as_mut() {
                        Some(p) => p
                            .evaluate_await(&js, std::time::Duration::from_millis(timeout_ms))
                            .await
                            .map_err(|e| HostError::Engine(e.to_string())),
                        None => Err(HostError::NoPage),
                    };
                    let _ = reply.send(res);
                }
                Cmd::QueryText { selector, reply } => {
                    let res = match current.as_mut() {
                        Some(p) => Ok(p.text_of(&selector)),
                        None => Err(HostError::NoPage),
                    };
                    let _ = reply.send(res);
                }
                Cmd::FrameCount { reply } => {
                    let res = match current.as_ref() {
                        Some(p) => Ok(p.frame_count()),
                        None => Err(HostError::NoPage),
                    };
                    let _ = reply.send(res);
                }
                Cmd::EvaluateFrame { index, js, reply } => {
                    let res = match current.as_mut() {
                        Some(p) => p
                            .evaluate_in_frame(index, &js)
                            .map_err(|e| HostError::Engine(e.to_string())),
                        None => Err(HostError::NoPage),
                    };
                    let _ = reply.send(res);
                }
            }
        }
    });
}
