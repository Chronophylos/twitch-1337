//! Passive link corrections for Mydealz, Reddit share links and X/Twitter.
//!
//! Viewer messages are scanned for candidate links in order of appearance.
//! Mydealz links are resolved with a HEAD request and tracking parameters are
//! stripped; Reddit `/r/<sub>/s/<id>` share links are resolved to their
//! canonical permalink; public X/Twitter profile and status links are rewritten
//! locally to `xnotme.com`, with the `xnotme_referral` code as `?r=<code>`
//! unless it is empty. Everything is live-tunable via `link_correction`
//! settings; disabled kinds never occupy a candidate slot.

use std::{collections::HashSet, sync::Arc};

use reqwest::Client;
use tokio::sync::broadcast;
use tracing::{Instrument as _, debug, error};
use twitch_irc::{
    login::LoginCredentials, message::PrivmsgMessage, message::ServerMessage, transport::Transport,
};
use url::Url;

use crate::{
    lifecycle::Lifecycle,
    settings::{LinkCorrectionSettings, SettingsHandle},
    spoiler::url::{REDDIT_HOSTS, reddit_post},
    twitch::{ChatSender, handlers::Inbound},
};
use twitch_1337_outbound::SendTraced as _;

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    pub const MYDEALZ_PREFIX: &str = "🔗";
    pub const REDDIT_PREFIX: &str = "BRUH 👉";
    pub const X_PREFIX: &str = "🐦";

    pub fn correction(prefix: impl Display, url: impl Display) -> String {
        format!("{prefix} {url}")
    }
}

/// Mydealz hosts that carry real deal pages. All paths are eligible.
const MYDEALZ_HOSTS: &[&str] = &["mydealz.de", "www.mydealz.de"];

/// Public X/Twitter profile and status hosts. Mirrors, embeds and alternate
/// front-ends are ignored on purpose.
const X_HOSTS: &[&str] = &[
    "x.com",
    "www.x.com",
    "mobile.x.com",
    "twitter.com",
    "www.twitter.com",
    "mobile.twitter.com",
];

/// `x.com/<route>` paths that are not usernames.
const X_RESERVED: &[&str] = &[
    "about",
    "account",
    "accounts",
    "compose",
    "download",
    "explore",
    "follow",
    "followers",
    "following",
    "hashtag",
    "help",
    "home",
    "i",
    "intent",
    "jobs",
    "login",
    "logout",
    "messages",
    "notifications",
    "privacy",
    "search",
    "security",
    "settings",
    "share",
    "signup",
    "tos",
    "who_to_follow",
];

/// Trailing punctuation chat glues onto a link.
const TRAILING: &[char] = &[')', ']', '.', ',', '!', '?', '"', '\''];

/// Opening wrappers around a link (`(https://…)`, `"https://…"`).
const LEADING: &[char] = &['(', '[', '"', '\''];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CorrectionKind {
    Mydealz,
    Reddit,
    XTwitter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    kind: CorrectionKind,
    /// For X this is the already rewritten XNotMe target; for Reddit the
    /// canonicalized `www.reddit.com` share URL without query/fragment; for
    /// Mydealz the source minus fragment with the original query retained
    /// (so `clean_mydealz` can detect tracking-only changes on
    /// non-redirecting links). Mydealz dedupe keys are normalized separately
    /// by `mydealz_key`.
    url: Url,
}

fn is_mydealz(url: &Url) -> bool {
    url.scheme() == "https" && url.host_str().is_some_and(|h| MYDEALZ_HOSTS.contains(&h))
}

