//! `!aktien` (alias `!stocks`): joke "stocks to buy now". Without an
//! argument it quotes a baked ticker pool on Finnhub and names the day's two
//! best performers plus the worst one ("buy the dip"). Finnhub's free tier
//! has no top-movers endpoint, so the pool is the whole market as far as
//! this command knows. The free tier quotes US listings only, so DAX names
//! go through their ADRs. The pick is cached (errors briefly too) to stay
//! far below the 60 calls/min limit.
//!
//! `!aktien <Aktie>` quotes one stock via [`lookup`], shared with Aurora's
//! `lookup_stock` tool: a pool name (`bmw`), else the input as a ticker when
//! it looks like one, else the first US stock or ADR from Finnhub's symbol
//! search. 1–3 requests, not cached; the per-user cooldown applies to both
//! forms. Registered only when `[finnhub]` is configured; adding or removing
//! it needs a bot restart.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use eyre::Result;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use twitch_irc::{login::LoginCredentials, transport::Transport};

use super::{
    Command, CommandContext, ExecutionClass, aktien_cooldown_duration,
    reply_emotes::{ReplyEmoteCategory, cooldown_reply, error_reply},
};
use crate::{
    cooldown::PerUserCooldown,
    finnhub::{FinnhubClient, FinnhubError, Quote},
    settings::SettingsHandle,
};

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    pub const UPSTREAM_ERROR: &str = "Die Börse geht gerade nicht ran, keine Tipps heute";
    pub const TOO_FEW_QUOTES: &str = "Zu wenige Kurse gerade, der Markt pennt wohl";
    pub const UNKNOWN: &str = "Kenn ich nicht, die Aktie. Ticker probiert?";

    pub fn picks(
        a: impl Display,
        a_pct: impl Display,
        b: impl Display,
        b_pct: impl Display,
        dip: impl Display,
        dip_pct: impl Display,
    ) -> String {
        format!(
            "Aktien-Tipps vom Profi: {a} {a_pct}, {b} {b_pct} und {dip} {dip_pct} (buy the dip) 📈"
        )
    }

    /// One stock: `NVIDIA CORP (NVDA): 142,30 $ (+4,2%), …`.
    pub fn single(
        stock: impl Display,
        price: impl Display,
        pct: impl Display,
        dip: bool,
    ) -> String {
        if dip {
            format!("{stock}: {price} $ ({pct}), buy the dip 📉")
        } else {
            format!("{stock}: {price} $ ({pct}), Profi sagt: kaufen 📈")
        }
    }
}

/// One pool entry: the Finnhub symbol and the name chat sees.
#[derive(Debug, Clone, Copy)]
struct Ticker {
    symbol: &'static str,
    label: &'static str,
}

const fn t(symbol: &'static str, label: &'static str) -> Ticker {
    Ticker { symbol, label }
}

/// The candidate pool. The free tier quotes US listings only, so DAX names
/// go through their US listing or ADR and keep a German label. One
/// invocation costs one request per entry against the 60 calls/min limit.
const POOL: &[Ticker] = &[
    // DAX
    t("SAP", "SAP"),
    t("SIEGY", "Siemens"),
    t("ALIZY", "Allianz"),
    t("DTEGY", "Telekom"),
    t("MBGYY", "Mercedes"),
    t("BMWYY", "BMW"),
    t("VWAGY", "VW"),
    t("BAYRY", "Bayer"),
    t("BASFY", "BASF"),
    t("ADDYY", "Adidas"),
    t("IFNNY", "Infineon"),
    t("RNMBY", "Rheinmetall"),
    t("DB", "Deutsche Bank"),
    // US large caps
    t("AAPL", "AAPL"),
    t("MSFT", "MSFT"),
    t("NVDA", "NVDA"),
    t("AMZN", "AMZN"),
    t("GOOGL", "GOOGL"),
    t("META", "META"),
    t("TSLA", "TSLA"),
    t("NFLX", "NFLX"),
    // Meme stocks
    t("GME", "GME"),
    t("AMC", "AMC"),
    t("BB", "BB"),
    t("KOSS", "KOSS"),
    t("HOOD", "HOOD"),
];

