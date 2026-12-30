//! E2E harness: in-process dashboard server + headless Chrome client with
//! an authenticated mod session. Reuses `tests/helpers` for state/auth.

#![allow(dead_code, reason = "not every e2e test uses every harness helper")]

use std::io::{Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use serde_json::json;
use thirtyfour::common::capabilities::chromium::ChromiumLikeCapabilities as _;
use thirtyfour::common::capabilities::desiredcapabilities::{
    CapabilitiesHelper as _, DesiredCapabilities,
};
use thirtyfour::common::command::FormatRequestData;
use thirtyfour::common::log::LoggingPrefsLogLevel;
use thirtyfour::common::requestdata::RequestData;
use thirtyfour::common::types::SessionId;
use thirtyfour::components::SelectElement;
use thirtyfour::extensions::query::ElementQueryable as _;
use thirtyfour::{By, WebDriver, WebElement};
use tokio::task::JoinHandle;
use twitch_1337_core::lifecycle::Lifecycle;
use twitch_1337_web::{WebState, bind, build_router, serve_app};

#[path = "../helpers/mod.rs"]
pub mod helpers;

/// Default WebDriver endpoint; override with `WEBDRIVER_URL`.
fn webdriver_url() -> String {
    std::env::var("WEBDRIVER_URL").unwrap_or_else(|_| "http://localhost:9515".to_owned())
}

/// Bounded wait defaults for element queries.
const WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const WAIT_POLL: Duration = Duration::from_millis(100);

/// WebDriver "Get Computed Role" / "Get Computed Label" for one element.
/// thirtyfour has no wrapper for these endpoints.
#[derive(Debug)]
struct ComputedA11y {
    element: String,
    endpoint: &'static str,
}

impl FormatRequestData for ComputedA11y {
    fn format_request(&self, session_id: &SessionId) -> RequestData {
        RequestData::new(
            axum::http::Method::GET,
            format!(
                "/session/{session_id}/element/{}/{}",
                self.element, self.endpoint
            ),
        )
    }
}

/// Installed into every new document before any page script runs, so it
/// sees CSP violations and errors raised while the page loads.
const PROBLEM_PROBE: &str = r"(() => {
  const problems = [];
  Object.defineProperty(window, '__e2eProblems', { value: problems });
  document.addEventListener('securitypolicyviolation', (e) => {
    problems.push(`csp ${e.effectiveDirective}: ${e.blockedURI || 'inline'} at ${e.sourceFile}:${e.lineNumber}`);
  }, true);
  window.addEventListener('error', (e) => {
    const what = e.message || e.target?.src || e.target?.href || e.type;
    problems.push(`error: ${what}`);
  }, true);
  window.addEventListener('unhandledrejection', (e) => problems.push(`unhandledrejection: ${e.reason}`));
  const consoleError = console.error.bind(console);
  console.error = (...args) => {
    problems.push(`console.error: ${args.join(' ')}`);
    consoleError(...args);
  };
})();";

/// Selects which session role the harness injects.
enum SessionKind {
    /// Authenticated mod (no owner configured). Default for `start()`.
    Mod,
    /// Authenticated owner (user marked as the configured owner).
    /// Required for owner-gated pages like /settings.
    Owner,
}

/// A running dashboard + browser session, authenticated as a mod.
/// Holds tempdirs alive for the server's lifetime and tears everything
/// down on `close()`. A test that panics before `close()` still ends its
/// browser session, from `Drop`.
pub struct E2eSession {
    client: WebDriver,
    /// `{webdriver}/session/{id}` until `close()` ends the session.
    session_url: Option<String>,
    base_url: String,
    lifecycle: Lifecycle,
    server: JoinHandle<()>,
    // Kept alive so the server's data dirs are not removed mid-test.
    _dirs: (tempfile::TempDir, tempfile::TempDir, tempfile::TempDir),
    /// The server's tracing ring, so tests can feed the `/logs` page.
    pub log_ring: std::sync::Arc<twitch_1337_core::util::log_ring::LogRing>,
    /// The served state; its handles are shared, so tests can inspect or
    /// change what the server sees after start.
    pub state: WebState,
}

impl E2eSession {
    /// Build state + router, serve on an ephemeral port, connect a headless
    /// Chrome, and inject signed session cookies for a mod user.
    pub async fn start() -> Self {
        Self::start_inner(SessionKind::Mod, async |_| {}).await
    }

    /// Like [`start`] but configures an owner session.
    /// Required for owner-gated pages like `/settings`.
    pub async fn start_as_owner() -> Self {
        Self::start_inner(SessionKind::Owner, async |_| {}).await
    }