/// Drop `utm_*` params, keep everything else (a `?q=` search stays a search).
fn strip_tracking(url: &mut Url) {
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !k.starts_with("utm_"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
}

/// Mydealz candidate key: fragment gone, tracking stripped, host
/// canonicalized so equivalent links dedupe before the cap.
fn mydealz_key(url: &Url) -> Url {
    let mut key = url.clone();
    key.set_fragment(None);
    // A `mydealz.de` host is always a valid host name, so set_host only
    // fails on a cannot-be-a-base URL, which the accepted sources never are.
    if key.host_str() == Some("mydealz.de")
        && let Err(err) = key.set_host(Some("www.mydealz.de"))
    {
        debug!(%key, %err, "could not canonicalize mydealz host");
    }
    strip_tracking(&mut key);
    key
}

/// Path segments with trailing slashes trimmed. Empty interior segments are
/// invalid: `x.com//Alice` and `/r//rust/s/AbC1` are not canonical links.
fn path_segments(url: &Url) -> Option<Vec<&str>> {
    let mut segments: Vec<&str> = url.path_segments()?.collect();
    while segments.last() == Some(&"") {
        segments.pop();
    }
    (!segments.iter().any(|segment| segment.is_empty())).then_some(segments)
}

/// The X username rule: 1–15 ASCII alphanumerics/underscores, and never a
/// reserved route.
fn is_x_username(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 15
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !X_RESERVED.contains(&segment.to_ascii_lowercase().as_str())
}

/// X path whitelist: `/<user>`, `/<user>/status/<id>`, and either status form
/// plus `/photo/<n>` or `/video/<n>` with any positive decimal index (X
/// raised the photo cap from 4 to 20, and video has the same numbered
/// subpath). Returns the accepted path with trailing slashes trimmed, or
/// `None`.
fn x_path(url: &Url) -> Option<String> {
    let segments = path_segments(url)?;
    let positive_index =
        |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s != "0";
    let path = match segments.as_slice() {
        [user] if is_x_username(user) => format!("/{user}"),
        [user, "status", id]
            if is_x_username(user) && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) =>
        {
            format!("/{user}/status/{id}")
        }
        [user, "status", id, "photo", n]
            if is_x_username(user)
                && !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
                && positive_index(n) =>
        {
            format!("/{user}/status/{id}/photo/{n}")
        }
        [user, "status", id, "video", n]
            if is_x_username(user)
                && !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
                && positive_index(n) =>
        {
            format!("/{user}/status/{id}/video/{n}")
        }
        _ => return None,
    };
    Some(path)
}

/// Reddit share link: exactly `/r/<sub>/s/<id>` on one of the six canonical
/// Reddit hosts (never `redd.it`). Returns the canonicalized source:
/// `https://www.reddit.com/r/<sub>/s/<id>` with query and fragment dropped.
fn reddit_share(url: &Url) -> Option<Url> {
    let host = url.host_str()?;
    if !REDDIT_HOSTS.contains(&host) {
        return None;
    }
    let segments = path_segments(url)?;
    let [r, sub, s, id] = segments.as_slice() else {
        return None;
    };
    if *r != "r" || *s != "s" || sub.is_empty() || id.is_empty() {
        return None;
    }
    if !sub.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || !id.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return None;
    }
    Url::parse(&format!("https://www.reddit.com/r/{sub}/s/{id}")).ok()
}

/// Mydealz candidate: source minus fragment with query retained (so `clean`
/// can detect tracking-only changes on non-redirecting links).
fn mydealz_candidate(url: &Url) -> Option<Url> {
    let mut c = url.clone();
    c.set_fragment(None);
    if c.set_scheme("https").is_err() {
        return None;
    }
    Some(c)
}

