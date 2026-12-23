//! Rules for every outbound HTTP request (ADR-0025): clients with a timeout
//! and no redirects, one traced send, and response bodies that are
//! size-limited. A caller that needs something else overrides it by name.
//!
//! The crate name starts with `twitch-1337` on purpose: log and trace filters
//! match targets by prefix, so `http.client` spans pass the same filters as
//! our other crates.

use std::time::Duration;

use futures_util::StreamExt as _;
use reqwest::header::HeaderMap;
use reqwest::redirect::Policy;
use reqwest::{ClientBuilder, Method, RequestBuilder, Response, StatusCode, Url, retry};
use serde::de::DeserializeOwned;
use tracing::{Instrument as _, Span, field::Empty, info_span};

/// `User-Agent` of every request, unless a client overrides it.
pub const USER_AGENT: &str = concat!(
    "twitch-1337-core/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/Chronophylos/twitch-1337)",
);

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Start of every HTTP client; clippy refuses `reqwest::Client::builder` and
/// `new` elsewhere. Sets [`USER_AGENT`], a 10 s timeout for the whole request,
/// and refuses redirects: the bot calls fixed addresses, so a redirect means
/// the address is outdated, and a key in a custom header would follow it to
/// another host.
///
/// Override with [`ClientBuilder::timeout`] or [`ClientBuilder::redirect`], and
/// add [`retry_reads`] where a viewer waits on a harmless lookup.
/// Install a crypto provider before `build`.
pub fn client() -> ClientBuilder {
    #[expect(
        clippy::disallowed_methods,
        reason = "the one place clients start from"
    )]
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(DEFAULT_TIMEOUT)
        .redirect(Policy::custom(|attempt| {
            let host = attempt.url().host_str().unwrap_or_default().to_owned();
            attempt.error(RedirectRefused { host })
        }))
}

/// Names the host only: a path or query can hold keys or user input.
#[derive(Debug, thiserror::Error)]
#[error("refused a redirect to {host}")]
struct RedirectRefused {
    host: String,
}

/// One immediate second attempt for [`ClientBuilder::retry`]: a GET whose
/// connection failed, or that got a 502, 503 or 504. `host` limits it to one
/// upstream of a shared client.
///
/// Never after a timeout or a 429, and not for upstreams that count requests
/// against a quota or space them out. Both attempts share the client's timeout
/// and one `http.client` span.
pub fn retry_reads(host: Option<&'static str>) -> retry::Builder {
    let host = RetryHost(host);
    retry::for_host(host)
        .max_retries_per_request(1)
        .classify_fn(move |attempt| {
            let transient = match attempt.status() {
                Some(status) => matches!(
                    status,
                    StatusCode::BAD_GATEWAY
                        | StatusCode::SERVICE_UNAVAILABLE
                        | StatusCode::GATEWAY_TIMEOUT
                ),
                None => attempt
                    .error()
                    .and_then(|error| error.downcast_ref::<reqwest::Error>())
                    .is_some_and(|error| !error.is_timeout() && !error.is_redirect()),
            };
            // reqwest checks `for_host` only from the second retry on.
            if transient
                && attempt.method() == Method::GET
                && host == attempt.uri().host().unwrap_or_default()
            {
                attempt.retryable()
            } else {
                attempt.success()
            }
        })
}