    /// Like [`start_as_owner`], with `seed` run on the state before the
    /// router is built: the place for fields the router copies (e.g.
    /// `emote_tracker`, `tracker_tx`) and for `crate::fixtures` data.
    pub async fn start_as_owner_with(seed: impl AsyncFnOnce(&mut WebState)) -> Self {
        Self::start_inner(SessionKind::Owner, seed).await
    }

    async fn start_inner(kind: SessionKind, seed: impl AsyncFnOnce(&mut WebState)) -> Self {
        helpers::install_crypto();
        let user_id = "9001";
        let helix = helpers::admin_helix(user_id);
        let (mut state, d1, d2, d3) = helpers::build_state_with_all_dirs(helix).await;
        seed(&mut state).await;
        let (signed_sid, signed_csrf, _bare) = match kind {
            SessionKind::Mod => helpers::insert_session(&state, user_id, "admin"),
            SessionKind::Owner => {
                helpers::set_owner(&state, Some(user_id));
                helpers::insert_session_as(
                    &state,
                    user_id,
                    "owner",
                    twitch_1337_web::auth::Role::Owner,
                )
            }
        };

        // Serve on an ephemeral loopback port.
        let listener = bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .await
            .expect("bind ephemeral");
        let port = listener.local_addr().expect("local_addr").port();
        // Use "localhost" (not "127.0.0.1") so WebDriver's AddCookie command
        // accepts the domain: Chrome rejects IP-address domains with
        // "invalid argument: invalid 'domain'".
        let base_url = format!("http://localhost:{port}");
        let log_ring = state.log_ring.clone();
        let app = build_router(state.clone());
        let lifecycle = Lifecycle::new();
        let server = tokio::spawn({
            let lifecycle = lifecycle.clone();
            async move {
                serve_app(listener, app, lifecycle)
                    .await
                    .expect("E2E web server failed");
            }
        });

        // Headless Chrome capabilities; auto-accept confirm() dialogs so
        // htmx hx-confirm and the JS delete-confirm proceed. The browser log
        // feeds `problems()`.
        let mut caps = DesiredCapabilities::chrome();
        for arg in [
            "--headless=new",
            "--no-sandbox",
            "--disable-gpu",
            "--window-size=1400,900",
        ] {
            caps.add_arg(arg).expect("chrome arg");
        }
        caps.set_browser_log_level(LoggingPrefsLogLevel::All)
            .expect("logging prefs");
        // W3C key; thirtyfour's `set_unexpected_alert_behaviour` writes the
        // legacy `unexpectedAlertBehaviour`, which chromedriver ignores.
        caps.set("unhandledPromptBehavior", "accept")
            .expect("prompt behavior");
        // Pin the Chrome binary when given (CI sets this to the
        // setup-chrome-installed browser). Without it, chromedriver launches
        // whatever chrome it finds by default — on GitHub runners that's a
        // preinstalled Chrome whose version may not match the installed
        // chromedriver, yielding "session not created: only supports Chrome N".
        if let Ok(bin) = std::env::var("E2E_CHROME_BINARY")
            && !bin.is_empty()
        {
            caps.set_binary(&bin).expect("chrome binary");
        }

        let client = WebDriver::new(webdriver_url(), caps)
            .await
            .unwrap_or_else(|e| panic!("connect chromedriver at {}: {e}", webdriver_url()));
        client
            .cdp()
            .send_raw(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": PROBLEM_PROBE }),
            )
            .await
            .expect("install problem probe");

        // Cookies require being on the origin first. Navigate to the public
        // login page so the browser is on the right origin before we inject
        // cookies. It renders without a session and links its favicon, so
        // Chrome doesn't log a 404 for `/favicon.ico` into `problems()`.
        client
            .goto(&format!("{base_url}/login"))
            .await
            .expect("goto origin");
        // Use JavaScript to set the cookies — WebDriver's AddCookie command
        // rejects loopback origins with "invalid 'domain'" on Chrome 148.
        set_cookie_js(&client, "tw1337_sid", &signed_sid).await;
        set_cookie_js(&client, "tw1337_csrf", &signed_csrf).await;
        let session_url = format!(
            "{}/session/{}",
            webdriver_url().trim_end_matches('/'),
            client.session_id()
        );

        Self {
            client,
            session_url: Some(session_url),
            base_url,
            lifecycle,
            server,
            _dirs: (d1, d2, d3),
            log_ring,
            state,
        }
    }

    /// Navigate to a same-origin path (leading slash).
    pub async fn goto(&self, path: &str) {
        let url = format!("{}{}", self.base_url, path);
        self.client.goto(&url).await.expect("goto");
    }