/// One pass over a message's tokens, in order, collecting the first
/// `settings.max_links` enabled, deduplicated candidates.
fn candidates(text: &str, settings: &LinkCorrectionSettings) -> Vec<Candidate> {
    let mut seen: HashSet<Url> = HashSet::new();
    let mut out: Vec<Candidate> = Vec::new();
    for token in text.split_whitespace() {
        if out.len() == settings.max_links {
            break;
        }
        let trimmed = token.trim_start_matches(LEADING).trim_end_matches(TRAILING);
        let lower = trimmed.to_ascii_lowercase();
        let Some(url) = (if lower.starts_with("http://") || lower.starts_with("https://") {
            Url::parse(trimmed).ok()
        } else {
            // Bare links: only when the host itself is a supported source
            // and the token names something below it, otherwise arbitrary
            // bare domains would become URLs.
            let host = lower.split(['/', '?', '#']).next();
            let supported = host.is_some_and(|h| {
                (MYDEALZ_HOSTS.contains(&h) || REDDIT_HOSTS.contains(&h) || X_HOSTS.contains(&h))
                    && lower.contains('/')
            });
            if supported {
                Url::parse(&format!("https://{trimmed}")).ok()
            } else {
                None
            }
        }) else {
            continue;
        };
        let mut url = url;
        if url.scheme() == "http" && url.set_scheme("https").is_err() {
            continue;
        }
        if url.scheme() != "https" {
            continue;
        }
        let Some(host) = url.host_str() else {
            continue;
        };
        // userinfo on a source host is never a viewer link we correct.
        if !url.username().is_empty() || url.password().is_some() || url.port().is_some() {
            continue;
        }
        if MYDEALZ_HOSTS.contains(&host) {
            if !settings.mydealz {
                continue;
            }
            let key = mydealz_key(&url);
            if let Some(src) = mydealz_candidate(&url)
                && seen.insert(key)
            {
                out.push(Candidate {
                    kind: CorrectionKind::Mydealz,
                    url: src,
                });
            }
        } else if REDDIT_HOSTS.contains(&host) {
            if !settings.reddit {
                continue;
            }
            if let Some(share) = reddit_share(&url).filter(|s| seen.insert(s.clone())) {
                out.push(Candidate {
                    kind: CorrectionKind::Reddit,
                    url: share,
                });
            }
        } else if X_HOSTS.contains(&host) {
            if !settings.x_twitter {
                continue;
            }
            if let Some(path) = x_path(&url)
                && let Ok(mut target) = Url::parse(&format!("https://xnotme.com{path}"))
            {
                if !settings.xnotme_referral.is_empty() {
                    target
                        .query_pairs_mut()
                        .append_pair("r", &settings.xnotme_referral);
                }
                if seen.insert(target.clone()) {
                    out.push(Candidate {
                        kind: CorrectionKind::XTwitter,
                        url: target,
                    });
                }
            }
        }
    }
    out
}

/// Following redirects is how a share link resolves.
fn http_client() -> reqwest::Result<Client> {
    twitch_1337_outbound::client()
        .redirect(reqwest::redirect::Policy::default())
        .build()
}

/// Resolve redirects. `None` when the request failed or the response was not
/// a success; the final URL is returned otherwise. Never faults the task.
/// `None` also when shutdown starts first: the request timeout is longer than
/// the supervisor's drain window.
async fn head(http: &Client, url: &Url, lifecycle: &Lifecycle) -> Option<Url> {
    let response = tokio::select! {
        biased;
        _ = lifecycle.wait_for_cancellation() => return None,
        response = http.head(url.clone()).send_traced_dynamic() => response,
    };
    match response {
        Ok(response) => {
            if response.status().is_success() {
                Some(response.url().clone())
            } else {
                debug!(%url, status = %response.status(), "link did not resolve");
                None
            }
        }
        Err(err) => {
            debug!(%url, ?err, "HEAD request failed");
            None
        }
    }
}

/// Pure Mydealz post-resolution: a recognized Mydealz final host, HTTPS, no
/// fragment, no tracking parameters, and something actually changed versus
/// the normalized source. `None` otherwise.
fn clean_mydealz(source: &Url, resolved: &Url) -> Option<Url> {
    if !is_mydealz(resolved) {
        debug!(%source, %resolved, "mydealz link redirected off-site, not posting");
        return None;
    }
    let mut cleaned = resolved.clone();
    cleaned.set_fragment(None);
    strip_tracking(&mut cleaned);
    (mydealz_key(&cleaned) != mydealz_key(source)).then_some(cleaned)
}