/// `None` matches every host.
#[derive(Clone, Copy)]
struct RetryHost(Option<&'static str>);

impl PartialEq<&str> for RetryHost {
    fn eq(&self, other: &&str) -> bool {
        self.0.is_none_or(|host| host == *other)
    }
}

/// `server.address` for requests whose target a viewer or the model chose.
const DYNAMIC_SERVER_ADDRESS: &str = "dynamic";

/// Body limit of [`TracedResponse::bytes`], [`text`](TracedResponse::text)
/// and [`json`](TracedResponse::json), in decompressed bytes. Upstreams that
/// answer with more use [`read_capped`].
pub const DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Send a request inside one `http.client` span.
///
/// Every outbound request goes through this trait instead of
/// `RequestBuilder::send`, so each one is a single client span carrying
/// `http.request.method`, `server.address` (host only: paths and query
/// strings can hold API keys and user input), and
/// `http.response.status_code` once headers arrive. The span stays open in
/// the returned [`TracedResponse`] until its body is read or it is dropped,
/// so body failures land on the same span.
///
/// Failure marking: a transport error, a 5xx, a failed body read, or a
/// status the caller rejects via [`TracedResponse::error_for_status`] sets
/// `error.type` and span status Error. A 4xx alone does not: several
/// upstreams answer 404 for "no such thing" (adsbdb, pronouns, RDAP, DHL),
/// which is a result, not a failure.
pub trait SendTraced {
    /// Send to a configured upstream; `server.address` is its host.
    fn send_traced(self) -> impl Future<Output = reqwest::Result<TracedResponse>> + Send;

    /// Send to a URL a viewer or the model supplied (`read_url`, link
    /// resolution); `server.address` is `dynamic` so the label stays a
    /// bounded set.
    fn send_traced_dynamic(self) -> impl Future<Output = reqwest::Result<TracedResponse>> + Send;
}

impl SendTraced for RequestBuilder {
    fn send_traced(self) -> impl Future<Output = reqwest::Result<TracedResponse>> + Send {
        send(self, Target::Configured)
    }

    fn send_traced_dynamic(self) -> impl Future<Output = reqwest::Result<TracedResponse>> + Send {
        send(self, Target::Dynamic)
    }
}

#[derive(Clone, Copy)]
enum Target {
    Configured,
    Dynamic,
}

async fn send(builder: RequestBuilder, target: Target) -> reqwest::Result<TracedResponse> {
    let (client, request) = builder.build_split();
    let request = request?;
    let span = {
        let server_address = match target {
            Target::Configured => request.url().host_str().unwrap_or_default(),
            Target::Dynamic => DYNAMIC_SERVER_ADDRESS,
        };
        info_span!(
            "http.client",
            otel.kind = "client",
            http.request.method = %request.method(),
            server.address = server_address,
            http.response.status_code = Empty,
            error.type = Empty,
            otel.status_code = Empty,
        )
    };
    match client.execute(request).instrument(span.clone()).await {
        Ok(inner) => {
            let status = inner.status();
            span.record("http.response.status_code", status.as_u16());
            if status.is_server_error() {
                mark_failed(&span, status.as_str());
            }
            Ok(TracedResponse { inner, span })
        }
        Err(error) => {
            mark_failed(&span, reqwest_error_type(&error));
            Err(error)
        }
    }
}

/// A response whose `http.client` span is still open. Reading the body
/// ([`bytes`](Self::bytes), [`json`](Self::json), [`text`](Self::text),
/// [`read_capped`]) runs inside the span and marks it failed on error; the
/// span closes once the body is consumed or the response is dropped.
pub struct TracedResponse {
    inner: Response,
    span: Span,
}

impl TracedResponse {
    pub fn status(&self) -> StatusCode {
        self.inner.status()
    }

    pub fn headers(&self) -> &HeaderMap {
        self.inner.headers()
    }

    /// Final URL after redirects.
    pub fn url(&self) -> &Url {
        self.inner.url()
    }

    /// [`Response::error_for_status`]: the caller rejects every 4xx/5xx, so
    /// a rejected status marks the span failed.
    pub fn error_for_status(self) -> reqwest::Result<Self> {
        let Self { inner, span } = self;
        let status = inner.status();
        match inner.error_for_status() {
            Ok(inner) => Ok(Self { inner, span }),
            Err(error) => {
                mark_failed(&span, status.as_str());
                Err(error)
            }
        }
    }

    /// The body, at most [`DEFAULT_MAX_BYTES`].
    pub async fn bytes(self) -> Result<Vec<u8>, BodyError> {
        read_capped(self, DEFAULT_MAX_BYTES).await
    }

    /// The body as JSON, at most [`DEFAULT_MAX_BYTES`].
    pub async fn json<T: DeserializeOwned>(self) -> Result<T, JsonError> {
        let span = self.span.clone();
        let body = self.bytes().await?;
        serde_json::from_slice(&body).map_err(|error| {
            mark_failed(&span, "decode");
            JsonError::Decode(error)
        })
    }

    /// The body as text, invalid UTF-8 replaced, at most
    /// [`DEFAULT_MAX_BYTES`].
    pub async fn text(self) -> Result<String, BodyError> {
        self.bytes().await.map(String::from_utf8_lossy_owned)
    }
}

/// Set `error.type` and span status Error (`otel.status_code`, which
/// tracing-opentelemetry maps onto the span status).
fn mark_failed(span: &Span, error_type: &str) {
    span.record("error.type", error_type);
    span.record("otel.status_code", "ERROR");
}

/// Bounded failure class of a reqwest error, for `error.type`.
fn reqwest_error_type(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else if error.is_redirect() {
        "redirect"
    } else if error.is_decode() {
        "decode"
    } else if error.is_body() {
        "body"
    } else if error.is_request() {
        "request"
    } else {
        "_OTHER"
    }
}

/// Why a response body could not be read.
#[derive(Debug, thiserror::Error)]
pub enum BodyError {
    #[error("response body exceeds {max_bytes} bytes")]
    TooLarge { max_bytes: u64 },
    #[error("response body could not be read")]
    Read(#[source] reqwest::Error),
}

impl BodyError {
    /// Strip the request URL from a transport error, like
    /// [`reqwest::Error::without_url`], for call sites that keep URLs
    /// (query strings, instance ids) out of logs.
    pub fn without_url(self) -> Self {
        match self {
            Self::Read(error) => Self::Read(error.without_url()),
            too_large @ Self::TooLarge { .. } => too_large,
        }
    }

    /// `error.type` for the request's span.
    fn error_type(&self) -> &'static str {
        match self {
            Self::TooLarge { .. } => "TooLarge",
            Self::Read(error) => reqwest_error_type(error),
        }
    }
}

/// Why [`TracedResponse::json`] failed.
#[derive(Debug, thiserror::Error)]
pub enum JsonError {
    #[error(transparent)]
    Body(#[from] BodyError),
    #[error("response is not the expected JSON")]
    Decode(#[source] serde_json::Error),
}

impl JsonError {
    /// See [`BodyError::without_url`].
    pub fn without_url(self) -> Self {
        match self {
            Self::Body(error) => Self::Body(error.without_url()),
            decode @ Self::Decode(_) => decode,
        }
    }
}

/// Stream a body, bailing as soon as it would exceed `max_bytes`.
///
/// For upstreams whose answers do not fit [`DEFAULT_MAX_BYTES`], and for
/// content a viewer or the model chose. Runs inside the request's span and
/// marks it failed on error.
pub async fn read_capped(response: TracedResponse, max_bytes: u64) -> Result<Vec<u8>, BodyError> {
    let TracedResponse { inner, span } = response;
    let result = read_capped_untraced(inner, max_bytes)
        .instrument(span.clone())
        .await;
    if let Err(error) = &result {
        mark_failed(&span, error.error_type());
    }
    result
}

async fn read_capped_untraced(response: Response, max_bytes: u64) -> Result<Vec<u8>, BodyError> {
    if let Some(length) = response.content_length()
        && length > max_bytes
    {
        return Err(BodyError::TooLarge { max_bytes });
    }

    let initial_capacity = response
        .content_length()
        .map(|len| len.min(max_bytes) as usize)
        .unwrap_or(0);

    let mut stream = response.bytes_stream();
    let mut buf: Vec<u8> = Vec::with_capacity(initial_capacity);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(BodyError::Read)?;
        if (buf.len() as u64).saturating_add(chunk.len() as u64) > max_bytes {
            return Err(BodyError::TooLarge { max_bytes });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Arc;
    use std::time::Duration;

    use parking_lot::Mutex;
    use tracing::subscriber::DefaultGuard;
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::filter::EnvFilter;
    use tracing_subscriber::fmt::{self, format::FmtSpan};
    use tracing_subscriber::layer::SubscriberExt as _;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{
        BodyError, DEFAULT_MAX_BYTES, JsonError, SendTraced as _, client, read_capped, retry_reads,
    };

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SharedBuf {
        fn output(&self) -> String {
            String::from_utf8(self.0.lock().clone()).unwrap()
        }
    }

    /// Capture closed spans as text, through the directive that lets our spans
    /// into the exported traces: a crate name it does not match fails here.
    fn capture() -> (SharedBuf, DefaultGuard) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "Err only means a provider is already installed"
        )]
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let buf = SharedBuf::default();
        let sink = buf.clone();
        let layer = fmt::layer()
            .with_ansi(false)
            .with_span_events(FmtSpan::CLOSE)
            .with_writer(move || sink.clone())
            .with_filter(EnvFilter::new("warn,twitch_1337=info"));
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
        (buf, guard)
    }

    async fn server(status: u16, body: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn server_error_marks_the_one_client_span_failed_without_the_url() {
        let server = server(503, "down").await;
        let (buf, _guard) = capture();

        let body = client()
            .build()
            .unwrap()
            .get(format!("{}/secret/path", server.uri()))
            .query(&[("api_key", "SECRET")])
            .send_traced()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(body, "down");

        let out = buf.output();
        assert_eq!(out.matches("http.client{").count(), 1, "{out}");
        for field in [
            "http.request.method=GET",
            "server.address=\"127.0.0.1\"",
            "http.response.status_code=503",
            "error.type=\"503\"",
            "otel.status_code=\"ERROR\"",
        ] {
            assert!(out.contains(field), "missing {field}: {out}");
        }
        assert!(!out.contains("SECRET"), "query leaked: {out}");
        assert!(!out.contains("/secret/path"), "path leaked: {out}");
    }

    #[tokio::test]
    async fn dynamic_target_hides_the_host_and_4xx_is_not_a_failure() {
        let server = server(404, "").await;
        let (buf, _guard) = capture();

        let response = client()
            .build()
            .unwrap()
            .get(server.uri())
            .send_traced_dynamic()
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
        drop(response);

        let out = buf.output();
        assert!(out.contains("server.address=\"dynamic\""), "{out}");
        assert!(!out.contains("127.0.0.1"), "host leaked: {out}");
        assert!(out.contains("http.response.status_code=404"), "{out}");
        assert!(!out.contains("error.type"), "{out}");
        assert!(!out.contains("otel.status_code"), "{out}");
    }

    #[tokio::test]
    async fn oversized_body_marks_the_span_failed() {
        let server = server(200, "0123456789").await;
        let (buf, _guard) = capture();

        let response = client()
            .build()
            .unwrap()
            .get(server.uri())
            .send_traced()
            .await
            .unwrap();
        let error = read_capped(response, 4).await.unwrap_err();
        assert!(matches!(error, BodyError::TooLarge { .. }), "{error:?}");

        let out = buf.output();
        assert_eq!(out.matches("http.client{").count(), 1, "{out}");
        assert!(out.contains("error.type=\"TooLarge\""), "{out}");
        assert!(out.contains("otel.status_code=\"ERROR\""), "{out}");
    }

    /// `json` and `text` must not be a way around the limit.
    #[tokio::test]
    async fn default_reads_are_limited() {
        let limit = usize::try_from(DEFAULT_MAX_BYTES).unwrap();
        let (_buf, _guard) = capture();
        for (len, fits) in [(limit, true), (limit + 1, false)] {
            let server = server(200, &format!("\"{}\"", "x".repeat(len - 2))).await;
            let get = || async {
                client()
                    .build()
                    .unwrap()
                    .get(server.uri())
                    .send_traced()
                    .await
                    .unwrap()
            };
            assert_eq!(get().await.bytes().await.is_ok(), fits);
            assert_eq!(get().await.text().await.is_ok(), fits);
            assert_eq!(get().await.json::<String>().await.is_ok(), fits);
        }
    }

    #[tokio::test]
    async fn undecodable_json_marks_the_span_failed() {
        let server = server(200, "<html>").await;
        let (buf, _guard) = capture();

        let response = client()
            .build()
            .unwrap()
            .get(server.uri())
            .send_traced()
            .await
            .unwrap();
        let error = response.json::<Vec<u8>>().await.unwrap_err();
        assert!(matches!(error, JsonError::Decode(_)), "{error:?}");

        let out = buf.output();
        assert!(out.contains("error.type=\"decode\""), "{out}");
        assert!(out.contains("otel.status_code=\"ERROR\""), "{out}");
    }

    /// The default must not answer with the 3xx either: callers that only
    /// check for client and server errors would read it as a success.
    #[tokio::test]
    async fn a_redirect_is_an_error_that_names_only_the_host() {
        let elsewhere = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&elsewhere)
            .await;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/p?key=SECRET", elsewhere.uri())),
            )
            .mount(&server)
            .await;
        let (buf, _guard) = capture();

        let result = client()
            .build()
            .unwrap()
            .get(server.uri())
            .send_traced()
            .await;

        let Err(error) = result else {
            panic!("redirect must be refused");
        };
        let error = format!("{:?}", error.without_url());
        assert!(error.contains("RedirectRefused"), "{error}");
        assert!(!error.contains("SECRET"), "{error}");
        assert!(buf.output().contains("error.type=\"redirect\""));
    }
    #[tokio::test]
    async fn a_refused_redirect_is_not_retried() {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "another test may have installed the provider already"
        )]
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let first = MockServer::start().await;
        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", target.uri()))
            .mount(&first)
            .await;
        let http = client().retry(retry_reads(None)).build().unwrap();

        let result = http.get(first.uri()).send_traced().await;

        assert!(result.is_err());
        let error = result.err().unwrap();

        assert!(error.is_redirect());
        assert_eq!(first.received_requests().await.unwrap().len(), 1);
        assert_eq!(target.received_requests().await.unwrap().len(), 0);
    }

    #[tokio::test]
    async fn only_a_transient_read_is_retried_and_only_once() {
        use reqwest::Method;

        let (_buf, _guard) = capture();
        let local = Some("127.0.0.1");
        // (first status, method, host, requests, final status)
        for (first, verb, host, requests, last) in [
            (503, Method::GET, None, 2, 200),
            (502, Method::GET, local, 2, 200),
            (504, Method::GET, None, 2, 200),
            (503, Method::GET, Some("api.example"), 1, 503),
            (503, Method::POST, None, 1, 503),
            (500, Method::GET, None, 1, 500),
            (429, Method::GET, None, 1, 429),
            (404, Method::GET, None, 1, 404),
        ] {
            let server = MockServer::start().await;
            Mock::given(wiremock::matchers::any())
                .respond_with(ResponseTemplate::new(first))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(wiremock::matchers::any())
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
            let http = client().retry(retry_reads(host)).build().unwrap();
            let response = http
                .request(verb.clone(), server.uri())
                .send_traced()
                .await
                .unwrap();
            let sent = server.received_requests().await.unwrap().len();
            assert_eq!(
                (sent, response.status().as_u16()),
                (requests, last),
                "{verb} {first} {host:?}"
            );
        }

        let down = server(503, "").await;
        let http = client().retry(retry_reads(None)).build().unwrap();
        let response = http.get(down.uri()).send_traced().await.unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(down.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_dropped_connection_is_retried_but_a_timeout_is_not() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (_buf, _guard) = capture();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let upstream = async {
            drop(listener.accept().await.unwrap());
            let (mut stream, _) = listener.accept().await.unwrap();
            let read = stream.read(&mut [0; 1024]).await.unwrap();
            assert!(read > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .await
                .unwrap();
            stream
        };
        let http = client().retry(retry_reads(None)).build().unwrap();
        let (response, _stream) = tokio::join!(http.get(url).send_traced(), upstream);
        assert_eq!(response.unwrap().text().await.unwrap(), "ok");

        let slow = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
            .mount(&slow)
            .await;
        let http = client()
            .timeout(Duration::from_millis(200))
            .retry(retry_reads(None))
            .build()
            .unwrap();
        let result = http.get(slow.uri()).send_traced().await;
        assert!(result.err().unwrap().is_timeout());
        assert_eq!(slow.received_requests().await.unwrap().len(), 1);
    }
}