    /// Emulate `prefers-reduced-motion: reduce` for the rest of the session.
    pub async fn prefer_reduced_motion(&self) {
        self.client
            .cdp()
            .send_raw(
                "Emulation.setEmulatedMedia",
                json!({ "features": [{ "name": "prefers-reduced-motion", "value": "reduce" }] }),
            )
            .await
            .expect("emulate reduced motion");
    }

    /// Resize the browser window (headless Chrome: the viewport).
    pub async fn set_window_size(&self, width: u32, height: u32) {
        self.client
            .set_window_rect(0, 0, width, height)
            .await
            .expect("set_window_size");
    }

    /// Current browser URL as a string.
    pub async fn current_url(&self) -> String {
        self.client
            .current_url()
            .await
            .expect("current_url")
            .to_string()
    }

    /// Full page HTML source.
    pub async fn source(&self) -> String {
        self.client.source().await.expect("source")
    }

    /// Wait until a CSS selector matches, returning the element.
    pub async fn wait_for(&self, css: &str) -> WebElement {
        self.client
            .query(By::Css(css))
            .wait(WAIT_TIMEOUT, WAIT_POLL)
            .first()
            .await
            .unwrap_or_else(|e| panic!("wait_for {css}: {e}"))
    }

    /// Wait until a CSS selector no longer matches any element.
    pub async fn wait_gone(&self, css: &str) {
        self.client
            .query(By::Css(css))
            .wait(WAIT_TIMEOUT, WAIT_POLL)
            .wait_until_gone()
            .await
            .unwrap_or_else(|e| panic!("wait_gone {css}: {e}"));
    }

    /// Find one element now (no wait).
    pub async fn find(&self, css: &str) -> WebElement {
        self.client
            .find(By::Css(css))
            .await
            .unwrap_or_else(|e| panic!("find {css}: {e}"))
    }

    /// Find all elements matching a selector now (no wait).
    pub async fn find_all(&self, css: &str) -> Vec<WebElement> {
        self.client.find_all(By::Css(css)).await.unwrap_or_default()
    }

    /// Type text into an input, clearing it first.
    pub async fn fill(&self, css: &str, text: &str) {
        let el = self.find(css).await;
        el.clear().await.expect("clear");
        el.send_keys(text).await.expect("send_keys");
    }

    /// Click the element matching a selector.
    pub async fn click(&self, css: &str) {
        self.find(css).await.click().await.expect("click");
    }

    /// Press the mouse on the element and keep holding it; see [`release`](Self::release).
    pub async fn press(&self, css: &str) {
        let el = self.find(css).await;
        let chain = self.client.action_chain();
        chain
            .move_to_element_center(&el)
            .click_and_hold()
            .perform()
            .await
            .expect("press");
    }

    /// Release the mouse where it is.
    pub async fn release(&self) {
        let chain = self.client.action_chain();
        chain.release().perform().await.expect("release");
    }

    /// Hold a key on the focused element until [`key_up`](Self::key_up).
    pub async fn key_down(&self, key: char) {
        let chain = self.client.action_chain();
        chain.key_down(key).perform().await.expect("key_down");
    }

    pub async fn key_up(&self, key: char) {
        let chain = self.client.action_chain();
        chain.key_up(key).perform().await.expect("key_up");
    }

    /// Pick the `<option>` with `value` in the `<select>` matching `css`.
    pub async fn select_by_value(&self, css: &str, value: &str) {
        SelectElement::new(&self.find(css).await)
            .await
            .unwrap_or_else(|e| panic!("select {css}: {e}"))
            .select_by_value(value)
            .await
            .unwrap_or_else(|e| panic!("select {css} = {value}: {e}"));
    }

    /// Wait for an input to appear, then fill it (clearing first). Reuses the
    /// waited element — no second `find` round-trip.
    pub async fn wait_and_fill(&self, css: &str, text: &str) {
        let el = self.wait_for(css).await;
        el.clear().await.expect("clear");
        el.send_keys(text).await.expect("send_keys");
    }

    /// Wait for an element to appear, then click it (reusing the waited element).
    pub async fn wait_and_click(&self, css: &str) {
        self.wait_for(css).await.click().await.expect("click");
    }