/// Reddit post-resolution: only a canonical post permalink survives. Uses the
/// spoiler URL validator, so login walls, redd.it and non-post paths all
/// return `None`.
fn canonical_reddit(resolved: &Url) -> Option<Url> {
    reddit_post(resolved)?.permalink
}

pub async fn run_link_correction_handler<T, L>(
    mut broadcast_rx: broadcast::Receiver<Inbound>,
    sender: Arc<ChatSender<T, L>>,
    channel: String,
    settings: SettingsHandle,
    lifecycle: Lifecycle,
) where
    T: Transport,
    L: LoginCredentials,
{
    let http = match http_client() {
        Ok(c) => c,
        // Optional client construction is an owned task failure, not a reason
        // to park forever under a live supervisor.
        Err(error) => {
            error!(
                ?error,
                "link correction http client build failed, handler exiting"
            );
            return;
        }
    };
    loop {
        let inbound = tokio::select! {
            biased;
            _ = lifecycle.wait_for_cancellation() => return,
            result = broadcast_rx.recv() => match result {
                Ok(inbound) => inbound,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    crate::util::observability::metrics::broadcast_lagged("link_correction", skipped);
                    continue;
                }
                Err(_) => return,
            },
        };
        let ServerMessage::Privmsg(p) = &inbound.msg else {
            continue;
        };
        if p.channel_login != channel || !inbound.origin().await.triggers_link_correction() {
            continue;
        }
        let snapshot = settings.load();
        let found = candidates(&p.message_text, &snapshot.link_correction);
        if found.is_empty() {
            continue;
        }
        handle_message(&http, &sender, p, found, &lifecycle)
            .instrument(inbound.handler_span("link_correction"))
            .await;
    }
}

/// First-occurrence decision for a resolved result. Two different candidates
/// that resolve to the same final URL (two Reddit share links onto one post,
/// equivalent Mydealz redirects) produce exactly one reply. The key matches
/// the candidate-key normalization for Mydealz so a redirect to the source
/// host's canonical form collapses with the source itself.
fn new_result(
    emitted: &mut HashSet<Url>,
    kind: CorrectionKind,
    result: Url,
) -> Option<(&'static str, Url)> {
    let key = match kind {
        CorrectionKind::Mydealz => mydealz_key(&result),
        _ => result.clone(),
    };
    let prefix = match kind {
        CorrectionKind::Mydealz => msg::MYDEALZ_PREFIX,
        CorrectionKind::Reddit => msg::REDDIT_PREFIX,
        CorrectionKind::XTwitter => msg::X_PREFIX,
    };
    emitted.insert(key).then_some((prefix, result))
}

