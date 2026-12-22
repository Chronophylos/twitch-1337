//! `!servers [name]`: online game servers on the homelab AMP panel.

use std::sync::Arc;

use async_trait::async_trait;
use eyre::Result;
use twitch_irc::{login::LoginCredentials, transport::Transport};

use super::{
    Command, CommandContext, ExecutionClass,
    reply_emotes::{ReplyEmoteCategory, cooldown_reply, error_reply},
    servers_cooldown_duration,
};
use crate::{
    amp::{AmpClient, AmpDetails, AmpError, AmpServer},
    cooldown::PerUserCooldown,
    settings::SettingsHandle,
    twitch::announce::format_uptime,
    util::truncate_response,
};

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    pub const NOT_FOUND: &str = "Kein Server gefunden";
    pub const NONE_ONLINE: &str = "Kein Server online";
    pub const AMP_AUTH: &str = "AMP-Login fehlgeschlagen";
    pub const AMP_PERMISSION: &str = "AMP-Rechte fehlen";
    pub const AMP_UNAVAILABLE: &str = "AMP gerade nicht erreichbar";

    pub fn online(list: impl Display) -> String {
        format!("Online: {list}")
    }
    pub fn offline(name: impl Display) -> String {
        format!("{name} ist offline")
    }
    pub fn offline_at(name: impl Display, address: impl Display) -> String {
        format!("{name} ist offline · {address}")
    }
    /// `name [module] online seit <uptime>`; module and uptime optional.
    pub fn running(
        name: impl Display,
        module: Option<impl Display>,
        uptime: Option<impl Display>,
    ) -> String {
        let module = module.map(|m| format!(" [{m}]")).unwrap_or_default();
        let since = uptime.map(|u| format!(" seit {u}")).unwrap_or_default();
        format!("{name}{module} online{since}")
    }
    pub fn player_count(n: impl Display, max: impl Display) -> String {
        format!("{n}/{max} Spieler")
    }
    pub fn ram(n: impl Display, max: impl Display) -> String {
        format!("RAM {n}/{max} MB")
    }
    pub fn players(names: impl Display) -> String {
        format!("Spieler: {names}")
    }
    pub fn many(names: impl Display) -> String {
        format!("Mehrere Treffer: {names}")
    }
}

const MAX_REPLY_CHARS: usize = 480;
/// Details (uptime, names) are a bonus; never hold the reply hostage for them.
const DETAILS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub struct ServersCommand {
    amp: Arc<AmpClient>,
    cooldown: PerUserCooldown,
    details_timeout: std::time::Duration,
}

impl ServersCommand {
    pub fn new(amp: Arc<AmpClient>, settings: SettingsHandle) -> Self {
        Self {
            amp,
            cooldown: PerUserCooldown::live(settings, servers_cooldown_duration),
            details_timeout: DETAILS_TIMEOUT,
        }
    }

    /// Reply text, whether it costs the viewer their cooldown, and its error
    /// category. A "be more specific" or "not found" answer is free so the
    /// retry goes through.
    async fn categorized_reply(&self, query: &str) -> (String, bool, Option<ReplyEmoteCategory>) {
        let servers = match self.amp.servers().await {
            Ok(s) => s,
            Err(e) => {
                return (
                    amp_error_reply(e).to_owned(),
                    true,
                    Some(ReplyEmoteCategory::Failure),
                );
            }
        };
        // Invisible chars (Chatterino's U+E0000 dedupe) normalize to empty.
        if normalize(query).is_empty() {
            return (list_reply(&servers), true, None);
        }
        match pick_server(&servers, query) {
            Pick::None => (
                msg::NOT_FOUND.to_owned(),
                false,
                Some(ReplyEmoteCategory::Invalid),
            ),
            Pick::Many(m) => (many_reply(&m), false, Some(ReplyEmoteCategory::Invalid)),
            Pick::One(s) if !s.running => (detail_reply(s, None), true, None),
            Pick::One(s) => {
                let details =
                    match tokio::time::timeout(self.details_timeout, self.amp.details(&s.id)).await
                    {
                        Ok(Ok(d)) => Some(d),
                        Ok(Err(error)) => {
                            tracing::warn!(?error, server = %s.name, "amp details failed");
                            None
                        }
                        Err(_) => {
                            tracing::warn!(server = %s.name, "amp details timed out");
                            None
                        }
                    };
                (detail_reply(s, details.as_ref()), true, None)
            }
        }
    }