    /// Wait for an element, then return its trimmed visible text.
    pub async fn wait_text(&self, css: &str) -> String {
        self.wait_for(css)
            .await
            .text()
            .await
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    /// Run a JavaScript snippet in the page.
    pub async fn exec(&self, script: &str) {
        self.client
            .execute(script, vec![])
            .await
            .unwrap_or_else(|e| panic!("exec {script}: {e}"));
    }

    /// Run a synchronous script in the page and return its result.
    pub async fn eval(&self, js: &str) -> serde_json::Value {
        self.client
            .execute(js, vec![])
            .await
            .unwrap_or_else(|e| panic!("eval {js}: {e}"))
            .json()
            .clone()
    }

    /// The browser's computed ARIA role and accessible name for `el`.
    pub async fn accessibility(&self, el: &WebElement) -> (String, String) {
        let mut out = [String::new(), String::new()];
        for (slot, endpoint) in out.iter_mut().zip(["computedrole", "computedlabel"]) {
            let cmd = ComputedA11y {
                element: el.element_id().to_string(),
                endpoint,
            };
            let value = self
                .client
                .handle()
                .cmd(cmd)
                .await
                .and_then(thirtyfour::session::http::CmdResponse::value_json)
                .unwrap_or_else(|e| panic!("{endpoint}: {e}"));
            *slot = value.as_str().unwrap_or_default().to_owned();
        }
        let [role, name] = out;
        (role, name)
    }

    /// Wait until `js` (a script that `return`s a value) yields `true`.
    /// Script errors count as "not yet": polling across a navigation can hit
    /// a destroyed execution context.
    pub async fn wait_js(&self, js: &str) {
        let deadline = tokio::time::Instant::now() + WAIT_TIMEOUT;
        loop {
            if let Ok(ret) = self.client.execute(js, vec![]).await
                && *ret.json() == serde_json::Value::Bool(true)
            {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("wait_js {js}: not true after {WAIT_TIMEOUT:?}");
            }
            tokio::time::sleep(WAIT_POLL).await;
        }
    }

    /// CSP violations and errors on the current page, plus every `SEVERE`
    /// browser console entry logged since the previous call (any page).
    /// Emote images that fail to load do not count.
    pub async fn problems(&self) -> Vec<String> {
        let page = self.eval("return window.__e2eProblems ?? ['problem probe missing'];");
        let mut out: Vec<String> = serde_json::from_value(page.await).expect("probe list");
        let log = self.client.browser_log().await.expect("browser log");
        for entry in log {
            if entry.level == "SEVERE" {
                out.push(format!("console: {}", entry.message));
            }
        }
        // Emote images come from outside, and the fixtures hold one that is missing.
        // The probe still reports a CSP block.
        out.retain(|p| p.starts_with("csp ") || !p.contains("https://cdn.7tv.app/"));
        out
    }

    /// Close the browser and stop the server.
    pub async fn close(mut self) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "teardown: a browser session that already ended is fine"
        )]
        let _ = self.client.clone().quit().await;
        self.session_url = None;
        self.lifecycle.request_graceful_stop();
        (&mut self.server)
            .await
            .expect("E2E web server task panicked during shutdown");
    }
}

impl Drop for E2eSession {
    /// `close()` never ran, so the test panicked. A dropped session is ended
    /// from a task on the test runtime, which unwinding tears down
    /// before it sends, leaving Chrome running; send the WebDriver `DELETE`
    /// here, blocking.
    fn drop(&mut self) {
        if let Some(url) = self.session_url.take() {
            delete_session_blocking(&url);
        }
    }
}

/// `DELETE {session_url}` over plain HTTP/1.1; chromedriver answers once
/// Chrome has quit. Best effort: a driver that is already gone is fine.
fn delete_session_blocking(session_url: &str) {
    let Some((host, path)) = session_url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return;
    };
    let Ok(mut stream) = TcpStream::connect(host) else {
        return;
    };
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let request = format!(
        "DELETE /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    );
    // The first response byte means Chrome is gone; chromedriver ignores
    // `Connection: close`, so reading to the end would wait out the timeout.
    if stream.write_all(request.as_bytes()).is_ok() {
        stream.read_exact(&mut [0; 1]).ok();
    }
}

/// Set a session cookie via `document.cookie`. Bypasses WebDriver's
/// `AddCookie` command which Chrome rejects for loopback origins.
async fn set_cookie_js(client: &WebDriver, name: &str, value: &str) {
    // Percent-encode so `=`/`;`/space in the signed cookie string don't corrupt
    // the cookie; the server's `parse_encoded` percent-decodes it back.
    let encoded_value = urlencoding::encode(value);
    let script = format!("document.cookie = \"{name}={encoded_value}; path=/\";");
    client
        .execute(&script, vec![])
        .await
        .unwrap_or_else(|e| panic!("set_cookie_js {name}: {e}"));
}
