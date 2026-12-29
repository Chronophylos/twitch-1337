use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use eyre::{Result, WrapErr as _};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header;
use scraper::{ElementRef, Html};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::json;
use url::Host;

use crate::ai::content::detect::{Bucket, detect};
use crate::settings::ai::AiMedia;
use crate::util::html::{HtmlError, read_html};
use crate::util::net::{is_blocked_host_literal, is_non_public_ip};
use crate::util::truncate_response;
use twitch_1337_outbound::{BodyError, SendTraced as _, read_capped};

static SSRF_BYPASS: AtomicBool = AtomicBool::new(false);

fn ssrf_active() -> bool {
    !SSRF_BYPASS.load(Ordering::Relaxed)
}

/// The SSRF guard refused a target. Travels through reqwest's source chain
/// from the resolver and the redirect policy, so it is found by type, not by
/// message text. The target (often a resolved internal IP) is for logs only.
#[derive(Debug, thiserror::Error)]
#[error("blocked target host {target}")]
struct BlockedTarget {
    target: String,
}

/// Why a URL fetch failed. `Display` is for logs; the model sees only the
/// code its Surface maps each variant to.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("invalid URL")]
    InvalidUrl(#[source] url::ParseError),
    #[error("unsupported URL scheme {0:?}")]
    UnsupportedScheme(String),
    #[error("blocked target host {target}")]
    Blocked { target: String },
    #[error("response too large")]
    TooLarge,
    #[error("unsupported content type {0:?}")]
    UnsupportedContentType(String),
    #[error("no readable content extracted")]
    NoReadableContent,
    #[error("page could not be parsed")]
    Html(#[from] HtmlError),
    #[error("fetch timed out")]
    Timeout(#[source] reqwest::Error),
    #[error("URL returned status {status}")]
    Status {
        status: reqwest::StatusCode,
        #[source]
        source: reqwest::Error,
    },
    #[error("fetch failed")]
    Upstream(#[source] reqwest::Error),
}

impl From<reqwest::Error> for FetchError {
    fn from(error: reqwest::Error) -> Self {
        let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
        while let Some(err) = cause {
            if let Some(blocked) = err.downcast_ref::<BlockedTarget>() {
                return Self::Blocked {
                    target: blocked.target.clone(),
                };
            }
            cause = err.source();
        }
        if error.is_timeout() {
            Self::Timeout(error)
        } else if let Some(status) = error.status() {
            Self::Status {
                status,
                source: error,
            }
        } else {
            Self::Upstream(error)
        }
    }
}

impl From<BodyError> for FetchError {
    fn from(error: BodyError) -> Self {
        match error {
            BodyError::TooLarge { .. } => Self::TooLarge,
            BodyError::Read(error) => Self::from(error),
        }
    }
}

/// Why a web search query failed.
#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("web search request timed out")]
    Timeout(#[source] reqwest::Error),
    #[error("web search request failed")]
    Upstream(#[source] reqwest::Error),
    #[error("web search response could not be read")]
    Body(#[source] BodyError),
    #[error("web search response is not the expected JSON")]
    Decode(#[from] serde_json::Error),
}

async fn search_json<T: serde::de::DeserializeOwned>(
    response: twitch_1337_outbound::TracedResponse,
) -> Result<T, SearchError> {
    let body = response.bytes().await.map_err(|error| match error {
        BodyError::Read(error) => error.into(),
        error @ BodyError::TooLarge { .. } => SearchError::Body(error),
    })?;
    Ok(serde_json::from_slice(&body)?)
}

impl From<reqwest::Error> for SearchError {
    fn from(error: reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::Timeout(error)
        } else {
            Self::Upstream(error)
        }
    }
}

/// Expected upstream flake (ADR-0012: logged at `warn`): timeout, 5xx, 429.
pub(crate) fn is_flake(error: &reqwest::Error) -> bool {
    error.is_timeout()
        || error
            .status()
            .is_some_and(|s| s.is_server_error() || s == reqwest::StatusCode::TOO_MANY_REQUESTS)
}

#[derive(Default, Clone)]
struct TrustedHost {
    name: Option<String>,
    ip: Option<IpAddr>,
}

impl TrustedHost {
    fn from_url(url: &reqwest::Url) -> Self {
        match url.host() {
            None => Self::default(),
            Some(Host::Domain(name)) => Self {
                name: Some(name.to_ascii_lowercase()),
                ip: None,
            },
            Some(Host::Ipv4(v4)) => Self {
                name: None,
                ip: Some(v4.into()),
            },
            Some(Host::Ipv6(v6)) => Self {
                name: None,
                ip: Some(v6.into()),
            },
        }
    }

    fn matches_name(&self, host: &str) -> bool {
        self.name
            .as_deref()
            .is_some_and(|n| host.eq_ignore_ascii_case(n))
    }

    fn matches_ip(&self, ip: IpAddr) -> bool {
        self.ip.is_some_and(|t| t == ip)
    }
}

struct SsrfSafeResolver {
    trusted: Arc<TrustedHost>,
}

impl Resolve for SsrfSafeResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let trusted = Arc::clone(&self.trusted);
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
                .collect();
            let host_trusted = trusted.matches_name(&host);
            if ssrf_active()
                && !host_trusted
                && let Some(a) = addrs
                    .iter()
                    .find(|a| is_non_public_ip(a.ip()) && !trusted.matches_ip(a.ip()))
            {
                return Err(Box::new(BlockedTarget {
                    target: a.ip().to_string(),
                })
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn ssrf_safe_redirect_policy(trusted: Arc<TrustedHost>) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if ssrf_active() && !redirect_target_trusted(attempt.url(), &trusted) {
            let target = attempt.url().host_str().unwrap_or_default().to_string();
            attempt.error(BlockedTarget { target })
        } else if attempt.previous().len() >= 10 {
            attempt.stop()
        } else {
            attempt.follow()
        }
    })
}

fn redirect_target_trusted(url: &reqwest::Url, trusted: &TrustedHost) -> bool {
    if !is_blocked_host_literal(url) {
        return true;
    }
    match url.host() {
        None => false,
        Some(Host::Domain(name)) => trusted.matches_name(name),
        Some(Host::Ipv4(v4)) => trusted.matches_ip(v4.into()),
        Some(Host::Ipv6(v6)) => trusted.matches_ip(v6.into()),
    }
}

fn build_ssrf_safe_client(trusted: TrustedHost) -> Result<reqwest::Client> {
    ssrf_safe_builder(trusted)
        .build()
        .wrap_err("Failed to build web-search HTTP client")
}

fn ssrf_safe_builder(trusted: TrustedHost) -> reqwest::ClientBuilder {
    let trusted = Arc::new(trusted);
    ssrf_resolving_builder(Arc::clone(&trusted)).redirect(ssrf_safe_redirect_policy(trusted))
}

fn ssrf_resolving_builder(trusted: Arc<TrustedHost>) -> reqwest::ClientBuilder {
    twitch_1337_outbound::client()
        // An env proxy (HTTP_PROXY etc.) would resolve target hosts itself
        // and bypass SsrfSafeResolver.
        .no_proxy()
        .dns_resolver(Arc::new(SsrfSafeResolver { trusted }))
}

/// Enable the SSRF bypass for integration tests pointing at loopback
/// (e.g. wiremock). Always `false` in production.
#[doc(hidden)]
pub fn ssrf_bypass_for_tests(enabled: bool) {
    SSRF_BYPASS.store(enabled, Ordering::Relaxed);
}

/// HTTP client for one-off public fetches (spoiler check). Same SSRF guard
/// as `read_url`, no trusted host.
pub fn fetch_client() -> Result<reqwest::Client> {
    build_ssrf_safe_client(TrustedHost::default())
}

/// HTTP client for a service whose address comes from settings and must be
/// public. A name that resolves to an internal address is refused, and so are
/// redirects. IP literals skip the resolver, so settings validation must
/// refuse those with [`is_blocked_host_literal`].
pub fn public_service_client() -> Result<reqwest::Client> {
    ssrf_resolving_builder(Arc::default())
        .build()
        .wrap_err("Failed to build public-service HTTP client")
}

/// Body bytes of a capped GET, untouched, plus the post-redirect URL.
#[derive(Debug, Clone)]
pub struct RawFetch {
    pub final_url: reqwest::Url,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Reject non-HTTP schemes and blocked host literals before any request.
/// hyper skips the custom resolver for IP literals, so this is their guard.
fn check_target(url: &reqwest::Url) -> Result<(), FetchError> {
    match url.scheme() {
        "http" | "https" => {}
        other => return Err(FetchError::UnsupportedScheme(other.to_string())),
    }
    if ssrf_active() && is_blocked_host_literal(url) {
        return Err(FetchError::Blocked {
            target: url.host_str().unwrap_or_default().to_string(),
        });
    }
    Ok(())
}

pub async fn fetch_raw(
    http: &reqwest::Client,
    url: reqwest::Url,
    max_bytes: u64,
    timeout: Duration,
) -> Result<RawFetch, FetchError> {
    check_target(&url)?;

    let response = http
        .get(url)
        .timeout(timeout)
        .send_traced_dynamic()
        .await?
        .error_for_status()?;

    let final_url = response.url().clone();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = read_capped(response, max_bytes).await?;

    Ok(RawFetch {
        final_url,
        content_type,
        bytes,
    })
}

const SEARX_RESPONSE_LIMIT: usize = 10;
pub const PARALLEL_SEARCH_URL: &str = "https://api.parallel.ai/v1/search";

#[derive(Debug, Clone)]
pub enum Payload {
    Text(String),
    Bytes(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct FetchedContent {
    pub bucket: Bucket,
    pub content_type: String,
    pub payload: Payload,
}

fn overall_cap(caps: &AiMedia) -> u64 {
    [
        caps.max_image_size,
        caps.max_pdf_size,
        caps.max_audio_size,
        caps.max_video_size,
        caps.max_text_size,
    ]
    .iter()
    .map(bytesize::ByteSize::as_u64)
    .fold(0, u64::max)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub published_at: Option<String>,
    pub source: Option<String>,
}

/// Searches SearXNG at `base_url`, or the Parallel Search API when
/// `parallel_key` is set (`[parallel]` in config.toml).
#[derive(Debug, Clone)]
pub struct SearchClient {
    search_http: reqwest::Client,
    fetch_http: reqwest::Client,
    base_url: String,
    parallel_key: Option<SecretString>,
    timeout: Duration,
}

impl SearchClient {
    pub fn new(base_url: &str, timeout: Duration) -> Result<Self> {
        let parsed = reqwest::Url::parse(base_url).wrap_err("Invalid SearXNG base_url")?;
        let trusted = TrustedHost::from_url(&parsed);
        let search_http = build_ssrf_safe_client(trusted)?;
        let fetch_http = build_ssrf_safe_client(TrustedHost::default())?;
        Ok(Self {
            search_http,
            fetch_http,
            base_url: base_url.to_string(),
            parallel_key: None,
            timeout,
        })
    }

    /// The key rides in the custom `x-api-key` header, which reqwest does not
    /// strip on a cross-host redirect. Parallel answers directly, so redirects
    /// are refused.
    pub fn parallel(api_key: SecretString, timeout: Duration) -> Result<Self> {
        let search_http = ssrf_safe_builder(TrustedHost::default())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .wrap_err("Failed to build Parallel search HTTP client")?;
        Ok(Self {
            search_http,
            parallel_key: Some(api_key),
            ..Self::new(PARALLEL_SEARCH_URL, timeout)?
        })
    }

    pub fn new_with_client(base_url: String, timeout: Duration, http: reqwest::Client) -> Self {
        Self {
            search_http: http.clone(),
            fetch_http: http,
            base_url,
            parallel_key: None,
            timeout,
        }
    }

    /// SearXNG only runs `query`; `extra_queries` and `objective` reach Parallel alone.
    pub async fn web_search(
        &self,
        query: &str,
        extra_queries: &[String],
        objective: Option<&str>,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, SearchError> {
        let effective_max = max_results.min(SEARX_RESPONSE_LIMIT);
        if let Some(key) = &self.parallel_key {
            let queries: Vec<&str> = std::iter::once(query)
                .chain(extra_queries.iter().map(String::as_str))
                .collect();
            return self
                .parallel_search(key, &queries, objective, effective_max)
                .await;
        }

        let response = self
            .search_http
            .get(&self.base_url)
            .query(&[("q", query), ("format", "json")])
            .timeout(self.timeout)
            .send_traced()
            .await?
            .error_for_status()?;
        let response: SearxSearchResponse = search_json(response).await?;

        let results = response
            .results
            .into_iter()
            .take(effective_max)
            .map(|r| SearchResult {
                title: truncate_response(&r.title, 200),
                url: r.url,
                snippet: truncate_response(&r.content.unwrap_or_default(), 500),
                published_at: r.published_date,
                source: r.engine,
            })
            .collect();

        Ok(results)
    }

    async fn parallel_search(
        &self,
        key: &SecretString,
        queries: &[&str],
        objective: Option<&str>,
        max_results: usize,
    ) -> Result<Vec<SearchResult>, SearchError> {
        // `fast` (~1s) suits a chat reply.
        let response = self
            .search_http
            .post(&self.base_url)
            .header("x-api-key", key.expose_secret())
            .json(&json!({
                "objective": objective,
                "search_queries": queries,
                "mode": "fast",
                "advanced_settings": { "max_results": max_results },
            }))
            .timeout(self.timeout)
            .send_traced()
            .await?
            .error_for_status()?;
        let response: ParallelSearchResponse = search_json(response).await?;

        Ok(response
            .results
            .into_iter()
            .take(max_results)
            .map(|r| SearchResult {
                title: truncate_response(&r.title.unwrap_or_default(), 200),
                url: r.url,
                snippet: truncate_response(&r.excerpts.join(" … "), 500),
                published_at: r.publish_date,
                source: None,
            })
            .collect())
    }

    pub async fn fetch_for_read(
        &self,
        raw_url: &str,
        caps: &AiMedia,
    ) -> Result<FetchedContent, FetchError> {
        let url = reqwest::Url::parse(raw_url).map_err(FetchError::InvalidUrl)?;
        check_target(&url)?;

        let response = self
            .fetch_http
            .get(url)
            .timeout(self.timeout)
            .send_traced_dynamic()
            .await?
            .error_for_status()?;

        let header_ct = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let buf = read_capped(response, overall_cap(caps)).await?;

        let head = &buf[..buf.len().min(16)];
        let Some(bucket) = detect(&header_ct, head) else {
            return Err(FetchError::UnsupportedContentType(header_ct));
        };

        let bucket_cap = bucket.cap(caps).as_u64();
        if buf.len() as u64 > bucket_cap {
            return Err(FetchError::TooLarge);
        }

        let content_type = if header_ct.is_empty() {
            infer::get(head)
                .map(|k| k.mime_type().to_string())
                .unwrap_or_else(|| "application/octet-stream".to_string())
        } else {
            header_ct
        };

        let payload = if bucket == Bucket::Text {
            let media_type = content_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let body = String::from_utf8_lossy_owned(buf);
            let text = if matches!(
                media_type.as_str(),
                "text/html" | "application/xhtml+xml" | "application/xml" | "text/xml"
            ) {
                read_html(body, readable_text).await?
            } else {
                collapse_ws(&body)
            };
            if text.is_empty() {
                return Err(FetchError::NoReadableContent);
            }
            Payload::Text(text)
        } else {
            Payload::Bytes(buf)
        };

        Ok(FetchedContent {
            bucket,
            content_type,
            payload,
        })
    }
}

#[derive(Debug, Deserialize)]
struct SearxSearchResponse {
    #[serde(default)]
    results: Vec<SearxResult>,
}

#[derive(Debug, Deserialize)]
struct SearxResult {
    #[serde(default)]
    title: String,
    url: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default, rename = "publishedDate")]
    published_date: Option<String>,
    #[serde(default)]
    engine: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ParallelSearchResponse {
    #[serde(default)]
    results: Vec<ParallelResult>,
}

#[derive(Debug, Deserialize)]
struct ParallelResult {
    url: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    publish_date: Option<String>,
    #[serde(default)]
    excerpts: Vec<String>,
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Text of each outermost block element, in document order. Blocks nested in
/// another block are part of its text, never collected again: a page of
/// nested containers would otherwise multiply its text in memory.
/// `article_only` limits this to blocks inside an `article` or `main`.
fn block_texts(doc: &Html, article_only: bool) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut stack = vec![(doc.root_element(), !article_only)];
    while let Some((el, in_scope)) = stack.pop() {
        let name = el.value().name();
        let in_scope = in_scope || matches!(name, "article" | "main");
        if in_scope && matches!(name, "p" | "h1" | "h2" | "h3" | "li" | "blockquote") {
            let text = collapse_ws(&el.text().collect::<Vec<_>>().join(" "));
            if !text.is_empty() {
                chunks.push(text);
            }
            continue;
        }
        stack.extend(
            el.children()
                .rev()
                .filter_map(ElementRef::wrap)
                .map(|child| (child, in_scope)),
        );
    }
    chunks
}

pub(crate) fn readable_text(doc: &Html) -> String {
    let mut chunks = block_texts(doc, true);
    if chunks.is_empty() {
        chunks = block_texts(doc, false);
    }

    if chunks.is_empty() {
        // Skip script/style/noscript so a JS shell reads as empty instead of
        // handing minified code (or "enable JavaScript") on as page text.
        let mut text: Vec<&str> = Vec::new();
        let mut stack = vec![*doc.root_element()];
        while let Some(node) = stack.pop() {
            if let Some(t) = node.value().as_text() {
                text.push(t);
            } else if !node
                .value()
                .as_element()
                .is_some_and(|e| matches!(e.name(), "script" | "style" | "noscript"))
            {
                stack.extend(node.children().rev());
            }
        }
        return collapse_ws(&text.join(" "));
    }

    chunks.join("\n")
}

#[cfg(test)]
mod tests {

    use std::time::Duration;

    use wiremock::matchers::{method as wm_method, path as wm_path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::ai::content::detect::Bucket;
    use crate::commands::execution::CommandTaskGroup;

    fn extract_readable_text(html: &str) -> String {
        readable_text(&Html::parse_document(html))
    }

    #[test]
    fn readable_text_fallback_skips_script_style_noscript() {
        let html = "<html><head><script>var x = 1;</script><style>p{color:red}</style></head>\
<body><div>hello world</div><noscript>Please enable JavaScript</noscript>\
<script>window.__STATE__={}</script></body></html>";
        assert_eq!(extract_readable_text(html), "hello world");

        let shell = "<html><head><script>boot()</script></head><body><div id=\"app\"></div>\
<script src=\"a.js\"></script></body></html>";
        assert_eq!(extract_readable_text(shell), "");
    }

    #[test]
    fn trusted_host_from_url_extracts_name_or_ip() {
        let by_name = TrustedHost::from_url(
            &reqwest::Url::parse("http://searxng-core:8080/search").expect("url"),
        );
        assert_eq!(by_name.name.as_deref(), Some("searxng-core"));
        assert!(by_name.ip.is_none());
        assert!(by_name.matches_name("searxng-core"));
        assert!(by_name.matches_name("SearXNG-Core"));
        assert!(!by_name.matches_name("evil.example"));

        let by_ip = TrustedHost::from_url(
            &reqwest::Url::parse("http://172.22.0.3:8080/search").expect("url"),
        );
        assert!(by_ip.name.is_none());
        assert!(by_ip.matches_ip("172.22.0.3".parse().expect("ip")));
        assert!(!by_ip.matches_ip("172.22.0.4".parse().expect("ip")));
    }

    #[test]
    fn redirect_trusts_configured_host() {
        let trusted = TrustedHost::from_url(
            &reqwest::Url::parse("http://searxng-core:8080/search").expect("url"),
        );
        assert!(redirect_target_trusted(
            &reqwest::Url::parse("http://searxng-core:8080/results").expect("url"),
            &trusted
        ));
        assert!(!redirect_target_trusted(
            &reqwest::Url::parse("http://10.0.0.1/results").expect("url"),
            &trusted
        ));
        assert!(redirect_target_trusted(
            &reqwest::Url::parse("https://example.com/results").expect("url"),
            &trusted
        ));
    }

    fn url(s: &str) -> reqwest::Url {
        reqwest::Url::parse(s).expect("url")
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("ip")
    }

    #[test]
    fn blocks_ip_literal_hosts_incl_bracketed_ipv6() {
        for blocked in [
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:10.0.0.1]/",
            "http://[fd00::1]/",
            "http://[::ffff:100.64.0.1]/",
            "http://0.0.0.0/",
            "http://127.0.0.1/",
            "http://10.0.0.2/",
            "http://[::]:8080/",
            "http://localhost/",
        ] {
            assert!(is_blocked_host_literal(&url(blocked)), "{blocked}");
        }
        for allowed in [
            "http://[2606:4700::1111]/",
            "http://[::ffff:8.8.8.8]/",
            "https://example.com/",
        ] {
            assert!(!is_blocked_host_literal(&url(allowed)), "{allowed}");
        }
    }

    #[test]
    fn redirect_rejects_ipv6_loopback_target() {
        let trusted = TrustedHost::default();
        assert!(!redirect_target_trusted(&url("http://[::1]/"), &trusted));
        assert!(!redirect_target_trusted(
            &url("http://[::ffff:100.64.0.1]/"),
            &trusted
        ));
        assert!(redirect_target_trusted(
            &url("http://[2606:4700::1111]/"),
            &trusted
        ));
    }

    #[test]
    fn trusted_host_from_bracketed_ipv6_url() {
        let trusted = TrustedHost::from_url(&url("http://[fd00::5]:8080/search"));
        assert!(trusted.name.is_none());
        assert!(trusted.matches_ip(ip("fd00::5")));
        assert!(redirect_target_trusted(
            &url("http://[fd00::5]:8080/results"),
            &trusted
        ));
    }

    #[tokio::test]
    async fn fetch_raw_returns_bytes_and_final_url_after_redirect() {
        crate::install_crypto_provider();
        ssrf_bypass_for_tests(true);
        let server = MockServer::start().await;
        Mock::given(wm_method("GET"))
            .and(wm_path("/from"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/to"))
            .mount(&server)
            .await;
        Mock::given(wm_method("GET"))
            .and(wm_path("/to"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/zip")
                    .set_body_bytes(vec![1u8, 2, 3]),
            )
            .mount(&server)
            .await;

        let http = fetch_client().expect("client");
        let url = reqwest::Url::parse(&format!("{}/from", server.uri())).expect("url");
        let raw = fetch_raw(&http, url, 1024, Duration::from_secs(2))
            .await
            .expect("fetch");
        assert_eq!(raw.final_url.path(), "/to");
        assert_eq!(raw.content_type, "application/zip");
        assert_eq!(raw.bytes, vec![1u8, 2, 3]);
    }

    #[tokio::test]
    async fn fetch_raw_rejects_oversize_and_error_status() {
        crate::install_crypto_provider();
        ssrf_bypass_for_tests(true);
        let server = MockServer::start().await;
        Mock::given(wm_method("GET"))
            .and(wm_path("/big"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![0u8; 64]))
            .mount(&server)
            .await;
        Mock::given(wm_method("GET"))
            .and(wm_path("/gone"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let http = fetch_client().expect("client");
        let big = reqwest::Url::parse(&format!("{}/big", server.uri())).expect("url");
        let err = fetch_raw(&http, big, 16, Duration::from_secs(2))
            .await
            .expect_err("too large");
        assert!(matches!(err, FetchError::TooLarge), "{err:?}");
        let gone = reqwest::Url::parse(&format!("{}/gone", server.uri())).expect("url");
        assert!(
            fetch_raw(&http, gone, 16, Duration::from_secs(2))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn fetch_raw_rejects_non_http_scheme() {
        crate::install_crypto_provider();
        let http = fetch_client().expect("client");
        let url = reqwest::Url::parse("ftp://example.com/x").expect("url");
        assert!(
            fetch_raw(&http, url, 16, Duration::from_secs(2))
                .await
                .is_err()
        );
    }

    /// Every ancestor container used to repeat its descendants' text, so a
    /// small page could expand to gigabytes.
    #[test]
    fn nested_containers_do_not_repeat_text() {
        for (html, expected) in [
            ("<main><article><p>a</p><p>b</p></article></main>", "a\nb"),
            ("<article><blockquote><p>q</p></blockquote></article>", "q"),
            (
                "<article><ul><li>o<ul><li>i</li></ul></li><li>x</li></ul></article>",
                "o i\nx",
            ),
            (
                "<blockquote><blockquote><p>q</p></blockquote></blockquote>",
                "q",
            ),
            ("<article><h1>t</h1><p>a</p></article>", "t\na"),
        ] {
            assert_eq!(extract_readable_text(html), expected, "{html}");
        }
    }

    fn caps() -> AiMedia {
        AiMedia::default()
    }

    #[tokio::test]
    async fn oversized_search_response_is_refused() {
        crate::install_crypto_provider();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [],
                    "pad": "x".repeat(5 * 1024 * 1024),
                })),
            )
            .mount(&server)
            .await;
        let client = SearchClient::new_with_client(
            server.uri(),
            Duration::from_secs(10),
            twitch_1337_outbound::client().build().unwrap(),
        );
        let result = client.web_search("q", &[], None, 5).await;
        assert!(matches!(result, Err(SearchError::Body(_))));
    }

    fn make_test_client(base_url: &str) -> SearchClient {
        ssrf_bypass_for_tests(true);
        SearchClient::new(base_url, Duration::from_secs(2)).expect("client")
    }

    #[tokio::test]
    async fn parallel_search_posts_key_and_maps_excerpts() {
        crate::install_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(wm_method("POST"))
            .and(wm_path("/v1/search"))
            .and(wiremock::matchers::header("x-api-key", "k"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "objective": "Find the latest Rust release.",
                "search_queries": ["rust lang", "rust release notes"],
                "advanced_settings": { "max_results": 2 },
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": [
                    { "url": "https://a", "title": null, "publish_date": "2025-01-01",
                      "excerpts": ["one", "two"] },
                    { "url": "https://b", "title": "B", "excerpts": [] },
                    { "url": "https://c", "title": "C", "excerpts": ["over limit"] },
                ]
            })))
            .mount(&server)
            .await;
        let client = SearchClient {
            parallel_key: Some(SecretString::new("k".into())),
            ..make_test_client(&format!("{}/v1/search", server.uri()))
        };
        let extra = ["rust release notes".to_string()];
        let results = client
            .web_search(
                "rust lang",
                &extra,
                Some("Find the latest Rust release."),
                2,
            )
            .await
            .expect("search");
        let urls: Vec<_> = results.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(urls, ["https://a", "https://b"]);
        assert_eq!(results[0].snippet, "one … two");
        assert_eq!(results[0].published_at.as_deref(), Some("2025-01-01"));
    }

    #[tokio::test]
    async fn parallel_key_does_not_follow_a_redirect() {
        crate::install_crypto_provider();
        ssrf_bypass_for_tests(true);
        let elsewhere = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "results": [] })),
            )
            .expect(0)
            .mount(&elsewhere)
            .await;
        let server = MockServer::start().await;
        Mock::given(wm_method("POST"))
            .respond_with(ResponseTemplate::new(307).insert_header("Location", elsewhere.uri()))
            .expect(1)
            .mount(&server)
            .await;

        let client = SearchClient {
            base_url: server.uri(),
            ..SearchClient::parallel(SecretString::new("k".into()), Duration::from_secs(2))
                .expect("client")
        };
        assert!(client.web_search("q", &[], None, 1).await.is_err());
        // `expect(0)` on `elsewhere` is verified when it drops.
    }

    #[tokio::test]
    async fn fetch_for_read_returns_text_bucket_for_html() {
        crate::install_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(wm_method("GET"))
            .and(wm_path("/page"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/html; charset=utf-8")
                    .set_body_string("<html><body><p>Hello</p></body></html>"),
            )
            .mount(&server)
            .await;

        let client = make_test_client(&format!("{}/search", server.uri()));
        let url = format!("{}/page", server.uri());
        let fetched = CommandTaskGroup::new()
            .scope(client.fetch_for_read(&url, &caps()))
            .await
            .expect("fetch ok");
        assert_eq!(fetched.bucket, Bucket::Text);
        match fetched.payload {
            Payload::Text(t) => assert!(t.contains("Hello"), "got: {t}"),
            Payload::Bytes(_) => panic!("expected Text payload"),
        }
    }

    #[tokio::test]
    async fn fetch_for_read_returns_image_bucket_for_png() {
        crate::install_crypto_provider();
        let server = MockServer::start().await;
        let png = vec![0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00];
        Mock::given(wm_method("GET"))
            .and(wm_path("/p.png"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/png")
                    .set_body_bytes(png.clone()),
            )
            .mount(&server)
            .await;

        let client = make_test_client(&format!("{}/search", server.uri()));
        let url = format!("{}/p.png", server.uri());
        let fetched = client.fetch_for_read(&url, &caps()).await.expect("fetch");
        assert_eq!(fetched.bucket, Bucket::Image);
        match fetched.payload {
            Payload::Bytes(b) => assert_eq!(b, png),
            Payload::Text(_) => panic!("expected Bytes payload"),
        }
    }

    #[tokio::test]
    async fn fetch_for_read_rejects_oversize_via_content_length() {
        crate::install_crypto_provider();
        let server = MockServer::start().await;
        let png_magic = vec![0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00];
        Mock::given(wm_method("GET"))
            .and(wm_path("/big.png"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "image/png")
                    .set_body_bytes(png_magic.clone()),
            )
            .mount(&server)
            .await;

        let tiny_caps = AiMedia {
            max_image_size: bytesize::ByteSize::b(1),
            max_pdf_size: bytesize::ByteSize::b(1),
            max_audio_size: bytesize::ByteSize::b(1),
            max_video_size: bytesize::ByteSize::b(1),
            max_text_size: bytesize::ByteSize::b(1),
            ..AiMedia::default()
        };

        let client = make_test_client(&format!("{}/search", server.uri()));
        let err = client
            .fetch_for_read(&format!("{}/big.png", server.uri()), &tiny_caps)
            .await
            .expect_err("should reject");
        assert!(matches!(err, FetchError::TooLarge), "{err:?}");
    }

    #[tokio::test]
    async fn fetch_for_read_rejects_unsupported_content_type() {
        crate::install_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(wm_method("GET"))
            .and(wm_path("/x"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/x-mystery")
                    .set_body_bytes(vec![0xDE, 0xAD, 0xBE, 0xEF]),
            )
            .mount(&server)
            .await;

        let client = make_test_client(&format!("{}/search", server.uri()));
        let err = client
            .fetch_for_read(&format!("{}/x", server.uri()), &caps())
            .await
            .expect_err("reject");
        assert!(
            matches!(err, FetchError::UnsupportedContentType(_)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn timeouts_are_classified_by_type_not_message() {
        crate::install_crypto_provider();
        ssrf_bypass_for_tests(true);
        let server = MockServer::start().await;
        Mock::given(wm_method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
            .mount(&server)
            .await;

        let client = SearchClient::new(
            &format!("{}/search", server.uri()),
            Duration::from_millis(100),
        )
        .expect("client");
        let fetch = client
            .fetch_for_read(&format!("{}/slow", server.uri()), &caps())
            .await
            .expect_err("fetch must time out");
        assert!(matches!(fetch, FetchError::Timeout(_)), "{fetch:?}");
        let search = client
            .web_search("q", &[], None, 5)
            .await
            .expect_err("search must time out");
        assert!(matches!(search, SearchError::Timeout(_)), "{search:?}");
    }

    /// The resolver's refusal crosses reqwest's error chain and is found by
    /// type: `localhost.` passes the literal check and is stopped by DNS.
    #[tokio::test]
    async fn resolver_block_survives_the_reqwest_chain() {
        crate::install_crypto_provider();
        ssrf_bypass_for_tests(false);
        let http = fetch_client().expect("client");
        let url = reqwest::Url::parse("http://localhost.:1/").expect("url");
        assert!(!is_blocked_host_literal(&url));
        let err = fetch_raw(&http, url, 16, Duration::from_secs(2))
            .await
            .expect_err("blocked");
        assert!(matches!(err, FetchError::Blocked { .. }), "{err:?}");
    }

    #[tokio::test]
    async fn public_service_client_refuses_an_internal_address() {
        crate::install_crypto_provider();
        ssrf_bypass_for_tests(false);
        let http = public_service_client().expect("client");
        let sent = http.post("http://localhost.:1/").send().await;
        let err = FetchError::from(sent.expect_err("blocked"));
        assert!(matches!(err, FetchError::Blocked { .. }), "{err:?}");
    }

    /// Trusting the SearXNG host must not let it bounce the client to another
    /// internal address: the redirect policy refuses the hop.
    #[tokio::test]
    async fn trusted_host_cannot_redirect_to_an_internal_target() {
        crate::install_crypto_provider();
        ssrf_bypass_for_tests(false);
        let server = MockServer::start().await;
        Mock::given(wm_method("GET"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", "http://127.0.0.2:1/admin"),
            )
            .mount(&server)
            .await;
        let base = url(&format!("{}/search", server.uri()));
        let http = build_ssrf_safe_client(TrustedHost::from_url(&base)).expect("client");
        let err = FetchError::from(http.get(base).send().await.expect_err("hop refused"));
        assert!(
            matches!(&err, FetchError::Blocked { target } if target == "127.0.0.2"),
            "{err:?}"
        );
    }
}