async fn handle_message<T, L>(
    http: &Client,
    sender: &ChatSender<T, L>,
    p: &PrivmsgMessage,
    candidates: Vec<Candidate>,
    lifecycle: &Lifecycle,
) where
    T: Transport,
    L: LoginCredentials,
{
    let mut emitted: HashSet<Url> = HashSet::new();
    for candidate in candidates {
        let result = match candidate.kind {
            CorrectionKind::XTwitter => Some(candidate.url.clone()),
            CorrectionKind::Mydealz => head(http, &candidate.url, lifecycle)
                .await
                .and_then(|resolved| clean_mydealz(&candidate.url, &resolved)),
            CorrectionKind::Reddit => head(http, &candidate.url, lifecycle)
                .await
                .and_then(|resolved| canonical_reddit(&resolved)),
        };
        match result {
            Some(url) => {
                if let Some((prefix, url)) = new_result(&mut emitted, candidate.kind, url) {
                    sender.reply(p, msg::correction(prefix, url)).await;
                }
            }
            None => debug!(url = %candidate.url, "nothing to correct"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> LinkCorrectionSettings {
        LinkCorrectionSettings {
            xnotme_referral: String::new(),
            ..Default::default()
        }
    }

    fn kinds(text: &str, s: &LinkCorrectionSettings) -> Vec<(CorrectionKind, String)> {
        candidates(text, s)
            .into_iter()
            .map(|c| (c.kind, c.url.to_string()))
            .collect()
    }

    #[test]
    fn candidates_are_the_correctable_links() {
        use CorrectionKind::{Mydealz, Reddit, XTwitter};
        type Case = (
            &'static str,
            &'static str,
            &'static [(CorrectionKind, &'static str)],
        );
        let cases: &[Case] = &[
            (
                "mydealz, absolute and bare",
                "schau mal https://www.mydealz.de/share-deal-from-app/2834021 und mydealz.de/deals/foo",
                &[
                    (
                        Mydealz,
                        "https://www.mydealz.de/share-deal-from-app/2834021",
                    ),
                    (Mydealz, "https://mydealz.de/deals/foo"),
                ],
            ),
            (
                "bare host without a path, lookalike host",
                "mydealz.de https://evil-mydealz.de/deals/x",
                &[],
            ),
            (
                "bare non-source domains are never treated as URLs",
                "example.com/deals/x",
                &[],
            ),
            (
                "punctuation around the link",
                "(https://www.mydealz.de/deals/a).",
                &[(Mydealz, "https://www.mydealz.de/deals/a")],
            ),
            (
                "http becomes https",
                "http://www.mydealz.de/deals/a",
                &[(Mydealz, "https://www.mydealz.de/deals/a")],
            ),
            (
                "mydealz drops the fragment and keeps the query",
                "https://mydealz.de/deals/a?utm_source=x&page=2#frag",
                &[(Mydealz, "https://mydealz.de/deals/a?utm_source=x&page=2")],
            ),
            (
                "one reddit share link on two hosts",
                "https://old.reddit.com/r/rust/s/AbC1 https://np.reddit.com/r/rust/s/AbC1",
                &[(Reddit, "https://www.reddit.com/r/rust/s/AbC1")],
            ),
            (
                "x profile",
                "x.com/Alice",
                &[(XTwitter, "https://xnotme.com/Alice")],
            ),
            (
                "x mobile host",
                "http://mobile.x.com/Bob",
                &[(XTwitter, "https://xnotme.com/Bob")],
            ),
            (
                "twitter mobile host with a photo",
                "https://mobile.twitter.com/Bob/status/123/photo/2",
                &[(XTwitter, "https://xnotme.com/Bob/status/123/photo/2")],
            ),
            // X raised the photo cap from 4 to 20; any positive index is kept.
            (
                "x photo 20",
                "x.com/Alice/status/123/photo/20",
                &[(XTwitter, "https://xnotme.com/Alice/status/123/photo/20")],
            ),
            (
                "twitter video",
                "twitter.com/Alice/status/123/video/3",
                &[(XTwitter, "https://xnotme.com/Alice/status/123/video/3")],
            ),
            ("x reserved: home", "x.com/home", &[]),
            ("x reserved: search", "x.com/search?q=a", &[]),
            ("x reserved: i", "x.com/i/flow/login", &[]),
            ("x photo 0", "x.com/Alice/status/123/photo/0", &[]),
            ("x photo junk", "x.com/Alice/status/123/photo/abc", &[]),
            ("x video empty", "x.com/Alice/status/123/video/", &[]),
            ("x video 0", "x.com/Alice/status/123/video/0", &[]),
            ("x status junk", "x.com/Alice/status/abc", &[]),
            ("x empty first segment", "x.com//Alice", &[]),
            ("x empty inner segments", "x.com/Alice//status//123", &[]),
            ("x name too long", "x.com/thisusernameiswaytoolongforx", &[]),
            ("already fxtwitter", "fxtwitter.com/Alice", &[]),
            ("already vxtwitter", "vxtwitter.com/Alice", &[]),
            ("already xnotme", "xnotme.com/Alice", &[]),
            (
                "mixed kinds in order, a repeated link counts once against the cap",
                "(x.com/Alice/status/123/photo/1), https://twitter.com/Alice/status/123/photo/1 https://www.reddit.com/r/rust/s/AbC,",
                &[
                    (XTwitter, "https://xnotme.com/Alice/status/123/photo/1"),
                    (Reddit, "https://www.reddit.com/r/rust/s/AbC"),
                ],
            ),
        ];
        let mut s = settings();
        s.max_links = 2;
        for (label, text, expected) in cases {
            let expected: Vec<_> = expected
                .iter()
                .map(|(kind, url)| (*kind, (*url).to_owned()))
                .collect();
            assert_eq!(kinds(text, &s), expected, "{label}: {text}");
        }
    }

    #[test]
    fn referral_code_replaces_the_query_of_x_links_only() {
        use CorrectionKind::{Reddit, XTwitter};
        let mut s = settings();
        s.xnotme_referral = "ab-C_1".into();
        s.max_links = 3;
        assert_eq!(
            kinds(
                "x.com/Alice?r=other https://twitter.com/Alice reddit.com/r/rust/s/AbC \
                 x.com/Alice/status/123?s=20 x.com/Bob",
                &s
            ),
            [
                (XTwitter, "https://xnotme.com/Alice?r=ab-C_1".to_owned()),
                (Reddit, "https://www.reddit.com/r/rust/s/AbC".to_owned()),
                (
                    XTwitter,
                    "https://xnotme.com/Alice/status/123?r=ab-C_1".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn reddit_share_links_only() {
        let s = settings();
        let found = kinds("https://old.reddit.com/r/rust/s/AbC1", &s);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, "https://www.reddit.com/r/rust/s/AbC1");

        // redd.it and non-share paths are never candidates
        assert!(kinds("https://redd.it/1abc", &s).is_empty());
        assert!(kinds("https://www.reddit.com/r/rust/comments/1abc/title/", &s).is_empty());
        // trailing slash, extra segment, junk id rejected
        assert!(kinds("https://www.reddit.com/r/rust/s/AbC1/x", &s).is_empty());
        assert!(kinds("https://www.reddit.com/r/rust/s/Ab_C1!", &s).is_empty());
        // empty interior segments are not collapsed into a valid share path
        assert!(kinds("https://www.reddit.com/r//rust/s/AbC1", &s).is_empty());
        assert!(kinds("https://www.reddit.com/r/rust/s//AbC1", &s).is_empty());
        // trailing slash is fine
        assert_eq!(kinds("https://www.reddit.com/r/rust/s/AbC1/", &s).len(), 1);
        // password-only userinfo is credentials too
        assert!(kinds("https://:secret@www.mydealz.de/deals/a", &s).is_empty());
        assert!(kinds("https://user:pw@x.com/Alice", &s).is_empty());
    }

    #[test]
    fn toggles_disable_each_kind_independently() {
        let mut s = settings();
        s.mydealz = false;
        assert!(kinds("https://www.mydealz.de/deals/a", &s).is_empty());
        assert_eq!(kinds("x.com/Alice", &s).len(), 1);
        s.x_twitter = false;
        assert!(kinds("x.com/Alice", &s).is_empty());
        assert_eq!(kinds("https://www.reddit.com/r/rust/s/AbC1", &s).len(), 1);
        s.reddit = false;
        assert!(kinds("https://www.reddit.com/r/rust/s/AbC1", &s).is_empty());
    }

    #[test]
    fn mydealz_clean_rejects_off_site_and_no_change() {
        let source = Url::parse("https://www.mydealz.de/deals/a?utm_source=x").unwrap();
        // off-site redirect
        let off_site = Url::parse("https://evil.example/steal").unwrap();
        assert!(clean_mydealz(&source, &off_site).is_none());
        // redirect back to the same (tracking-stripped) page = nothing changed
        let same = Url::parse("https://www.mydealz.de/deals/a").unwrap();
        assert!(clean_mydealz(&source, &same).is_none());
        // real change: redirect to a canonical deal page
        let canonical =
            Url::parse("https://mydealz.de/deals/canonical?utm_campaign=z#frag").unwrap();
        let cleaned = clean_mydealz(&source, &canonical).expect("cleaned");
        assert_eq!(cleaned.as_str(), "https://mydealz.de/deals/canonical");

        // bare-host source redirecting to the bare host unchanged: the
        // comparison must be on normalized keys, not raw host forms.
        let bare = Url::parse("https://mydealz.de/deals/a").unwrap();
        assert!(clean_mydealz(&bare, &bare).is_none());
        let www = Url::parse("https://www.mydealz.de/deals/a").unwrap();
        assert!(clean_mydealz(&bare, &www).is_none());
    }

    #[test]
    fn canonical_reddit_validates_via_spoiler() {
        let resolved =
            Url::parse("https://old.reddit.com/r/rust/comments/1abc/title/?utm=1#fragment")
                .unwrap();
        let canonical = canonical_reddit(&resolved).expect("canonical");
        assert_eq!(
            canonical.as_str(),
            "https://www.reddit.com/r/rust/comments/1abc/"
        );

        // login wall and non-post paths are rejected
        assert!(canonical_reddit(&Url::parse("https://www.reddit.com/login").unwrap()).is_none());
        assert!(canonical_reddit(&Url::parse("https://www.reddit.com/r/rust/").unwrap()).is_none());
        // redd.it and no-subreddit targets cannot yield a canonical permalink
        assert!(canonical_reddit(&Url::parse("https://redd.it/1abc").unwrap()).is_none());
        assert!(
            canonical_reddit(&Url::parse("https://www.reddit.com/comments/1abc").unwrap())
                .is_none()
        );
    }

    /// Two distinct share links resolving to the same canonical post emit
    /// exactly one reply.
    #[test]
    fn two_links_resolving_to_one_post_emit_once() {
        let canonical = Url::parse("https://www.reddit.com/r/rust/comments/1abc/").unwrap();
        let mut emitted: HashSet<Url> = HashSet::new();
        assert_eq!(
            new_result(&mut emitted, CorrectionKind::Reddit, canonical.clone()),
            Some((msg::REDDIT_PREFIX, canonical.clone()))
        );
        assert_eq!(
            new_result(&mut emitted, CorrectionKind::Reddit, canonical),
            None
        );

        // Mydealz results dedupe on the normalized key (host, tracking).
        let bare = Url::parse("https://mydealz.de/deals/a").unwrap();
        let www = Url::parse("https://www.mydealz.de/deals/a?utm_source=x").unwrap();
        assert!(new_result(&mut emitted, CorrectionKind::Mydealz, bare).is_some());
        assert_eq!(new_result(&mut emitted, CorrectionKind::Mydealz, www), None);
    }

    #[tokio::test]
    async fn head_follows_local_redirect() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        crate::util::install_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(method("HEAD"))
            .and(path("/final"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(method("HEAD"))
            .and(path("/redirect"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/final", server.uri())),
            )
            .mount(&server)
            .await;

        let http = http_client().unwrap();
        let target = Url::parse(&format!("{}/redirect", server.uri())).unwrap();
        let resolved = head(&http, &target, &Lifecycle::new())
            .await
            .expect("final url");
        assert_eq!(resolved.path(), "/final");
    }

    #[tokio::test]
    async fn shutdown_drops_a_stalled_head_request() {
        use std::time::Duration;

        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        crate::util::install_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(600)))
            .mount(&server)
            .await;
        let http = http_client().unwrap();
        let target = Url::parse(&server.uri()).unwrap();
        let lifecycle = Lifecycle::new();
        let stop = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            lifecycle.request_graceful_stop();
        };

        let (resolved, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(head(&http, &target, &lifecycle), stop)
        })
        .await
        .expect("HEAD request outlived shutdown");
        assert!(resolved.is_none());
    }

    #[tokio::test]
    async fn head_returns_none_on_404() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        crate::util::install_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(method("HEAD"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let http = http_client().unwrap();
        let target = Url::parse(&server.uri()).unwrap();
        assert!(head(&http, &target, &Lifecycle::new()).await.is_none());
    }
}