/// Quote requests in flight at once.
const MAX_CONCURRENT_QUOTES: usize = 6;
/// How long a computed pick is reused across viewers.
const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
/// How long an error reply is reused, so callers queued behind a failed
/// round (e.g. a 429) do not each retry the whole pool upstream.
const ERROR_CACHE_TTL: Duration = Duration::from_secs(45);
/// Longer input is not a stock name; it never reaches Finnhub.
const MAX_QUERY_CHARS: usize = 40;
/// Longest input still tried as a ticker before searching.
const MAX_TICKER_CHARS: usize = 10;

#[derive(Debug, thiserror::Error)]
enum PickError {
    #[error("quote for {symbol} failed")]
    Upstream {
        symbol: &'static str,
        #[source]
        source: FinnhubError,
    },
    #[error("only {usable} usable quotes")]
    TooFewQuotes { usable: usize },
}

/// The two best performers and the worst one, as (label, day change %).
#[derive(Debug, Clone, PartialEq)]
struct Picks {
    top: [(&'static str, f64); 2],
    dip: (&'static str, f64),
}

/// One stock resolved by [`lookup`].
#[derive(Debug, Clone, PartialEq)]
pub struct Lookup {
    pub symbol: String,
    /// Pool label or Finnhub's company name; `None` for a bare ticker hit.
    pub name: Option<String>,
    pub quote: Quote,
}

#[derive(Debug, thiserror::Error)]
pub enum LookupError {
    #[error("no quotable stock matches the query")]
    NotFound,
    #[error("finnhub lookup failed")]
    Upstream(#[source] FinnhubError),
}

/// Keeps what a stock name can contain, so Chatterino's invisible U+E0000
/// dedupe suffix (and emotes' punctuation) leave nothing, then collapses
/// whitespace.
pub fn normalize_query(raw: &str) -> String {
    let kept: String = raw
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace() || matches!(c, '.' | '-' | '&'))
        .collect();
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Resolve `raw` to one quoted stock: pool label (case-insensitive), else the
/// input as a ticker when it is one token of `A–Z0–9.-`, else the first US
/// stock or ADR from symbol search. A direct hit without a usable quote
/// still falls through to search.
pub async fn lookup(finnhub: &FinnhubClient, raw: &str) -> Result<Lookup, LookupError> {
    let query = normalize_query(raw);
    if query.is_empty() || query.chars().count() > MAX_QUERY_CHARS {
        return Err(LookupError::NotFound);
    }
    let direct = if let Some(t) = POOL.iter().find(|t| t.label.eq_ignore_ascii_case(&query)) {
        Some((
            t.symbol.to_owned(),
            (t.label != t.symbol).then(|| t.label.to_owned()),
        ))
    } else if query.len() <= MAX_TICKER_CHARS
        && query
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    {
        Some((query.to_ascii_uppercase(), None))
    } else {
        None
    };
    if let Some((symbol, name)) = direct
        && let Some(quote) = finnhub
            .quote(&symbol)
            .await
            .map_err(LookupError::Upstream)?
    {
        return Ok(Lookup {
            symbol,
            name,
            quote,
        });
    }
    let hit = finnhub
        .search(&query)
        .await
        .map_err(LookupError::Upstream)?
        .ok_or(LookupError::NotFound)?;
    let quote = finnhub
        .quote(&hit.symbol)
        .await
        .map_err(LookupError::Upstream)?
        .ok_or(LookupError::NotFound)?;
    Ok(Lookup {
        name: (!hit.description.is_empty()).then_some(hit.description),
        symbol: hit.symbol,
        quote,
    })
}

pub struct AktienCommand {
    finnhub: Arc<FinnhubClient>,
    cooldown: PerUserCooldown,
    pool: &'static [Ticker],
    cache_ttl: Duration,
    error_ttl: Duration,
    /// Last reply (pick or error line) and when it expires. The lock is held
    /// across the fetch, so viewers arriving mid-fetch wait for that round
    /// instead of starting their own.
    cache: tokio::sync::Mutex<Option<(Instant, String, bool)>>,
}

impl AktienCommand {
    pub fn new(finnhub: Arc<FinnhubClient>, settings: SettingsHandle) -> Self {
        Self {
            finnhub,
            cooldown: PerUserCooldown::live(settings, aktien_cooldown_duration),
            pool: POOL,
            cache_ttl: CACHE_TTL,
            error_ttl: ERROR_CACHE_TTL,
            cache: tokio::sync::Mutex::new(None),
        }
    }

    async fn categorized_reply(&self) -> (String, bool) {
        let mut cache = self.cache.lock().await;
        if let Some((expires, reply, is_error)) = cache.as_ref()
            && Instant::now() < *expires
        {
            return (reply.clone(), *is_error);
        }
        let (reply, ttl, is_error) = match self.pick().await {
            Ok(picks) => (picks_reply(&picks), self.cache_ttl, false),
            Err(error) => {
                tracing::warn!(?error, "aktien pick failed");
                (pick_error_reply(&error).to_owned(), self.error_ttl, true)
            }
        };
        *cache = Some((Instant::now() + ttl, reply.clone(), is_error));
        (reply, is_error)
    }

    #[cfg(test)]
    async fn reply(&self) -> String {
        self.categorized_reply().await.0
    }

    async fn pick(&self) -> Result<Picks, PickError> {
        let quoted: Vec<Option<(usize, &'static str, f64)>> =
            stream::iter(self.pool.iter().copied().enumerate())
                .map(|(i, ticker)| async move {
                    self.finnhub
                        .quote(ticker.symbol)
                        .await
                        .map(|q| q.map(|q| (i, ticker.label, q.change_percent)))
                        .map_err(|source| PickError::Upstream {
                            symbol: ticker.symbol,
                            source,
                        })
                })
                .buffer_unordered(MAX_CONCURRENT_QUOTES)
                .try_collect()
                .await?;
        let mut quotes: Vec<_> = quoted.into_iter().flatten().collect();
        // Best first; pool order breaks ties so the pick is deterministic.
        quotes.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(&b.0)));
        let [first, second, .., dip] = quotes.as_slice() else {
            return Err(PickError::TooFewQuotes {
                usable: quotes.len(),
            });
        };
        let labeled = |&(_, label, dp): &(usize, &'static str, f64)| (label, dp);
        Ok(Picks {
            top: [labeled(first), labeled(second)],
            dip: labeled(dip),
        })
    }

    /// Reply and emote category for `!aktien <query>`.
    async fn lookup_reply(&self, query: &str) -> (String, Option<ReplyEmoteCategory>) {
        match lookup(&self.finnhub, query).await {
            Ok(found) => (single_reply(&found), None),
            Err(LookupError::NotFound) => {
                (msg::UNKNOWN.to_owned(), Some(ReplyEmoteCategory::Invalid))
            }
            Err(error @ LookupError::Upstream(_)) => {
                tracing::warn!(?error, "aktien lookup failed");
                (
                    msg::UPSTREAM_ERROR.to_owned(),
                    Some(ReplyEmoteCategory::Failure),
                )
            }
        }
    }
}

/// `+4,2%` / `-5,3%`: signed, one decimal, German decimal comma.
fn signed_percent(dp: f64) -> String {
    let rounded = format!("{dp:+.1}%");
    // Values in (-0.05, 0) round to negative zero.
    if rounded == "-0.0%" {
        return "+0,0%".to_owned();
    }
    rounded.replace('.', ",")
}

/// `142,30`: two decimals, German decimal comma.
fn price(p: f64) -> String {
    format!("{p:.2}").replace('.', ",")
}

fn single_reply(found: &Lookup) -> String {
    let stock = match &found.name {
        Some(name) => format!("{name} ({})", found.symbol),
        None => found.symbol.clone(),
    };
    let pct = signed_percent(found.quote.change_percent);
    let dip = pct.starts_with('-');
    msg::single(stock, price(found.quote.price), pct, dip)
}

fn picks_reply(p: &Picks) -> String {
    let [(a, a_dp), (b, b_dp)] = p.top;
    let (dip, dip_dp) = p.dip;
    msg::picks(
        a,
        signed_percent(a_dp),
        b,
        signed_percent(b_dp),
        dip,
        signed_percent(dip_dp),
    )
}

fn pick_error_reply(e: &PickError) -> &'static str {
    match e {
        PickError::Upstream { .. } => msg::UPSTREAM_ERROR,
        PickError::TooFewQuotes { .. } => msg::TOO_FEW_QUOTES,
    }
}

#[async_trait]
impl<T, L> Command<T, L> for AktienCommand
where
    T: Transport,
    L: LoginCredentials,
{
    fn id(&self) -> &'static str {
        "aktien"
    }

    fn name(&self) -> &str {
        "!aktien"
    }

    fn aliases(&self) -> &[&'static str] {
        &["!stocks"]
    }

    fn description(&self) -> &str {
        "Drei heiße Aktien-Tipps (Tagesgewinner und größter Verlierer), oder Kurs und Profi-Urteil zu einer Aktie"
    }

    fn usage(&self) -> &str {
        "!aktien [Aktie]"
    }

    fn execution_policy(&self) -> ExecutionClass {
        ExecutionClass::Background
    }

    async fn execute(&self, ctx: CommandContext<T, L>) -> Result<()> {
        ctx.cancellation.check()?;
        if let Err(remaining) = self.cooldown.try_acquire(&ctx.privmsg.sender.login).await {
            ctx.sender
                .reply(&ctx.privmsg, cooldown_reply(&ctx.settings, remaining))
                .await;
            return Ok(());
        }
        let query = normalize_query(&ctx.args.join(" "));
        let (reply, emote) = if query.is_empty() {
            let (reply, is_error) = ctx.cancellation.race(self.categorized_reply()).await?;
            (reply, is_error.then_some(ReplyEmoteCategory::Failure))
        } else {
            ctx.cancellation.race(self.lookup_reply(&query)).await?
        };
        ctx.cancellation.check()?;
        let reply = match emote {
            Some(category) => error_reply(&ctx.settings, category, reply),
            None => reply,
        };
        ctx.sender.reply(&ctx.privmsg, reply).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use secrecy::SecretString;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path, query_param},
    };

    use super::*;

    const SMALL_POOL: &[Ticker] = &[
        t("NVDA", "NVDA"),
        t("GME", "GME"),
        t("SAP", "SAP"),
        t("AAPL", "AAPL"),
        t("SIEGY", "Siemens"),
    ];

    fn quote(c: f64, dp: Option<f64>) -> ResponseTemplate {
        let dp = dp.map_or("null".to_owned(), |dp| dp.to_string());
        ResponseTemplate::new(200).set_body_string(format!(
            r#"{{"c":{c},"d":null,"dp":{dp},"h":0,"l":0,"o":0,"pc":0,"t":0}}"#
        ))
    }

    async fn mount(server: &MockServer, symbol: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path("/quote"))
            .and(query_param("symbol", symbol))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }

    fn command(server: &MockServer, pool: &'static [Ticker]) -> AktienCommand {
        crate::install_crypto_provider();
        let finnhub = FinnhubClient::with_base_url(
            twitch_1337_outbound::client().build().unwrap(),
            server.uri(),
            SecretString::new("key".into()),
        );
        let mut cmd = AktienCommand::new(
            Arc::new(finnhub),
            SettingsHandle::from_settings(crate::settings::Settings::compiled_defaults()),
        );
        cmd.pool = pool;
        cmd
    }

    #[test]
    fn signed_percent_uses_sign_and_decimal_comma() {
        assert_eq!(signed_percent(4.19), "+4,2%");
        assert_eq!(signed_percent(-5.25), "-5,2%");
        assert_eq!(signed_percent(0.0), "+0,0%");
        assert_eq!(signed_percent(-0.04), "+0,0%");
        assert_eq!(signed_percent(-0.0), "+0,0%");
    }

    #[test]
    fn pool_has_no_duplicate_symbols() {
        let mut symbols: Vec<_> = POOL.iter().map(|t| t.symbol).collect();
        symbols.sort_unstable();
        symbols.dedup();
        assert_eq!(symbols.len(), POOL.len(), "duplicate symbol in POOL");
    }

    #[tokio::test]
    async fn picks_two_best_and_the_worst() {
        let server = MockServer::start().await;
        mount(&server, "NVDA", quote(181.5, Some(4.19))).await;
        mount(&server, "GME", quote(22.1, Some(3.08))).await;
        mount(&server, "SAP", quote(240.0, Some(-5.3))).await;
        mount(&server, "AAPL", quote(270.0, Some(0.4))).await;
        mount(&server, "SIEGY", quote(130.0, Some(-1.2))).await;
        let cmd = command(&server, SMALL_POOL);
        assert_eq!(
            cmd.reply().await,
            msg::picks("NVDA", "+4,2%", "GME", "+3,1%", "SAP", "-5,3%")
        );
    }

