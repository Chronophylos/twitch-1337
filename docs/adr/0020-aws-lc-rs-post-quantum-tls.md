---
status: accepted
date: 2026-12-03
summary: rustls on aws-lc-rs, hybrid post-quantum key exchange first, ring banned
supersedes: [ADR-0007]
relates: ["#845", ADR-0016]
---

# ADR-0020: aws-lc-rs rustls with hybrid post-quantum key exchange

## Context

On 2026-12-02 CISA, NSA and ONCD published a
[joint statement](https://www.cisa.gov/news-events/news/joint-statement-recent-advances-cryptographic-and-cybersecurity-capabilities).
It says frontier AI labs have disclosed discoveries that "impact the security of
some cryptography currently in use", that this is not an immediate threat, and
that the post-quantum transition (EO 14412) is being accelerated. It names no
algorithm. The risk that matters to us is harvest-now-decrypt-later:
traffic recorded today (LLM prompts carrying chat and memory content, Twitch
OAuth refresh tokens) could be decrypted later if classical ECDH falls.

Under ADR-0007 every TLS client offers only X25519, P-256 and P-384. ring has
no ML-KEM, and rustls ships post-quantum key exchange (`X25519MLKEM768`) only
in its aws-lc-rs provider. On ring, the only way to get post-quantum key
exchange is a hand-written `SupportedKxGroup` around a pure-Rust ML-KEM, which
would be unaudited crypto glue.

Measured in #845: 32 of the 46 upstream hosts we call already negotiate
`X25519MLKEM768`, including Helix, Twitch OAuth, EventSub, OpenAI, OpenRouter,
Parallel and Langfuse. Twitch IRC (`irc.chat.twitch.tv:6697` and `irc-ws`)
speaks TLS 1.2 with P-256 only. GitHub negotiates X25519 only.

ADR-0007's main objection to aws-lc was its CMake/C build on the musl
`FROM scratch` image. aws-lc-sys now builds with the `cc` crate and ships
pregenerated bindings, so the builder needs only the clang and musl-tools it
already has.

See also: [`install_crypto_provider`](../../crates/core/src/util/mod.rs).

## Decision

1. **Crypto provider:** rustls with **aws-lc-rs only**. Workspace pin:
   `rustls = { default-features = false, features = ["aws_lc_rs", "prefer-post-quantum", "tls12"] }`.
   `prefer-post-quantum` offers `X25519MLKEM768` first, then X25519, P-256 and
   P-384. `tls12` is explicit because Twitch IRC is TLS 1.2 only.
2. **One installer:** `install_crypto_provider()` installs
   `rustls::crypto::aws_lc_rs::default_provider()`. reqwest keeps
   `rustls-no-provider`, so reqwest, tokio-tungstenite and twitch-irc all
   use the process default and switch together.
3. **Ban ring:** the deny ban moves from `aws-lc-sys` to `ring`. CI's
   `cargo deny` enforces it across all targets, features and dev-deps, so no
   separate `just` check exists. The GitHub App JWT (RS256) moves from
   `ring::signature` to `aws_lc_rs::signature`, which has the same API.
4. **IRC:** `twitch-irc` must not pin a provider. The fork's
   "switch TLS to ring" commit is dropped, since upstream's defaults
   (`tokio-rustls` and `reqwest/rustls`) already resolve to aws-lc-rs, and its
   `ClientConfig::builder()` uses the process default. The fork stays only for
   the jiff and token-refresh patches until those land upstream.
5. **Security-update path:** an advisory in rustls, aws-lc-rs or aws-lc-sys
   may bypass the 7-day publish-age cooldown for those crates only:
   `cargo update -p <crate> --config 'registry.global-min-publish-age="0 days"'`,
   named in the PR body.
6. **Trust store (#853):** every TLS client loads roots from the OS bundle,
   none compiles in `webpki-roots`. reqwest verifies through
   `rustls-platform-verifier`; twitch-irc uses its `*-rustls-native-roots`
   features and tokio-tungstenite `rustls-tls-native-roots`. The image ships
   Debian's `ca-certificates` bundle at `/etc/ssl/certs/ca-certificates.crt`,
   and `SSL_CERT_FILE` overrides it for all clients at once, e.g. for a
   private-CA LLM endpoint. No revocation checking: rustls on Linux has none,
   and a CRL fetcher is not worth its failure modes for a bot.

## Consequences

- **+** Hybrid post-quantum key exchange on every upstream that supports it,
  with no per-client code. Servers without it fall back to X25519 or P-256,
  exactly as today.
- **+** Still one provider: ring leaves the graph and the ban keeps it out.
- **+** The twitch-irc fork shrinks by one patch and moves closer to upstream.
- **−** aws-lc-sys is a C build compiled on every cold dependency cache, and
  the image grows from 39.4 MB to 41.6 MB (measured in #845 with ring still in
  the graph, so this is an upper bound).
- **+** One set of roots: a CA distrust lands on IRC, WebSockets and HTTP
  together, and `webpki-roots` leaves the graph.
- **−** Root freshness rides on the builder image: the bundle updates only when
  Dependabot bumps the cargo-chef base digest. A missing or unreadable bundle
  fails TLS at startup instead of falling back to compiled-in roots.
- **−** Out of our hands: Twitch IRC stays on classical P-256, and GitHub and a
  few feed APIs stay on X25519, until those services upgrade. WebPKI certificate
  signatures and the GitHub RS256 JWT remain classical. Those are
  authentication, not recorded-traffic confidentiality, so
  harvest-now-decrypt-later does not apply to them.
- **−** New dependencies that bring their own provider must use the aws-lc-rs
  one or be feature-gated. The `ring` ban is the safety net.

## Amendments

- 2026-12-03 (#853): decision 6, one trust store from the image's CA bundle; decision 3, the `cargo deny` ban alone keeps ring out (`just check-no-ring` dropped).