    #[cfg(test)]
    async fn reply_for(&self, query: &str) -> (String, bool) {
        let (reply, charged, _) = self.categorized_reply(query).await;
        (reply, charged)
    }
}

#[async_trait]
impl<T, L> Command<T, L> for ServersCommand
where
    T: Transport,
    L: LoginCredentials,
{
    fn id(&self) -> &'static str {
        "servers"
    }

    fn name(&self) -> &str {
        "!servers"
    }

    fn description(&self) -> &str {
        "Gameserver auf dem AMP-Panel"
    }

    fn usage(&self) -> &str {
        "!servers [name]"
    }

    fn execution_policy(&self) -> ExecutionClass {
        ExecutionClass::Background
    }

    async fn execute(&self, ctx: CommandContext<T, L>) -> Result<()> {
        ctx.cancellation.check()?;
        let user = &ctx.privmsg.sender.login;
        // Charge before the AMP request so concurrent invocations can't all
        // slip past; a free answer (ambiguous, not found) refunds it.
        let stamp = match self.cooldown.try_acquire(user).await {
            Ok(stamp) => stamp,
            Err(remaining) => {
                ctx.sender
                    .reply(&ctx.privmsg, cooldown_reply(&ctx.settings, remaining))
                    .await;
                return Ok(());
            }
        };
        let query = ctx.args.join(" ");
        let (reply, charged, category) = ctx
            .cancellation
            .race(self.categorized_reply(query.trim()))
            .await?;
        if !charged {
            self.cooldown.refund(user, stamp).await;
        }
        ctx.cancellation.check()?;
        let reply = match category {
            Some(category) => error_reply(&ctx.settings, category, reply),
            None => reply,
        };
        ctx.sender.reply(&ctx.privmsg, reply).await;
        Ok(())
    }
}

#[derive(Debug)]
enum Pick<'a> {
    One(&'a AmpServer),
    Many(Vec<&'a AmpServer>),
    None,
}

/// Lowercase, alphanumerics only: "GregTech: New Horizon" → "gregtechnewhorizon".
fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Exact match on display or instance name wins; else substring on either.
fn pick_server<'a>(servers: &'a [AmpServer], query: &str) -> Pick<'a> {
    let q = normalize(query);
    if q.is_empty() {
        return Pick::None;
    }
    let names = |s: &AmpServer| [normalize(&s.name), normalize(&s.instance_name)];
    let exact: Vec<_> = servers.iter().filter(|s| names(s).contains(&q)).collect();
    let hits = if exact.is_empty() {
        servers
            .iter()
            .filter(|s| names(s).iter().any(|n| n.contains(&q)))
            .collect()
    } else {
        exact
    };
    match hits.as_slice() {
        [] => Pick::None,
        [one] => Pick::One(one),
        _ => Pick::Many(hits),
    }
}

fn port(address: &str) -> Option<&str> {
    address.rsplit_once(':').map(|(_, p)| p)
}

fn list_reply(servers: &[AmpServer]) -> String {
    let online: Vec<String> = servers
        .iter()
        .filter(|s| s.running)
        .map(|s| {
            let parts: Vec<String> = [
                s.players.map(|(n, max)| format!("{n}/{max}")),
                s.address.as_deref().and_then(port).map(|p| format!(":{p}")),
            ]
            .into_iter()
            .flatten()
            .collect();
            if parts.is_empty() {
                s.name.clone()
            } else {
                format!("{} ({})", s.name, parts.join(", "))
            }
        })
        .collect();
    if online.is_empty() {
        return msg::NONE_ONLINE.to_owned();
    }
    truncate_response(&msg::online(online.join(" · ")), MAX_REPLY_CHARS)
}

fn detail_reply(s: &AmpServer, details: Option<&AmpDetails>) -> String {
    if !s.running {
        return match &s.address {
            Some(a) => msg::offline_at(&s.name, a),
            None => msg::offline(&s.name),
        };
    }
    // Generic modules (Arma, Vintage Story) all say "GenericModule"; noise.
    let module = (s.module != "GenericModule" && !s.module.is_empty()).then_some(&s.module);
    let uptime = details.and_then(|d| d.uptime).map(format_uptime);
    let head = msg::running(&s.name, module, uptime);
    let players = details
        .filter(|d| !d.players.is_empty())
        .map(|d| msg::players(d.players.join(", ")));
    let parts: Vec<String> = [
        Some(head),
        s.players.map(|(n, max)| msg::player_count(n, max)),
        s.memory_mb.map(|(n, max)| msg::ram(n, max)),
        s.address.clone(),
        players,
    ]
    .into_iter()
    .flatten()
    .collect();
    truncate_response(&parts.join(" · "), MAX_REPLY_CHARS)
}