    #[tokio::test]
    async fn fewer_than_three_usable_quotes_is_the_error_reply() {
        let server = MockServer::start().await;
        // Each excluded one would top or bottom the ranking if it counted.
        mount(&server, "NVDA", quote(0.0, Some(50.0))).await;
        mount(&server, "GME", quote(22.1, None)).await;
        mount(
            &server,
            "SAP",
            ResponseTemplate::new(403).set_body_string(r#"{"error":"no access"}"#),
        )
        .await;
        mount(&server, "AAPL", quote(270.0, Some(0.4))).await;
        mount(&server, "SIEGY", quote(130.0, Some(-1.2))).await;
        let cmd = command(&server, SMALL_POOL);
        assert_eq!(cmd.reply().await, msg::TOO_FEW_QUOTES);
    }

    #[tokio::test]
    async fn upstream_error_gives_the_error_reply_and_is_cached_briefly() {
        let server = MockServer::start().await;
        Mock::given(path("/quote"))
            .and(query_param("symbol", "SAP"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;
        Mock::given(path("/quote"))
            .respond_with(quote(10.0, Some(1.0)))
            .mount(&server)
            .await;
        let cmd = command(&server, SMALL_POOL);
        assert_eq!(cmd.reply().await, msg::UPSTREAM_ERROR);
        // A caller queued behind the failed round gets the cached error
        // without retrying upstream.
        assert_eq!(cmd.reply().await, msg::UPSTREAM_ERROR);
        // The pool fits in one concurrency window, so the failed round put
        // every request in flight at once; quotes still in flight when the
        // 429 aborted the round may land after it returns. Any retry would
        // push the count past one request per symbol.
        assert!(SMALL_POOL.len() <= MAX_CONCURRENT_QUOTES);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let received = server.received_requests().await.map_or(0, |r| r.len());
        assert!(
            received <= SMALL_POOL.len(),
            "{received} requests for {} symbols: the error was not cached",
            SMALL_POOL.len()
        );
    }

    #[tokio::test]
    async fn expired_error_cache_fetches_again() {
        let server = MockServer::start().await;
        Mock::given(path("/quote"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;
        let mut cmd = command(&server, SMALL_POOL);
        cmd.error_ttl = Duration::ZERO;
        cmd.reply().await;
        let after_first = server.received_requests().await.map_or(0, |r| r.len());
        cmd.reply().await;
        let after_second = server.received_requests().await.map_or(0, |r| r.len());
        assert!(
            after_second > after_first,
            "{after_first} -> {after_second}"
        );
    }

    #[tokio::test]
    async fn second_call_within_ttl_makes_no_requests() {
        let server = MockServer::start().await;
        for (symbol, dp) in [
            ("NVDA", 4.19),
            ("GME", 3.08),
            ("SAP", -5.3),
            ("AAPL", 0.4),
            ("SIEGY", -1.2),
        ] {
            // `expect(1)` per symbol, verified when the server drops.
            mount(&server, symbol, quote(100.0, Some(dp))).await;
        }
        let cmd = command(&server, SMALL_POOL);
        let first = cmd.reply().await;
        let second = cmd.reply().await;
        assert_eq!(first, second);
        assert_eq!(server.received_requests().await.map(|r| r.len()), Some(5));
    }

    #[tokio::test]
    async fn expired_cache_fetches_again() {
        let server = MockServer::start().await;
        Mock::given(path("/quote"))
            .respond_with(quote(100.0, Some(1.0)))
            .expect(10)
            .mount(&server)
            .await;
        let mut cmd = command(&server, SMALL_POOL);
        cmd.cache_ttl = Duration::ZERO;
        cmd.reply().await;
        cmd.reply().await;
    }

    async fn mount_search(server: &MockServer, q: &str, body: &str) {
        Mock::given(path("/search"))
            .and(query_param("q", q))
            .respond_with(ResponseTemplate::new(200).set_body_string(body.to_owned()))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Any request a case does not mount answers 404, which fails the lookup,
    /// so each case also pins which requests it makes.
    #[tokio::test]
    async fn lookup_resolves_pool_names_tickers_and_search_hits() {
        let server = MockServer::start().await;
        mount(&server, "BMWYY", quote(30.5, Some(1.0))).await;
        mount(&server, "PLTR", quote(150.0, Some(-2.0))).await;
        // Ticker-shaped but no data: falls through to search.
        mount(&server, "NVIDIA", quote(0.0, None)).await;
        mount_search(
            &server,
            "nvidia",
            r#"{"count":1,"result":[{"description":"NVIDIA CORP","displaySymbol":"NVDA","symbol":"NVDA","type":"Common Stock"}]}"#,
        )
        .await;
        mount(&server, "NVDA", quote(181.5, Some(4.2))).await;
        // Not ticker-shaped: straight to search, no quote for the input.
        mount_search(
            &server,
            "porsche holding",
            r#"{"count":1,"result":[{"description":"PORSCHE AUTOMOBIL-UNSP ADR","displaySymbol":"POAHY","symbol":"POAHY","type":"ADR"}]}"#,
        )
        .await;
        mount(&server, "POAHY", quote(4.0, Some(-0.5))).await;
        let cmd = command(&server, SMALL_POOL);

        for (input, symbol, name) in [
            ("bmw", "BMWYY", Some("BMW")),
            ("pltr", "PLTR", None),
            ("nvidia", "NVDA", Some("NVIDIA CORP")),
            (
                "  porsche   holding ",
                "POAHY",
                Some("PORSCHE AUTOMOBIL-UNSP ADR"),
            ),
        ] {
            let found = lookup(&cmd.finnhub, input).await.expect(input);
            assert_eq!(
                (found.symbol.as_str(), found.name.as_deref()),
                (symbol, name),
                "{input}"
            );
        }
    }

    #[tokio::test]
    async fn lookup_without_a_match_is_not_found() {
        let server = MockServer::start().await;
        mount_search(&server, "nix da", r#"{"count":0,"result":[]}"#).await;
        let cmd = command(&server, SMALL_POOL);
        for input in ["nix da", "\u{E0000}", &"x".repeat(MAX_QUERY_CHARS + 1)] {
            assert!(
                matches!(
                    lookup(&cmd.finnhub, input).await,
                    Err(LookupError::NotFound)
                ),
                "{input}"
            );
        }
    }

    #[test]
    fn single_reply_says_buy_the_dip_only_on_a_shown_loss() {
        let found = |name: Option<&str>, dp| Lookup {
            symbol: "NVDA".into(),
            name: name.map(Into::into),
            quote: Quote {
                price: 1234.5,
                change_percent: dp,
                change: None,
                open: None,
                high: None,
                low: None,
                previous_close: None,
            },
        };
        assert_eq!(
            single_reply(&found(Some("NVIDIA CORP"), 4.19)),
            msg::single("NVIDIA CORP (NVDA)", "1234,50", "+4,2%", false)
        );
        assert_eq!(
            single_reply(&found(None, -5.3)),
            msg::single("NVDA", "1234,50", "-5,3%", true)
        );
        // Rounds to +0,0%: not a dip.
        assert_eq!(
            single_reply(&found(None, -0.04)),
            msg::single("NVDA", "1234,50", "+0,0%", false)
        );
    }
}