fn many_reply(hits: &[&AmpServer]) -> String {
    let names: Vec<&str> = hits.iter().map(|s| s.name.as_str()).collect();
    truncate_response(&msg::many(names.join(", ")), MAX_REPLY_CHARS)
}

fn amp_error_reply(e: AmpError) -> &'static str {
    match e {
        AmpError::Auth => msg::AMP_AUTH,
        AmpError::Permission => msg::AMP_PERMISSION,
        AmpError::Unavailable => msg::AMP_UNAVAILABLE,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn server(name: &str, instance: &str, running: bool, addr: &str) -> AmpServer {
        AmpServer {
            id: format!("id-{instance}"),
            name: name.to_owned(),
            instance_name: instance.to_owned(),
            module: "Minecraft".to_owned(),
            running,
            players: running.then_some((0, 20)),
            memory_mb: running.then_some((9496, 10240)),
            address: Some(addr.to_owned()),
        }
    }

    fn fleet() -> Vec<AmpServer> {
        vec![
            server(
                "GregTech: New Horizon",
                "GregTechNewHorizon01",
                true,
                "192.0.2.10:25566",
            ),
            server("Vintage Story", "VintageStory01", false, "192.0.2.10:42422"),
            server(
                "Vintage Story Forever World",
                "VintageStoryForeverWorld01",
                false,
                "192.0.2.10:42420",
            ),
            server("ArmaReforger", "ArmaReforger01", false, "192.0.2.10:2001"),
            server(
                "Minecraft Vanilla 2025",
                "MinecraftVanilla202501",
                false,
                "192.0.2.10:25565",
            ),
        ]
    }

    fn one(p: Pick<'_>) -> &str {
        match p {
            Pick::One(s) => &s.name,
            other => panic!("expected One, got {other:?}"),
        }
    }

    #[test]
    fn pick_server_matches_exact_then_normalized_substring() {
        let f = fleet();
        assert_eq!(one(pick_server(&f, "vintage story")), "Vintage Story");
        for q in [
            "gregtech",
            "new horizon",
            "GregTechNewHorizon",
            "gregtechnewhorizon01",
        ] {
            assert_eq!(
                one(pick_server(&f, q)),
                "GregTech: New Horizon",
                "query {q}"
            );
        }
        assert!(matches!(pick_server(&f, "vintage"), Pick::Many(m) if m.len() == 2));
        assert!(matches!(pick_server(&f, "zelda"), Pick::None));
        assert!(matches!(pick_server(&f, ":"), Pick::None));
    }

    #[test]
    fn list_reply_formats_online() {
        assert_eq!(
            list_reply(&fleet()),
            msg::online("GregTech: New Horizon (0/20, :25566)")
        );
    }

    #[test]
    fn list_reply_omits_missing_pieces() {
        let mut s = server("Bare", "Bare01", true, "x");
        s.players = None;
        s.address = None;
        let mut t = server("Portonly", "P01", true, "1.2.3.4:7777");
        t.players = None;
        assert_eq!(list_reply(&[s, t]), msg::online("Bare · Portonly (:7777)"));
    }

    #[test]
    fn list_reply_truncates() {
        let many: Vec<_> = (0..30)
            .map(|i| {
                server(
                    &format!("A very long server name number {i}"),
                    "x",
                    true,
                    "h:1",
                )
            })
            .collect();
        let reply = list_reply(&many);
        assert!(
            reply.chars().count() <= 480,
            "{} chars",
            reply.chars().count()
        );
        assert!(reply.ends_with("..."), "{reply}");
    }

    #[test]
    fn detail_reply_running_with_players() {
        let s = &fleet()[0];
        let d = AmpDetails {
            uptime: Some(Duration::from_secs(((5 * 24 + 23) * 60 + 48) * 60 + 43)),
            players: vec!["Alex".to_owned(), "Steve".to_owned()],
        };
        assert_eq!(
            detail_reply(s, Some(&d)),
            [
                msg::running(
                    "GregTech: New Horizon",
                    Some("Minecraft"),
                    Some("5d 23h 48m")
                ),
                msg::player_count(0, 20),
                msg::ram(9496, 10240),
                "192.0.2.10:25566".to_owned(),
                msg::players("Alex, Steve"),
            ]
            .join(" · ")
        );
    }

    #[test]
    fn detail_reply_hides_generic_module() {
        let mut s = fleet()[0].clone();
        s.module = "GenericModule".to_owned();
        let head = msg::running("GregTech: New Horizon", None::<&str>, None::<&str>);
        assert!(detail_reply(&s, None).starts_with(&format!("{head} · ")));
    }

    mod live {
        use secrecy::SecretString;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        use super::*;

        const INSTANCES: &str = include_str!("../amp/fixtures/get_instances.json");

        fn json(body: &str) -> ResponseTemplate {
            ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "application/json")
        }

        async fn amp_with_instances() -> MockServer {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/API/Core/Login"))
                .respond_with(json(r#"{"success":true,"sessionID":"s1"}"#))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/API/ADSModule/GetInstances"))
                .respond_with(json(INSTANCES))
                .mount(&server)
                .await;
            server
        }

        fn command(server: &MockServer, details_timeout: Duration) -> ServersCommand {
            crate::install_crypto_provider();
            let amp = AmpClient::with_http(
                twitch_1337_outbound::client().build().unwrap(),
                server.uri(),
                "bot".to_owned(),
                SecretString::new("pw".into()),
            );
            let mut cmd = ServersCommand::new(
                Arc::new(amp),
                crate::settings::SettingsHandle::from_settings(
                    crate::settings::Settings::compiled_defaults(),
                ),
            );
            cmd.details_timeout = details_timeout;
            cmd
        }

        #[tokio::test]
        async fn invisible_query_shows_the_list() {
            let server = amp_with_instances().await;
            let cmd = command(&server, Duration::from_secs(5));
            // Chatterino's duplicate-message bypass appends U+E0000.
            let (reply, charged) = cmd.reply_for("\u{E0000}").await;
            assert!(reply.starts_with(&msg::online("")), "{reply}");
            assert!(charged);
        }

        #[tokio::test]
        async fn ambiguous_and_unknown_are_not_charged() {
            let server = amp_with_instances().await;
            let cmd = command(&server, Duration::from_secs(5));
            assert!(!cmd.reply_for("vintage").await.1);
            assert!(!cmd.reply_for("zelda").await.1);
            let (reply, charged) = cmd.reply_for("vintage story").await;
            assert!(reply.starts_with(&msg::offline("Vintage Story")), "{reply}");
            assert!(charged);
            // An offline server answers from the list: no per-instance call.
            let requests = server.received_requests().await.unwrap_or_default();
            assert!(
                !requests
                    .iter()
                    .any(|r| r.url.path().starts_with("/API/ADSModule/Servers/")),
                "offline server fetched details"
            );
        }

        #[tokio::test]
        async fn amp_failures_name_their_cause() {
            let refused = json(r#"{"success":false}"#);
            let ok_login = || json(r#"{"success":true,"sessionID":"s1"}"#);
            let unauthorized = json(r#"{"Title":"Unauthorized Access","Message":"nope"}"#);
            for (login, instances, want) in [
                (refused, json(INSTANCES), msg::AMP_AUTH),
                (ok_login(), unauthorized, msg::AMP_PERMISSION),
                (ok_login(), ResponseTemplate::new(500), msg::AMP_UNAVAILABLE),
            ] {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .and(path("/API/Core/Login"))
                    .respond_with(login)
                    .mount(&server)
                    .await;
                Mock::given(method("POST"))
                    .and(path("/API/ADSModule/GetInstances"))
                    .respond_with(instances)
                    .mount(&server)
                    .await;
                let cmd = command(&server, Duration::from_secs(5));
                assert_eq!(cmd.reply_for("").await, (want.to_owned(), true));
            }
        }

        #[tokio::test]
        async fn slow_details_fall_back_to_list_data() {
            let server = amp_with_instances().await;
            let base = "/API/ADSModule/Servers/ad13df52-a04f-4614-b6e7-9172fdd696ae/API/Core";
            Mock::given(method("POST"))
                .and(path(format!("{base}/Login")))
                .respond_with(
                    json(r#"{"success":true,"sessionID":"i1"}"#).set_delay(Duration::from_secs(3)),
                )
                .mount(&server)
                .await;
            let cmd = command(&server, Duration::from_millis(200));
            let started = std::time::Instant::now();
            let (reply, _) = cmd.reply_for("gregtech").await;
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "{:?}",
                started.elapsed()
            );
            assert_eq!(
                reply,
                [
                    msg::running("GregTech: New Horizon", Some("Minecraft"), None::<&str>),
                    msg::player_count(0, 20),
                    msg::ram(9496, 10240),
                    "192.0.2.10:25566".to_owned(),
                ]
                .join(" · ")
            );
        }
    }
}
