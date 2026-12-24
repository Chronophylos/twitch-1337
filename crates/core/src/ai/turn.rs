//! The Turn: one agent invocation — a fresh completion carrying Memory,
//! Recent Chat and this instruction (see CONTEXT.md).
//!
//! [`TurnRunner::run_turn`] owns profile resolution, substitution, recap
//! gating, memory injection, the agent loop and reply shaping. It never
//! touches IRC: it takes a [`TurnInput`] and returns a [`TurnOutcome`], so
//! prompt assembly is testable against a fake [`llm::LlmClient`] without a
//! Twitch round-trip. `AiCommand` is the Twitch adapter around it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use eyre::Result;
use tracing::{error, info, warn};

use llm::{
    AgentOpts, AgentOutcome, ChatCompletionRequest, LlmClient, LlmError, ToolCall,
    ToolChatCompletionRequest, ToolChatCompletionResponse, ToolExecutor, ToolResultMessage,
    TraceIds, run_agent,
};

use crate::ai::chat_context::ChatContext;
use crate::ai::content;
use crate::ai::memory::AiMemoryV2;
use crate::ai::memory::inject;
use crate::ai::memory::tools::{
    MemoryExecutor, MemoryExecutorOpts, chat_turn_tools, grok_chat_turn_tools,
};
use crate::ai::memory::types::Role;
use crate::ai::memory::writer::Writer;
use crate::ai::model_catalog::ModelCatalog;
use crate::ai::recap::RecapHandle;
use crate::ai::reply::{ReplyLimits, RewordOpts, prepare_agent_reply};
use crate::ai::viewer_tools::{AuroraToolAvailability, AuroraToolCatalog, ViewerTool};
use crate::commands::{CommandCancellation, reply_emotes::ReplyEmoteCategory};
use crate::settings::SettingsHandle;
use crate::twitch::mouth::Agent;
use crate::twitch::seventv::SevenTvEmoteProvider;
use crate::util::observability::{self, metrics};

/// User-facing wording for this module.
pub mod msg {
    /// Sent to the invoking viewer when a round exceeds the profile timeout.
    pub const TIMEOUT: &str = "hat zu hart gedacht, nochmal probieren";
    pub const PROVIDER_PAYMENT: &str = "KI-Konto leer";
    pub const PROVIDER_RATE_LIMITED: &str = "KI gerade rate-limited";
    pub const PROVIDER_AUTH: &str = "KI-Konfiguration kaputt";
}

/// Tool calls executed per agent round; the rest get
/// [`llm::TOOL_BUDGET_EXHAUSTED`]. Matches the default `max_writes_per_turn`.
const MAX_TOOL_CALLS_PER_ROUND: usize = 8;

/// `track_shipment` calls per turn. The DHL free tier is 250 calls a day,
/// shared by every viewer, so one turn must not be able to spend it.
const MAX_SHIPMENT_LOOKUPS_PER_TURN: usize = 3;

/// `lookup_network` calls per turn. RDAP is keyless but rate-limited per
/// client IP and the ipinfo free tier is a monthly quota, so one turn must
/// not be able to loop the tool.
const MAX_NETWORK_LOOKUPS_PER_TURN: usize = 3;

/// `lookup_stock` calls per turn. Each costs up to three Finnhub requests
/// against the 60 calls/min free tier shared with `!aktien`.
const MAX_STOCK_LOOKUPS_PER_TURN: usize = 3;

/// `run_bash` calls per turn. Each run may hold an interpreter permit shared
/// with `!bash` for up to `bash.timeout_ms`, so one turn must not be able to
/// keep chat out of the sandbox.
const MAX_BASH_RUNS_PER_TURN: usize = 3;

/// `search_chat_archive` calls per turn. Each costs a ~1.5 s third-party
/// request; enough to search, page back and read the day around a hit.
const MAX_ARCHIVE_LOOKUPS_PER_TURN: usize = 4;

const WEB_BUDGET_EXHAUSTED: &str = "web_budget_exhausted: this turn's web_search/read_url \
     limit is used up; answer with what you already have";
const SHIPMENT_BUDGET_EXHAUSTED: &str = "shipment_budget_exhausted: this turn's \
     track_shipment limit is used up; answer with what you already have";
const NETWORK_BUDGET_EXHAUSTED: &str = "network_budget_exhausted: this turn's \
     lookup_network limit is used up; answer with what you already have";
const STOCK_BUDGET_EXHAUSTED: &str = "stock_budget_exhausted: this turn's \
     lookup_stock limit is used up; answer with what you already have";
const BASH_BUDGET_EXHAUSTED: &str = "bash_budget_exhausted: this turn's \
     run_bash limit is used up; answer with what you already have";
const ARCHIVE_BUDGET_EXHAUSTED: &str = "archive_budget_exhausted: this turn's \
     search_chat_archive limit is used up; answer with what you already have";

/// Per-turn call quota for one paid or rate-limited tool family.
struct CallBudget {
    used: AtomicUsize,
    limit: usize,
}

impl CallBudget {
    fn new(limit: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            limit,
        }
    }

    /// Consume one call; `false` once the quota is spent.
    fn try_consume(&self) -> bool {
        self.used
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < self.limit).then_some(n + 1)
            })
            .is_ok()
    }
}

/// The preset's name for an agent. `Utility` speaks as Aurora.
fn agent_key(agent: Agent) -> &'static str {
    match agent {
        Agent::Grok => "grok",
        Agent::Aurora | Agent::Utility => "aurora",
    }
}

/// Who is speaking this turn.
pub struct TurnSpeaker {
    pub login: String,
    /// Raw Twitch display name. Empty when Twitch sent none; the login is
    /// substituted for the prompt but the raw value still reaches the
    /// memory executor, which is what a user sheet records.
    pub display_name: String,
    pub user_id: String,
    pub role: Role,
}

/// The message this turn replies to, when the invocation was a Twitch reply.
pub struct TurnReplyParent {
    pub user_id: String,
    pub login: String,
    pub text: String,
}

/// Everything the turn needs from the invocation. No `twitch_irc` types: the
/// dreamer and any future agent have no privmsg to hand over.
pub struct TurnInput {
    pub agent: Agent,
    pub instruction: String,
    pub speaker: TurnSpeaker,
    pub channel_login: String,
    pub channel_id: String,
    pub reply_parent: Option<TurnReplyParent>,
    /// The trigger's own line in chat history ([`TurnRunner::trigger_seq`]).
    pub trigger_seq: Option<u64>,
    pub cancellation: CommandCancellation,
}

/// What the turn produced. Transport-free — the caller decides how any of
/// it reaches chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    /// The agent's answer, the persona it should be recorded under, and the
    /// response-delay floor captured with the rest of this turn's settings.
    Reply {
        text: String,
        display_name: String,
        min_response_delay: Duration,
    },
    /// A short notice for the invoking viewer, sent over plain IRC rather
    /// than the agent's mouth. The Twitch adapter picks the emote at send time.
    Notice {
        text: &'static str,
        category: ReplyEmoteCategory,
    },
    /// Nothing to say. Covers a missing profile, an empty model, the round
    /// cap, and a whitespace-only answer; the cause is in the logs.
    Silent,
}

/// Optional web tool-call dependencies for main `!ai` responses.
#[derive(Clone)]
pub struct AiWeb {
    pub executor: Arc<content::ContentToolExecutor>,
    pub settings: SettingsHandle,
}

impl AiWeb {
    /// Live read of `ai.web.max_rounds`. Falls back to compiled default
    /// (3) if the web card was disabled between construction and use.
    pub fn max_rounds(&self) -> usize {
        self.settings
            .load()
            .ai
            .web
            .as_ref()
            .map(|w| w.max_rounds)
            .unwrap_or(3)
    }
}

/// Everything a Turn needs, handed over once at composition. The Twitch
/// adapter (`AiCommand`) keeps only its cooldown and talks to the Turn
/// through [`TurnRunner`]'s methods.
pub struct TurnDeps {
    pub registry: Arc<crate::llm_factory::LlmRegistry>,
    pub settings: SettingsHandle,
    pub reminders: crate::reminders::ReminderHandle,
    pub primary_channel: String,
    pub chat_ctx: Option<ChatContext>,
    pub memory: AiMemoryV2,
    pub web: Option<AiWeb>,
    pub emotes: Option<Arc<SevenTvEmoteProvider>>,
    pub bot_username: String,
    pub repology: Arc<crate::repology::RepologyClient>,
    pub pronouns: Arc<crate::pronouns::PronounsClient>,
    pub model_catalog: Arc<ModelCatalog>,
    pub mouths: Arc<crate::twitch::mouth::MouthRouter>,
    pub echo: Arc<crate::twitch::echo::EchoGuard>,
    pub dhl: Option<Arc<crate::dhl::DhlClient>>,
    pub rdap: Arc<crate::rdap::RdapClient>,
    pub ipinfo: Option<Arc<crate::ipinfo::IpinfoClient>>,
    /// Finnhub client for `lookup_stock`; `None` when `[finnhub]` is absent.
    pub finnhub: Option<Arc<crate::finnhub::FinnhubClient>>,
    pub command_catalog: crate::ai::commands_tool::CatalogCell,
    /// Viewer-Facing Tool availability shared with the public commands page.
    pub aurora_tools: crate::ai::viewer_tools::AuroraToolCatalog,
    pub emote_tracker: Option<Arc<crate::emote_tracker::EmoteTrackerHandle>>,
    /// `ai.chat_logs` archive client for `search_chat_archive`.
    pub chat_archive: Option<Arc<crate::ai::chat_log_tool::ChatArchive>>,
    pub recap: Option<Arc<RecapHandle>>,
    /// Interpreter permits shared with `!bash` (`Services::bash_permits`),
    /// taken by Aurora's `run_bash` tool.
    pub bash_permits: Arc<tokio::sync::Semaphore>,
}

/// Owns every dependency the turn body needs, which is all of
/// [`TurnDeps`] — the adapter keeps only the cooldown.
pub struct TurnRunner {
    registry: Arc<crate::llm_factory::LlmRegistry>,
    settings: SettingsHandle,
    reminders: crate::reminders::ReminderHandle,
    primary_channel: String,
    chat_ctx: Option<ChatContext>,
    memory: AiMemoryV2,
    web: Option<AiWeb>,
    emotes: Option<Arc<SevenTvEmoteProvider>>,
    bot_username: String,
    repology: Arc<crate::repology::RepologyClient>,
    pronouns: Arc<crate::pronouns::PronounsClient>,
    model_catalog: Arc<ModelCatalog>,
    mouths: Arc<crate::twitch::mouth::MouthRouter>,
    echo: Arc<crate::twitch::echo::EchoGuard>,
    dhl: Option<Arc<crate::dhl::DhlClient>>,
    rdap: Arc<crate::rdap::RdapClient>,
    ipinfo: Option<Arc<crate::ipinfo::IpinfoClient>>,
    finnhub: Option<Arc<crate::finnhub::FinnhubClient>>,
    command_catalog: crate::ai::commands_tool::CatalogCell,
    external: Option<super::external_commands::Catalogs>,
    emote_tracker: Option<Arc<crate::emote_tracker::EmoteTrackerHandle>>,
    chat_archive: Option<Arc<crate::ai::chat_log_tool::ChatArchive>>,
    recap: Option<Arc<RecapHandle>>,
    /// Interpreter permits shared with `!bash`.
    bash_permits: Arc<tokio::sync::Semaphore>,
    /// Availability shared with the public Viewer-Facing Tool catalog.
    tool_catalog: AuroraToolCatalog,
    /// Per-process nonce stamped into memory fences. Stable across
    /// turns so the memory block is a byte-stable cache prefix; the real
    /// fence-injection guard is `scrub_for_inject`, not nonce freshness.
    prompt_nonce: String,
}

impl TurnRunner {
    pub fn new(deps: TurnDeps) -> Self {
        let tool_catalog = deps.aurora_tools.clone();
        tool_catalog.initialize(AuroraToolAvailability {
            dhl: deps.dhl.is_some(),
            stocks: deps.finnhub.is_some(),
            web: deps.web.is_some(),
            emotes: deps.emotes.is_some(),
            emote_stats: deps.emote_tracker.is_some(),
            chat_history: deps.chat_ctx.is_some(),
            chat_archive: deps.chat_archive.is_some(),
        });
        Self {
            tool_catalog,
            registry: deps.registry,
            settings: deps.settings,
            reminders: deps.reminders,
            primary_channel: deps.primary_channel,
            chat_ctx: deps.chat_ctx,
            memory: deps.memory,
            web: deps.web,
            emotes: deps.emotes,
            bot_username: deps.bot_username,
            repology: deps.repology,
            pronouns: deps.pronouns,
            model_catalog: deps.model_catalog,
            mouths: deps.mouths,
            echo: deps.echo,
            dhl: deps.dhl,
            rdap: deps.rdap,
            ipinfo: deps.ipinfo,
            finnhub: deps.finnhub,
            command_catalog: deps.command_catalog,
            external: super::external_commands::Catalogs::new(),
            emote_tracker: deps.emote_tracker,
            chat_archive: deps.chat_archive,
            recap: deps.recap,
            bash_permits: deps.bash_permits,
            prompt_nonce: inject::fresh_nonce(),
        }
    }

    /// Login the utility bot speaks under when no Mouth is configured.
    pub fn bot_username(&self) -> &str {
        &self.bot_username
    }

    /// Send a reply through the agent's Mouth. `Ok(Some(login))` when a
    /// Mouth spoke it (its Helix id is registered with `EchoGuard` so the
    /// message is not read back as input), `Ok(None)` when the agent has no
    /// Mouth and the caller must send it over IRC itself.
    pub async fn speak(
        &self,
        agent: Agent,
        req: crate::twitch::mouth::SpeakRequest<'_>,
    ) -> Result<Option<String>, crate::twitch::mouth::SpeakError> {
        match self.mouths.speak(agent, req).await? {
            crate::twitch::mouth::SpeakOutcome::Spoken(spoken) => {
                if let Some(id) = spoken.message_id.as_deref() {
                    self.echo.register(id).await;
                }
                Ok(Some(spoken.login))
            }
            crate::twitch::mouth::SpeakOutcome::NoMouth => Ok(None),
        }
    }

    /// Find the triggering message in chat history, where the dispatcher put
    /// it before the command started.
    pub async fn trigger_seq(&self, user_id: &str, sent_at: jiff::Timestamp) -> Option<u64> {
        let chat = self.chat_ctx.as_ref()?;
        chat.primary_history.lock().await.seq_of(user_id, sent_at)
    }

    /// Record a reply chat actually saw: chat history (when enabled), then
    /// the Transcript. Once chat saw the reply, shutdown cannot omit its
    /// transcript entry. `answers` is the turn's `trigger_seq`.
    pub async fn record_reply(
        &self,
        agent: Agent,
        login: &str,
        display_name: &str,
        line: &str,
        answers: Option<u64>,
        ts: jiff::Timestamp,
    ) -> Result<(), crate::commands::CommandCancelled> {
        if let Some(chat) = &self.chat_ctx {
            chat.primary_history.lock().await.push_bot_with_identity_at(
                login.to_owned(),
                Some(display_name),
                agent,
                line.to_owned(),
                answers,
                ts,
            );
        }
        // Cancellation is intentionally not checked between these writes.
        if let Err(e) = self
            .memory
            .transcript
            .append_line(ts, login, None, line)
            .await
        {
            crate::log_handled!(error, e, "transcript bot-reply append failed");
        }
        Ok(())
    }

    /// Run one agent turn: resolve the profile, assemble the prompt, drive
    /// the agent loop, shape the reply.
    pub async fn run_turn(&self, input: TurnInput) -> Result<TurnOutcome> {
        input.cancellation.check()?;
        // Which logical agent is speaking this turn. Drives chat-history
        // `(self)` tagging, reply-parent copy, memory posture, and the
        // Konten/Accounts system appendix.
        let agent = input.agent;
        let grok_alias = agent == Agent::Grok;

        // Snapshot settings once per turn so dashboard edits take effect on
        // the next invocation without a bot restart or mid-turn drift.
        let snap = self.settings.load();
        let inject_byte_budget = snap.ai.memory.inject_byte_budget;
        let max_turn_rounds = snap.ai.aurora.max_turn_rounds;
        let max_writes_per_turn = snap.ai.aurora.max_writes_per_turn;
        let min_response_delay = Duration::from_millis(snap.ai.aurora.min_response_delay_ms);
        // Each agent resolves its own profile at turn time.
        let profile_name = if grok_alias {
            &snap.ai.grok.profile
        } else {
            &snap.ai.aurora.profile
        };
        let Some((llm_client, connection)) = self.registry.resolve_named(profile_name) else {
            // Log only: a config problem is not the chatter's business.
            error!("AI command skipped, no usable LLM profile");
            return Ok(TurnOutcome::Silent);
        };
        let turn_timeout = Duration::from_secs(connection.timeout);
        let model = connection.model.clone();
        let reasoning_effort = connection.reasoning_effort.clone();
        let service_tier = connection.service_tier.clone();
        if model.trim().is_empty() {
            // Log only: a config problem is not the chatter's business.
            error!("AI command skipped, model is empty in settings");
            return Ok(TurnOutcome::Silent);
        }
        let aurora_persona = snap.ai.aurora.persona_name.clone();
        let grok_persona = snap.ai.grok.persona_name.clone();
        let display_name = if grok_alias {
            grok_persona.clone()
        } else {
            aurora_persona.clone()
        };
        let reply_target = snap.ai.aurora.reply_target_chars;
        let reply_hard = snap.ai.aurora.reply_hard_chars;
        let reply_limits = if grok_alias {
            ReplyLimits::GROK
        } else {
            ReplyLimits {
                soft: snap.ai.aurora.reply_soft_chars,
                hard: snap.ai.aurora.reply_hard_chars,
            }
        };
        let history = snap.ai.history.clone();
        let recap = snap.ai.recap.clone();
        drop(snap);

        let model_display = tokio::select! {
            biased;
            () = input.cancellation.cancelled() => return Err(crate::commands::CommandCancelled.into()),
            name = self.model_catalog.display_name(&connection, &model) => name,
        };

        let mem = &self.memory;
        let cc = self.chat_ctx.as_ref();
        let role = input.speaker.role;
        let now_berlin = crate::util::to_berlin(self.reminders.now_utc())
            .strftime("%A, %Y-%m-%d %H:%M")
            .to_string();

        let sender_display = if input.speaker.display_name.is_empty() {
            input.speaker.login.as_str()
        } else {
            input.speaker.display_name.as_str()
        };
        let sender_user_id = input.speaker.user_id.as_str();
        let recap_profile = recap.profile.as_deref();
        let recap_parked = if let Some(ref handle) = self.recap {
            handle.parked().await
        } else {
            true
        };
        let recap_enabled = recap_enabled_for_profile(recap_profile, recap_parked);
        let recap_through_seq = if let Some(handle) = &self.recap {
            handle.primary_through_seq().await
        } else {
            0
        };
        let recap_sheet_logins = if recap_profile_is_set(recap_profile) {
            if let Some(ref handle) = self.recap {
                handle.sheet_logins().await
            } else {
                BTreeSet::new()
            }
        } else {
            BTreeSet::new()
        };
        // Recap notes paraphrase viewer chat, so they are untrusted: they go
        // fenced into the user message next to recent chat, never the system
        // message.
        let recap_block = if recap_profile_is_set(recap_profile) {
            if let Some(handle) = &self.recap {
                let channel_login = cc
                    .map(|c| c.primary_login.as_str())
                    .unwrap_or(input.channel_login.as_str());
                handle
                    .render_fenced(channel_login, recap.max_notes as usize, &self.prompt_nonce)
                    .await
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        // Memory (SOUL/LORE/users) goes in the system message so the
        // prompt cache survives across turns. Scratch, Grok's memory index,
        // recap and recent chat go in the user message: any scratch write, chat
        // line or new speaker would otherwise invalidate the system-message
        // cache every turn.
        let self_logins: Vec<String> = std::iter::once(self.bot_username.to_ascii_lowercase())
            .chain(self.echo.mouth_logins().iter().cloned())
            .collect();
        let build_opts = inject::BuildOpts {
            inject_byte_budget,
            // Per-process nonce: memory only changes bytes when its
            // content actually changes, so the prefix caches across turns.
            nonce: self.prompt_nonce.clone(),
            primary_history: cc.map(|c| c.primary_history.clone()),
            primary_login: cc
                .map(|c| c.primary_login.clone())
                .unwrap_or_else(|| input.channel_login.clone()),
            current_agent: agent,
            // Every login the bot speaks under. Only used to mark `(self)` on
            // rows without an agent tag.
            self_logins: self_logins.clone(),
            agent_login: self.mouths.login_for(agent).unwrap_or_default().to_owned(),
            trigger_seq: input.trigger_seq,
            speaker_login: input.speaker.login.clone(),
            speaker_user_id: input.speaker.user_id.clone(),
            recap_sheet_logins,
            current_logins: BTreeMap::new(),
            n: history.n as usize,
            batch_size: recap.batch_size as usize,
            recap_through_seq,
            recap_enabled,
        };

        let scoring_chat = {
            let buf = build_opts.primary_history.as_ref();
            if let Some(buf) = buf {
                buf.lock()
                    .await
                    .snapshot()
                    .iter()
                    .filter(|e| !e.is_utility())
                    .map(|e| inject::format_entry_line(e, agent, &build_opts.self_logins))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                String::new()
            }
        };

        // Aurora gets bodies injected; grok gets an index and pulls what it
        // needs. Two agents, two memory postures.
        input.cancellation.check()?;
        // Before the bodies are read, so a Forget from here on is noticed.
        let existing_sheets = mem.store.list_user_ids().await.unwrap_or_default();
        let mut memory_index = String::new();
        let (recent_chat, exchanges, recent_users, memory, scratch, readable_paths) = if grok_alias
        {
            let g = inject::build_grok_turn_context(
                &mem.store,
                inject::ManifestOpts {
                    build: build_opts,
                    speaker_user_id: input.speaker.user_id.clone(),
                    reply_target_user_id: input.reply_parent.as_ref().map(|p| p.user_id.clone()),
                },
            )
            .await?;
            memory_index = g.manifest;
            (
                g.recent_chat,
                Vec::new(),
                BTreeMap::new(),
                String::new(),
                String::new(),
                g.readable_paths,
            )
        } else {
            let c = inject::build_chat_turn_context(&mem.store, build_opts).await?;
            (
                c.recent_chat,
                c.exchanges,
                c.recent_users,
                c.memory,
                c.scratch,
                BTreeSet::new(),
            )
        };

        let preset = crate::ai::preset::preset();
        let reply_to = input.reply_parent.as_ref().map(|parent| {
            let parent_agent = self
                .echo
                .agent_for(&parent.user_id, &parent.login)
                .filter(|a| *a != Agent::Utility)
                .map(agent_key);
            crate::ai::preset::ReplyParent {
                login: parent.login.as_str(),
                text: parent.text.as_str(),
                agent: parent_agent,
            }
        });
        let mut ctx = crate::ai::preset::PromptContext {
            agent: agent_key(agent),
            channel: &input.channel_login,
            date: &now_berlin,
            speaker: crate::ai::preset::Speaker {
                login: &input.speaker.login,
                display: sender_display,
                user_id: sender_user_id,
                role: role.as_str(),
            },
            message: crate::ai::preset::TriggerMessage {
                text: &input.instruction,
                reply_to,
            },
            persona: crate::ai::preset::Persona {
                aurora: &aurora_persona,
                grok: &grok_persona,
                aurora_login: self.mouths.login_for(Agent::Aurora),
                grok_login: self.mouths.login_for(Agent::Grok),
                utility_login: &self.bot_username,
            },
            limits: crate::ai::preset::Limits {
                reply_target,
                reply_soft: reply_limits.soft,
                reply_hard,
            },
            model: crate::ai::preset::ModelInfo {
                display: &model_display,
                id: &model,
            },
            tools: crate::ai::preset::Tools {
                emotes: self.emotes.is_some(),
                emote_stats: self.emote_tracker.is_some(),
                web: self.web.is_some(),
                dhl: self.dhl.is_some(),
                bash: !grok_alias,
            },
            inject: crate::ai::preset::Inject {
                memory: &memory,
                memory_index: &memory_index,
                recap: &recap_block,
                scratch: &scratch,
                recent_chat: &recent_chat,
                exchanges: &exchanges,
                emote_block: "",
            },
        };

        // The trigger block carries the reply-context prose, and emote scoring
        // wants the same text the model sees. Ask the preset for it once
        // rather than keeping a second formatter around.
        let instruction_for_prompt = preset.render_block("trigger", &ctx)?;

        // Volatile: the relevant-emotes block for THIS turn. It varies per turn,
        // so it lands in the user message, never the cached system prefix.
        let emote_block = if let Some(ref emotes) = self.emotes {
            tokio::select! {
                biased;
                () = input.cancellation.cancelled() => return Err(crate::commands::CommandCancelled.into()),
                block = emotes.prompt_block_for_turn(&instruction_for_prompt, &scoring_chat) => {
                    block.unwrap_or_default()
                }
            }
        } else {
            String::new()
        };
        ctx.inject.emote_block = &emote_block;

        let messages = preset.render(&ctx)?;

        // Identity for anyone whose sheet the model might write this turn.
        // Last writer wins per id, so a rename lands on the newest casing.
        let mut known_identities: HashMap<String, (String, String)> = HashMap::new();
        if let Some(c) = cc {
            for e in c.primary_history.lock().await.snapshot() {
                if let Some(id) = e.user_id {
                    let display = e.display_name.unwrap_or_else(|| e.username.clone());
                    known_identities.insert(id, (e.username, display));
                }
            }
        }
        // Last, so the speaker carries the name from this very message.
        known_identities.insert(
            input.speaker.user_id.clone(),
            (
                input.speaker.login.clone(),
                input.speaker.display_name.clone(),
            ),
        );

        let exec = MemoryExecutor::new(MemoryExecutorOpts {
            store: mem.store.clone(),
            writer: Writer::Viewer {
                user_id: input.speaker.user_id.clone(),
                role,
            },
            // Grok has no write tools registered; a zero quota backs up the
            // dispatch gate against a hallucinated write_file call.
            max_writes_per_turn: if grok_alias { 0 } else { max_writes_per_turn },
            readable_paths,
            inject_nonce: self.prompt_nonce.clone(),
            known_identities,
            pronouns: Some(self.pronouns.clone()),
            existing_sheets,
            unseen_sheets: BTreeSet::new(),
        });

        let mut tools = if grok_alias {
            grok_chat_turn_tools()
        } else {
            chat_turn_tools()
        };
        tools.push(crate::ai::commands_tool::list_commands_tool());
        let external = self.external.as_ref().filter(|_| agent == Agent::Aurora);
        if external.is_some() {
            tools.push(super::external_commands::definition());
        }
        if !grok_alias {
            tools.extend(
                self.tool_catalog
                    .enabled_tools()
                    .filter(|tool| tool.is_aurora_only())
                    .map(ViewerTool::definition),
            );
        }
        // Web and emote tools retain their original position after the
        // Aurora-only tools. Grok receives the shared ones from the same
        // availability snapshot, without affecting Aurora's public section.
        tools.extend(
            self.tool_catalog
                .enabled_tools()
                .filter(|tool| !tool.is_aurora_only())
                .map(ViewerTool::definition),
        );
        let registered_tools: HashSet<String> = tools.iter().map(|t| t.name.clone()).collect();
        let session_id = crate::ai::session::new_session_id();
        let llm_agent = if grok_alias { "grok" } else { "aurora" };
        let trace = TraceIds {
            user: Some(input.speaker.login.clone()),
            session_id: Some(session_id.clone()),
        };
        let outcome = observability::with_turn(
            llm_agent,
            &connection.name,
            &session_id,
            Some(input.speaker.login.as_str()),
            Box::pin(metrics::with_llm_scope(
                llm_agent,
                &connection.name,
                async {
                    if input.cancellation.is_cancelled() {
                        return TurnOutcome::Silent;
                    }
                    // `ai.web.max_rounds` bounds every web call this turn, Grok's
                    // opening search included.
                    let web_budget =
                        CallBudget::new(self.web.as_ref().map_or(0, AiWeb::max_rounds));
                    let shipment_budget = CallBudget::new(MAX_SHIPMENT_LOOKUPS_PER_TURN);
                    let network_budget = CallBudget::new(MAX_NETWORK_LOOKUPS_PER_TURN);
                    let stock_budget = CallBudget::new(MAX_STOCK_LOOKUPS_PER_TURN);
                    let bash_budget = CallBudget::new(MAX_BASH_RUNS_PER_TURN);
                    let archive_budget = CallBudget::new(MAX_ARCHIVE_LOOKUPS_PER_TURN);
                    // Grok always searches first: a named `tool_choice` makes the
                    // model write objective and keywords itself.
                    let req = ToolChatCompletionRequest {
                        model: model.clone(),
                        messages: messages.clone(),
                        tools,
                        reasoning_effort: reasoning_effort.clone(),
                        service_tier: service_tier.clone(),
                        prior_rounds: Vec::new(),
                        tail_messages: Vec::new(),
                        required_tool: (grok_alias && self.web.is_some())
                            .then(|| content::tools::WEB_SEARCH_TOOL_NAME.to_string()),
                        trace: trace.clone(),
                    };
                    // Every LLM round may use its full timeout, plus one round's
                    // worth for all tool execution in the turn.
                    let rounds_with_tools =
                        u32::try_from(max_turn_rounds.saturating_add(1)).unwrap_or(u32::MAX);
                    let turn_deadline = turn_timeout.saturating_mul(rounds_with_tools);
                    let opts = AgentOpts {
                        max_rounds: max_turn_rounds,
                        per_round_timeout: Some(turn_timeout),
                        max_calls_per_round: Some(MAX_TOOL_CALLS_PER_ROUND),
                        deadline: Some(turn_deadline),
                    };

                    let combined_exec = V2Executor {
                        chat: &exec,
                        reminders: &self.reminders,
                        speaker: &input.speaker,
                        recent_users: &recent_users,
                        bot_username: &self.bot_username,
                        echo: &self.echo,
                        is_primary_channel: input.channel_login == self.primary_channel,
                        registered_tools: &registered_tools,
                        web: self.web.as_ref().map(|w| w.executor.as_ref()),
                        emotes: self.emotes.as_deref(),
                        repology: self.repology.as_ref(),
                        dhl: self.dhl.as_deref(),
                        rdap: self.rdap.as_ref(),
                        ipinfo: self.ipinfo.as_deref(),
                        finnhub: self.finnhub.as_deref(),
                        web_budget: &web_budget,
                        shipment_budget: &shipment_budget,
                        network_budget: &network_budget,
                        stock_budget: &stock_budget,
                        bash_budget: &bash_budget,
                        bash_permits: &self.bash_permits,
                        settings: &self.settings,
                        command_catalog: &self.command_catalog,
                        external,
                        channel: &input.channel_login,
                        instruction: &input.instruction,
                        local_checked: std::sync::atomic::AtomicBool::new(false),
                        emote_tracker: self.emote_tracker.as_ref(),
                        chat_history: cc.map(|c| &c.primary_history),
                        chat_archive: self.chat_archive.as_deref(),
                        archive_budget: &archive_budget,
                        agent,
                        self_logins: &self_logins,
                        nonce: &self.prompt_nonce,
                        trace: &trace,
                        cancellation: &input.cancellation,
                    };
                    if input.cancellation.is_cancelled() {
                        return TurnOutcome::Silent;
                    }
                    let agent_client = CancellableClient {
                        inner: &*llm_client,
                        cancellation: &input.cancellation,
                    };
                    let final_text = match run_agent(&agent_client, req, &combined_exec, opts).await
                    {
                        Err(LlmError::Cancelled) => return TurnOutcome::Silent,
                        Ok(AgentOutcome::Text { text, prior_rounds }) => {
                            Ok(Some((text, prior_rounds)))
                        }
                        Ok(AgentOutcome::MaxRoundsExceeded) => {
                            warn!("AI max_turn_rounds exceeded");
                            Ok(None)
                        }
                        Ok(AgentOutcome::Timeout { round }) => {
                            warn!(
                                round,
                                timeout_s = turn_timeout.as_secs(),
                                model = %model,
                                "AI per-round timeout"
                            );
                            Err((msg::TIMEOUT, ReplyEmoteCategory::Timeout))
                        }
                        Ok(AgentOutcome::DeadlineExceeded { round }) => {
                            warn!(
                                round,
                                deadline_s = turn_deadline.as_secs(),
                                model = %model,
                                "AI turn deadline exceeded"
                            );
                            Err((msg::TIMEOUT, ReplyEmoteCategory::Timeout))
                        }
                        Err(e) => {
                            crate::log_handled!(error, e, "AI llm error");
                            match user_facing_provider_message(&e) {
                                Some(reply) => Err(reply),
                                None => Ok(None),
                            }
                        }
                    };

                    match final_text {
                        Ok(Some((text, prior_rounds))) => {
                            let reword_opts = RewordOpts {
                                model: model.clone(),
                                timeout: turn_timeout,
                                reasoning_effort: reasoning_effort.clone(),
                                service_tier: service_tier.clone(),
                                trace: trace.clone(),
                                messages: messages.clone(),
                                prior_rounds,
                            };
                            let line = tokio::select! {
                                biased;
                                () = input.cancellation.cancelled() => return TurnOutcome::Silent,
                                line = prepare_agent_reply(
                                    &*llm_client,
                                    &text,
                                    &reword_opts,
                                    &reply_limits,
                                ) => line,
                            };
                            if line.is_empty() {
                                TurnOutcome::Silent
                            } else {
                                TurnOutcome::Reply {
                                    text: line,
                                    display_name: display_name.clone(),
                                    min_response_delay,
                                }
                            }
                        }
                        Ok(None) => TurnOutcome::Silent,
                        Err((text, category)) => TurnOutcome::Notice { text, category },
                    }
                },
            )),
        )
        .await;

        if input.cancellation.is_cancelled() {
            return Err(crate::commands::CommandCancelled.into());
        }
        let outcome_kind = match &outcome {
            TurnOutcome::Reply { .. } => "reply",
            TurnOutcome::Notice { .. } => "notice",
            TurnOutcome::Silent => "silent",
        };
        info!(
            ai.agent = if grok_alias { "grok" } else { "aurora" },
            ai.profile = %connection.name,
            gen_ai.request.model = %model,
            ai.turn.outcome = outcome_kind,
            "Turn completed"
        );
        Ok(outcome)
    }
}

/// Drops a pending model request once shutdown starts. Wraps the client and
/// not the whole agent loop, so a memory write in flight still finishes.
struct CancellableClient<'a> {
    inner: &'a dyn LlmClient,
    cancellation: &'a CommandCancellation,
}

#[async_trait]
impl LlmClient for CancellableClient<'_> {
    async fn chat_completion(&self, request: ChatCompletionRequest) -> llm::Result<String> {
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => Err(LlmError::Cancelled),
            result = self.inner.chat_completion(request) => result,
        }
    }

    async fn chat_completion_with_tools(
        &self,
        request: ToolChatCompletionRequest,
    ) -> llm::Result<ToolChatCompletionResponse> {
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => Err(LlmError::Cancelled),
            result = self.inner.chat_completion_with_tools(request) => result,
        }
    }
}

/// Memory-v2 path executor that dispatches by tool name to the chat-turn
/// executor (write_file/write_scratch/delete_scratch), the web search executor
/// (web_search/read_url) when web tools are configured, the on-demand
/// `search_emotes` tool when the emote provider is active, the always-on
/// list_commands tool, the Aurora-only draw_tarot and plan_flight tools, or the
/// Aurora-only search_packages, lookup_network and run_bash tools. A name outside
/// `registered_tools` runs nothing, so a model can't reach a tool this turn
/// never offered it.
struct V2Executor<'a> {
    /// Names of the tool definitions sent with this turn's request.
    registered_tools: &'a HashSet<String>,
    chat: &'a MemoryExecutor,
    reminders: &'a crate::reminders::ReminderHandle,
    speaker: &'a TurnSpeaker,
    recent_users: &'a BTreeMap<String, String>,
    bot_username: &'a str,
    echo: &'a crate::twitch::echo::EchoGuard,
    is_primary_channel: bool,
    web: Option<&'a content::ContentToolExecutor>,
    emotes: Option<&'a SevenTvEmoteProvider>,
    repology: &'a crate::repology::RepologyClient,
    dhl: Option<&'a crate::dhl::DhlClient>,
    rdap: &'a crate::rdap::RdapClient,
    ipinfo: Option<&'a crate::ipinfo::IpinfoClient>,
    finnhub: Option<&'a crate::finnhub::FinnhubClient>,
    /// `web_search` + `read_url` quota (`ai.web.max_rounds`).
    web_budget: &'a CallBudget,
    /// `track_shipment` quota ([`MAX_SHIPMENT_LOOKUPS_PER_TURN`]).
    shipment_budget: &'a CallBudget,
    /// `lookup_network` quota ([`MAX_NETWORK_LOOKUPS_PER_TURN`]).
    network_budget: &'a CallBudget,
    /// `lookup_stock` quota ([`MAX_STOCK_LOOKUPS_PER_TURN`]).
    stock_budget: &'a CallBudget,
    /// `run_bash` quota ([`MAX_BASH_RUNS_PER_TURN`]).
    bash_budget: &'a CallBudget,
    /// Interpreter permits shared with `!bash`.
    bash_permits: &'a tokio::sync::Semaphore,
    /// Read per `run_bash` call for the `bash.*` sandbox limits.
    settings: &'a SettingsHandle,
    command_catalog: &'a crate::ai::commands_tool::CatalogCell,
    external: Option<&'a super::external_commands::Catalogs>,
    channel: &'a str,
    instruction: &'a str,
    local_checked: std::sync::atomic::AtomicBool,
    emote_tracker: Option<&'a Arc<crate::emote_tracker::EmoteTrackerHandle>>,
    chat_history: Option<&'a crate::ai::chat_history::ChatHistory>,
    chat_archive: Option<&'a crate::ai::chat_log_tool::ChatArchive>,
    /// `search_chat_archive` quota ([`MAX_ARCHIVE_LOOKUPS_PER_TURN`]).
    archive_budget: &'a CallBudget,
    /// The agent speaking this turn, for `(self)` marks in `search_chat`.
    agent: Agent,
    self_logins: &'a [String],
    /// Fence nonce for chat lines in tool results.
    nonce: &'a str,
    trace: &'a TraceIds,
    cancellation: &'a CommandCancellation,
}

#[async_trait]
impl ToolExecutor for V2Executor<'_> {
    fn round_finished(&self, round: &llm::ToolCallRound) {
        if round
            .calls
            .iter()
            .zip(&round.results)
            .any(|(call, result)| {
                if call.name != crate::ai::commands_tool::LIST_COMMANDS_TOOL_NAME {
                    return false;
                }
                // A known outage permits fallback. Other errors do not complete discovery.
                serde_json::from_str::<serde_json::Value>(&result.content).is_ok_and(|body| {
                    body["commands"].is_array()
                        || body["error"] == super::external_commands::msg::UNAVAILABLE
                })
            })
        {
            self.local_checked.store(true, Ordering::Relaxed);
        }
    }

    async fn execute(&self, call: &ToolCall) -> ToolResultMessage {
        if self.cancellation.is_cancelled() {
            return ToolResultMessage::for_call(call, "cancelled".to_string());
        }
        // Lookups only read, so shutdown may drop them. Everything else runs to
        // its end: writes must not be cut, bash and flight cancel themselves.
        if !is_remote_lookup(&call.name) {
            return self.dispatch(call).await;
        }
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => {
                ToolResultMessage::for_call(call, "cancelled".to_string())
            }
            result = self.dispatch(call) => result,
        }
    }
}

/// Tools that wait on a remote service and change nothing.
fn is_remote_lookup(name: &str) -> bool {
    content::is_web_tool(name)
        || [
            crate::ai::packages_tool::SEARCH_PACKAGES_TOOL_NAME,
            crate::ai::dhl_tool::TRACK_SHIPMENT_TOOL_NAME,
            crate::ai::network_tool::LOOKUP_NETWORK_TOOL_NAME,
            crate::ai::stock_tool::LOOKUP_STOCK_TOOL_NAME,
            crate::ai::chat_log_tool::SEARCH_CHAT_ARCHIVE_TOOL_NAME,
            crate::ai::emote_tool::SEARCH_EMOTES_TOOL_NAME,
        ]
        .contains(&name)
}

impl V2Executor<'_> {
    async fn dispatch(&self, call: &ToolCall) -> ToolResultMessage {
        if !self.registered_tools.contains(&call.name) {
            warn!(tool = %call.name, "model called a tool not offered this turn");
            return ToolResultMessage::for_call(call, "unknown_tool".to_string());
        }
        if call.name == super::reminder_tool::SET_REMINDER_TOOL_NAME {
            if self.agent != Agent::Aurora {
                return ToolResultMessage::for_call(call, "unknown_tool".to_owned());
            }
            let result = super::reminder_tool::execute_set_reminder(
                self.reminders,
                self.speaker,
                self.recent_users,
                self.bot_username,
                self.echo,
                self.is_primary_channel,
                call,
            )
            .await;
            return if self.cancellation.is_cancelled() {
                ToolResultMessage::for_call(call, "cancelled".to_owned())
            } else {
                result
            };
        }
        if call.name == crate::ai::commands_tool::LIST_COMMANDS_TOOL_NAME {
            return crate::ai::commands_tool::execute_list_commands(self.command_catalog, call);
        }
        if call.name == super::external_commands::NAME
            && let Some(catalogs) = self.external
        {
            let result = tokio::select! {
                () = self.cancellation.cancelled() => "cancelled".to_owned(),
                result = catalogs.search(self.instruction, self.channel, self.local_checked.load(Ordering::Relaxed), &call.arguments) => result.to_string(),
            };
            return ToolResultMessage::for_call(call, result);
        }
        if call.name == crate::ai::tarot_tool::TAROT_TOOL_NAME {
            return crate::ai::tarot_tool::execute_draw_tarot(call).await;
        }
        if call.name == crate::ai::flight_tool::PLAN_FLIGHT_TOOL_NAME {
            return crate::ai::flight_tool::execute_plan_flight(call, self.cancellation).await;
        }
        if call.name == crate::ai::packages_tool::SEARCH_PACKAGES_TOOL_NAME {
            return crate::ai::packages_tool::execute_search_packages(self.repology, call).await;
        }
        if call.name == crate::ai::dhl_tool::TRACK_SHIPMENT_TOOL_NAME {
            return match self.dhl {
                Some(_) if !self.shipment_budget.try_consume() => {
                    ToolResultMessage::for_call(call, SHIPMENT_BUDGET_EXHAUSTED.to_string())
                }
                Some(c) => crate::ai::dhl_tool::execute_track_shipment(c, call).await,
                None => ToolResultMessage::for_call(call, "unknown_tool".to_string()),
            };
        }
        if call.name == crate::ai::bash_tool::RUN_BASH_TOOL_NAME {
            if !self.bash_budget.try_consume() {
                return ToolResultMessage::for_call(call, BASH_BUDGET_EXHAUSTED.to_string());
            }
            return crate::ai::bash_tool::execute_run_bash(
                self.bash_permits,
                self.settings,
                call,
                self.cancellation,
            )
            .await;
        }
        if call.name == crate::ai::network_tool::LOOKUP_NETWORK_TOOL_NAME {
            if !self.network_budget.try_consume() {
                return ToolResultMessage::for_call(call, NETWORK_BUDGET_EXHAUSTED.to_string());
            }
            return crate::ai::network_tool::execute_lookup_network(self.rdap, self.ipinfo, call)
                .await;
        }
        if call.name == crate::ai::stock_tool::LOOKUP_STOCK_TOOL_NAME {
            return match self.finnhub {
                Some(_) if !self.stock_budget.try_consume() => {
                    ToolResultMessage::for_call(call, STOCK_BUDGET_EXHAUSTED.to_string())
                }
                Some(c) => crate::ai::stock_tool::execute_lookup_stock(c, call).await,
                None => ToolResultMessage::for_call(call, "unknown_tool".to_string()),
            };
        }
        if call.name == crate::ai::emote_stats_tool::EMOTE_STATS_TOOL_NAME {
            return match self.emote_tracker {
                Some(t) => crate::ai::emote_stats_tool::execute_emote_stats(t.clone(), call).await,
                None => ToolResultMessage::for_call(call, "unknown_tool".to_string()),
            };
        }
        if call.name == crate::ai::chat_log_tool::SEARCH_CHAT_TOOL_NAME {
            return match self.chat_history {
                Some(h) => {
                    crate::ai::chat_log_tool::execute_search_chat(
                        h,
                        self.agent,
                        self.self_logins,
                        self.nonce,
                        call,
                    )
                    .await
                }
                None => ToolResultMessage::for_call(call, "unknown_tool".to_string()),
            };
        }
        if call.name == crate::ai::chat_log_tool::SEARCH_CHAT_ARCHIVE_TOOL_NAME {
            return match self.chat_archive {
                Some(_) if !self.archive_budget.try_consume() => {
                    ToolResultMessage::for_call(call, ARCHIVE_BUDGET_EXHAUSTED.to_string())
                }
                Some(a) => {
                    crate::ai::chat_log_tool::execute_search_chat_archive(a, self.nonce, call).await
                }
                None => ToolResultMessage::for_call(call, "unknown_tool".to_string()),
            };
        }
        if call.name == crate::ai::emote_tool::SEARCH_EMOTES_TOOL_NAME {
            return match self.emotes {
                Some(p) => crate::ai::emote_tool::execute_search_emotes(p, call).await,
                None => ToolResultMessage::for_call(call, "unknown_tool".to_string()),
            };
        }
        if content::is_web_tool(&call.name) {
            match self.web {
                Some(_) if !self.web_budget.try_consume() => {
                    ToolResultMessage::for_call(call, WEB_BUDGET_EXHAUSTED.to_string())
                }
                Some(w) => w.execute_tool_call(call, self.trace).await,
                None => ToolResultMessage::for_call(call, "unknown_tool".to_string()),
            }
        } else {
            self.chat.execute(call).await
        }
    }
}

/// Build the user-message instruction block when the viewer's `!ai` / `@grok`
/// turn includes a Twitch reply parent.
///
/// Utility parents stay on the viewer path (`parent_agent == None` after
/// filtering `Agent::Utility`). Mouth parents use the agent's settings
/// persona in the author label, not the Mouth login.
fn recap_profile_is_set(recap_profile: Option<&str>) -> bool {
    recap_profile.is_some_and(|m| !m.trim().is_empty())
}

fn recap_enabled_for_profile(recap_profile: Option<&str>, parked: bool) -> bool {
    recap_profile_is_set(recap_profile) && !parked
}

/// Stable system-message appendix naming both agents' Twitch accounts.
///
/// Logins come from [`crate::twitch::mouth::MouthRouter::login_for`]; when
/// `None`, the copy states that replies currently go through the utility bot
/// login without denying the agent has an account. `Agent::Utility` in the
/// match arm folds into Aurora's German copy only for exhaustiveness.
/// Map a provider-side LLM failure to a short German chat reply.
///
/// 5xx and decode/transport errors stay silent — they are already logged at
/// error! and are usually transient. Authentication, payment, and rate-limit
/// problems get a hint in chat so the bot doesn't appear to silently swallow
/// `!ai` requests when, e.g., the OpenRouter wallet is empty.
fn user_facing_provider_message(err: &LlmError) -> Option<(&'static str, ReplyEmoteCategory)> {
    match err {
        LlmError::Provider { status, .. } => match *status {
            402 => Some((msg::PROVIDER_PAYMENT, ReplyEmoteCategory::Failure)),
            429 => Some((msg::PROVIDER_RATE_LIMITED, ReplyEmoteCategory::Limit)),
            401 | 403 => Some((msg::PROVIDER_AUTH, ReplyEmoteCategory::Failure)),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod recap_wiring_tests {
    use super::{recap_enabled_for_profile, recap_profile_is_set};

    #[test]
    fn recap_enabled_follows_profile_and_parked_gate() {
        assert!(!recap_enabled_for_profile(None, false));
        assert!(!recap_enabled_for_profile(Some(""), false));
        assert!(!recap_enabled_for_profile(Some("   "), false));
        assert!(recap_enabled_for_profile(Some("tiny"), false));
        assert!(!recap_enabled_for_profile(Some("tiny"), true));
        assert!(recap_profile_is_set(Some("tiny")));
        assert!(!recap_profile_is_set(Some("  ")));
    }

    /// Parking stops new notes from being written; it must not hide the notes
    /// already on file. The preset injects whatever `render_fenced` returns, so
    /// that is where the behaviour lives.
    #[tokio::test]
    async fn parked_recap_still_renders_existing_notes() {
        use crate::ai::recap::{RecapHandle, RecapNote};

        let dir = tempfile::tempdir().expect("tempdir");
        let handle = RecapHandle::load(dir.path().to_path_buf()).unwrap();
        {
            let mut state = handle.inner.lock().await;
            state.parked = true;
            state.file.primary.notes.push(RecapNote {
                body: "existing recap note".into(),
                identities: Vec::new(),
                through_seq: 1,
                generation: 0,
            });
        }

        assert!(!recap_enabled_for_profile(Some("tiny"), true));
        assert!(recap_profile_is_set(Some("tiny")));
        let block = handle.render_fenced("main", 3, "n0nce").await;
        assert!(block.contains("kind=recap channel=main"));
        assert!(block.contains("existing recap note"));
    }
}

#[cfg(test)]
mod turn_tests {
    //! Prompt-assembly tests that drive [`TurnRunner::run_turn`] directly.
    //! No IRC, no `TestBotBuilder` — a captured `ToolChatCompletionRequest`
    //! is the whole assertion surface.
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use tempfile::TempDir;

    use super::*;
    use crate::ai::memory::AiMemoryV2;
    use crate::ai::memory::store::MemoryStore;
    use crate::ai::memory::store::UserIdentity;
    use crate::ai::memory::transcript::TranscriptWriter;
    use crate::ai::memory::types::FileKind;
    use crate::settings::audit::MemoryAuditLog;
    use crate::settings::provider::AiProvider;
    use crate::settings::{Actor, Settings, SettingsOverrides, SettingsStore};
    use crate::twitch::echo::MouthIdentities;
    use crate::twitch::mouth::MouthRouter;

    /// Records every tool request and answers with a canned outcome.
    struct CapturingLlm {
        calls: Mutex<Vec<ToolChatCompletionRequest>>,
        answer: Answer,
    }

    #[derive(Clone)]
    enum Answer {
        Text(String),
        /// The provider never answers.
        Pending,
        Discovery(Vec<Vec<(&'static str, &'static str)>>),
        Provider(u16),
        /// First round: `n` distinct calls to the named tool, each with a
        /// `query` argument (`AS3320`, `AS3321`, ...). Later rounds: text.
        Calls(&'static str, usize),
        /// First round: one `run_bash` call per script. Later rounds: text.
        Scripts(Vec<&'static str>),
        /// First round: `n` valid scratch writes. Later rounds: text.
        ScratchWrites(usize),
    }

    #[async_trait]
    impl LlmClient for CapturingLlm {
        async fn chat_completion(&self, _r: ChatCompletionRequest) -> llm::Result<String> {
            // Only reached by the reword pass, which these tests stay under.
            Ok("reworded".into())
        }

        async fn chat_completion_with_tools(
            &self,
            request: ToolChatCompletionRequest,
        ) -> llm::Result<ToolChatCompletionResponse> {
            let first_round = request.prior_rounds.is_empty();
            let round = request.prior_rounds.len();
            self.calls.lock().unwrap().push(request);
            match &self.answer {
                Answer::Discovery(rounds) => match rounds.get(round) {
                    Some(batch) => Ok(ToolChatCompletionResponse::ToolCalls {
                        calls: batch
                            .iter()
                            .enumerate()
                            .map(|(i, (name, query))| ToolCall {
                                id: format!("{round}-{i}"),
                                name: (*name).into(),
                                arguments: serde_json::json!({"query":query}),
                                arguments_parse_error: None,
                            })
                            .collect(),
                        reasoning_content: None,
                    }),
                    None => Ok(ToolChatCompletionResponse::Message("fertig".into())),
                },
                Answer::Text(t) => Ok(ToolChatCompletionResponse::Message(t.clone())),
                Answer::Pending => std::future::pending().await,
                Answer::Provider(status) => Err(LlmError::Provider {
                    status: *status,
                    body: "nope".into(),
                }),
                Answer::Calls(..) | Answer::Scripts(_) | Answer::ScratchWrites(_)
                    if !first_round =>
                {
                    Ok(ToolChatCompletionResponse::Message("fertig".into()))
                }
                Answer::Calls(name, n) => Ok(ToolChatCompletionResponse::ToolCalls {
                    calls: (0..*n)
                        .map(|i| ToolCall {
                            id: format!("call{i}"),
                            name: (*name).into(),
                            arguments: serde_json::json!({
                                "query": format!("AS{}", 3320 + i),
                                "user": "alice",
                            }),
                            arguments_parse_error: None,
                        })
                        .collect(),
                    reasoning_content: None,
                }),
                Answer::Scripts(scripts) => Ok(ToolChatCompletionResponse::ToolCalls {
                    calls: scripts
                        .iter()
                        .enumerate()
                        .map(|(i, script)| ToolCall {
                            id: format!("call{i}"),
                            name: crate::ai::bash_tool::RUN_BASH_TOOL_NAME.into(),
                            arguments: serde_json::json!({ "script": script }),
                            arguments_parse_error: None,
                        })
                        .collect(),
                    reasoning_content: None,
                }),
                Answer::ScratchWrites(n) => Ok(ToolChatCompletionResponse::ToolCalls {
                    calls: (0..*n)
                        .map(|i| ToolCall {
                            id: format!("call{i}"),
                            name: "write_scratch".into(),
                            arguments: serde_json::json!({
                                "slug": format!("note{i}"),
                                "body": "note",
                            }),
                            arguments_parse_error: None,
                        })
                        .collect(),
                    reasoning_content: None,
                }),
            }
        }
    }

    fn actor() -> Actor {
        Actor {
            user_id: "owner-id".into(),
            user_login: "owner".into(),
        }
    }

    struct Fixture {
        runner: TurnRunner,
        llm: Arc<CapturingLlm>,
        settings_store: Arc<SettingsStore>,
        _dir: TempDir,
    }

    async fn fixture(answer: Answer, timeout_secs: u64) -> Fixture {
        Box::pin(fixture_with_web(answer, timeout_secs, None)).await
    }

    /// `web` = (SearXNG URL, `ai.web.max_rounds`) to register web tools.
    async fn fixture_with_web(
        answer: Answer,
        timeout_secs: u64,
        web: Option<(String, usize)>,
    ) -> Fixture {
        Box::pin(fixture_with(
            answer,
            timeout_secs,
            web,
            "http://127.0.0.1:1",
        ))
        .await
    }

    /// `backend_base` points `lookup_network` (RDAP) and
    /// `search_chat_archive` at a wiremock server.
    async fn fixture_with(
        answer: Answer,
        timeout_secs: u64,
        web: Option<(String, usize)>,
        backend_base: &str,
    ) -> Fixture {
        crate::install_crypto_provider();
        let dir = TempDir::new().unwrap();
        let mut s = Settings::compiled_defaults();
        // OpenRouter would make `ModelCatalog::display_name` reach the
        // network for the `{model}` substitution; any other provider
        // short-circuits to the raw model id.
        s.ai.profiles[0].provider = AiProvider::OpenAiCompatible;
        s.ai.profiles[0].base_url = Some("http://127.0.0.1:1".into());
        s.ai.profiles[0].model = "test-model".into();
        s.ai.profiles[0].timeout = timeout_secs;
        if let Some((base_url, max_rounds)) = &web {
            s.ai.web = Some(crate::settings::ai::AiWeb {
                base_url: base_url.clone(),
                max_rounds: *max_rounds,
                ..Default::default()
            });
        }
        let (settings_store, settings) =
            SettingsStore::open(dir.path(), Arc::new(MemoryAuditLog::new()), "testchan").unwrap();
        let mut initial = SettingsOverrides::default();
        initial.ai.profiles = Some(s.ai.profiles.clone());
        if let Some(web) = &s.ai.web {
            initial.ai.web.enabled = Some(true);
            initial.ai.web.base_url = Some(web.base_url.clone());
            initial.ai.web.max_rounds = Some(web.max_rounds);
        }
        settings_store.apply(initial, actor()).await.unwrap();

        let store = MemoryStore::open(dir.path(), settings.clone())
            .await
            .unwrap();
        let transcript = TranscriptWriter::open(store.memories_dir()).await.unwrap();
        let llm = Arc::new(CapturingLlm {
            calls: Mutex::new(Vec::new()),
            answer,
        });
        let registry = Arc::new(crate::llm_factory::LlmRegistry::fixed(
            llm.clone() as Arc<dyn LlmClient>,
            settings.clone(),
        ));
        let web = web.map(|(base_url, _)| AiWeb {
            executor: Arc::new(content::ContentToolExecutor::new(
                content::SearchClient::new_with_client(
                    base_url,
                    Duration::from_secs(5),
                    twitch_1337_outbound::client().build().unwrap(),
                ),
                twitch_1337_outbound::client().build().unwrap(),
                registry.clone(),
                settings.clone(),
                Duration::from_secs(300),
                32,
            )),
            settings: settings.clone(),
        });

        let runner = TurnRunner::new(TurnDeps {
            registry,
            settings: settings.clone(),
            reminders: crate::reminders::ReminderHandle::load(
                dir.path(),
                settings.clone(),
                Arc::new(crate::util::clock::SystemClock),
            )
            .await
            .unwrap(),
            primary_channel: "testchan".into(),
            chat_ctx: None,
            memory: AiMemoryV2 { store, transcript },
            web,
            emotes: None,
            bot_username: "utilitybot".into(),
            repology: Arc::new(crate::repology::RepologyClient::new().unwrap()),
            pronouns: Arc::new(crate::pronouns::PronounsClient::new().unwrap()),
            model_catalog: Arc::new(ModelCatalog::new(
                twitch_1337_outbound::client().build().unwrap(),
            )),
            mouths: Arc::new(MouthRouter {
                aurora: None,
                grok: None,
            }),
            echo: Arc::new(crate::twitch::echo::EchoGuard::new(
                MouthIdentities::default(),
                "utilitybot",
            )),
            dhl: None,
            rdap: Arc::new(crate::rdap::RdapClient::with_base_url(
                twitch_1337_outbound::client().build().unwrap(),
                backend_base,
            )),
            ipinfo: None,
            finnhub: Some(Arc::new(crate::finnhub::FinnhubClient::with_base_url(
                twitch_1337_outbound::client().build().unwrap(),
                backend_base,
                secrecy::SecretString::new("key".into()),
            ))),
            command_catalog: Default::default(),
            aurora_tools: Default::default(),
            emote_tracker: None,
            chat_archive: Some(Arc::new(
                crate::ai::chat_log_tool::ChatArchive::new(backend_base, "testchan".into())
                    .unwrap(),
            )),
            recap: None,
            bash_permits: crate::commands::bash::shared_permits(&settings),
        });

        Fixture {
            runner,
            llm,
            settings_store,
            _dir: dir,
        }
    }

    fn input(agent: Agent, instruction: &str) -> TurnInput {
        TurnInput {
            agent,
            instruction: instruction.into(),
            speaker: TurnSpeaker {
                login: "alice".into(),
                display_name: "Alice".into(),
                user_id: "111".into(),
                role: Role::Regular,
            },
            channel_login: "testchan".into(),
            channel_id: "222".into(),
            reply_parent: None,
            trigger_seq: None,
            cancellation: CommandCancellation::new(),
        }
    }

    fn part(req: &ToolChatCompletionRequest, role: llm::Role) -> String {
        req.messages
            .iter()
            .find(|m| m.role == role)
            .expect("message for role")
            .content
            .clone()
    }

    #[tokio::test]
    async fn max_turn_rounds_edit_applies_to_next_turn() {
        let f = fixture(Answer::Scripts(vec!["printf ran"]), 30).await;
        let mut patch = SettingsOverrides::default();
        patch.ai.aurora.max_turn_rounds = Some(1);
        f.settings_store.apply(patch, actor()).await.unwrap();

        let out = f.runner.run_turn(input(Agent::Aurora, "hi")).await.unwrap();

        assert_eq!(out, TurnOutcome::Silent);
        assert_eq!(f.llm.calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn max_writes_per_turn_edit_applies_to_next_turn() {
        let f = fixture(Answer::ScratchWrites(2), 30).await;
        let mut patch = SettingsOverrides::default();
        patch.ai.aurora.max_writes_per_turn = Some(1);
        f.settings_store.apply(patch, actor()).await.unwrap();

        let out = f.runner.run_turn(input(Agent::Aurora, "hi")).await.unwrap();

        assert!(matches!(out, TurnOutcome::Reply { .. }), "got {out:?}");
        let calls = f.llm.calls.lock().unwrap();
        let results = &calls[1].prior_rounds[0].results;
        assert_eq!(results.len(), 2);
        assert!(!results[0].content.starts_with("write_quota_exhausted"));
        assert!(results[1].content.starts_with("write_quota_exhausted"));
    }

    #[tokio::test]
    async fn min_response_delay_edit_applies_to_next_turn() {
        let f = fixture(Answer::Text("moin".into()), 30).await;
        let mut patch = SettingsOverrides::default();
        patch.ai.aurora.min_response_delay_ms = Some(1_234);
        f.settings_store.apply(patch, actor()).await.unwrap();

        let out = f.runner.run_turn(input(Agent::Aurora, "hi")).await.unwrap();

        let TurnOutcome::Reply {
            min_response_delay, ..
        } = out
        else {
            panic!("expected reply, got {out:?}");
        };
        assert_eq!(min_response_delay, Duration::from_millis(1_234));
    }

    /// A lowered `ai.memory.inject_byte_budget` drops user files that no
    /// longer fit from the very next turn's system message.
    #[tokio::test]
    async fn inject_byte_budget_edit_applies_to_next_turn() {
        let f = fixture(Answer::Text("moin".into()), 30).await;
        let body = format!("live-inject-budget-marker {}", "x".repeat(800));
        f.runner
            .memory
            .store
            .write(
                &FileKind::User {
                    user_id: "111".into(),
                },
                &body,
                UserIdentity::of("alice", "Alice"),
            )
            .await
            .unwrap();
        let system_has_marker = || {
            part(
                f.llm.calls.lock().unwrap().last().unwrap(),
                llm::Role::System,
            )
            .contains("live-inject-budget-marker")
        };

        f.runner.run_turn(input(Agent::Aurora, "hi")).await.unwrap();
        assert!(system_has_marker(), "default budget fits the user file");

        let mut patch = SettingsOverrides::default();
        patch.ai.memory.soul_bytes = Some(512);
        patch.ai.memory.lore_bytes = Some(512);
        patch.ai.memory.inject_byte_budget = Some(1_024);
        f.settings_store.apply(patch, actor()).await.unwrap();

        f.runner.run_turn(input(Agent::Aurora, "hi")).await.unwrap();
        assert!(
            !system_has_marker(),
            "lowered budget must drop the user file"
        );
    }

    /// Memory belongs in the cached system prefix; scratch, recent chat and
    /// the instruction belong in the volatile user message. Getting this
    /// backwards busts the prompt cache on every turn.
    #[tokio::test]
    async fn memory_lands_in_system_and_instruction_in_user() {
        let f = fixture(Answer::Text("moin".into()), 30).await;
        let out = f
            .runner
            .run_turn(input(Agent::Aurora, "sag hallo"))
            .await
            .unwrap();
        assert!(matches!(out, TurnOutcome::Reply { .. }));

        let calls = f.llm.calls.lock().unwrap();
        let system = part(&calls[0], llm::Role::System);
        let user = part(&calls[0], llm::Role::User);

        assert!(
            system.contains("kind=soul"),
            "memory bodies belong in system"
        );
        assert!(
            !user.contains("kind=soul"),
            "memory must not leak into user"
        );
        assert!(user.contains("sag hallo"), "instruction belongs in user");
        assert!(
            !system.contains("sag hallo"),
            "instruction must not enter the cached prefix"
        );
    }

    /// Grok's index names the speaker's sheet and viewer-chosen Scratch slugs,
    /// so it must stay out of the cached, trusted system prefix.
    #[tokio::test]
    async fn grok_memory_index_lands_in_user_and_system_ignores_the_speaker() {
        let f = fixture(Answer::Text("checked".into()), 30).await;
        let store = &f.runner.memory.store;
        for (id, login, display) in [("111", "alice", "Alice"), ("333", "bob", "Bob")] {
            store
                .write(
                    &FileKind::User { user_id: id.into() },
                    "sheet",
                    UserIdentity::of(login, display),
                )
                .await
                .unwrap();
        }
        store
            .write_scratch(
                &FileKind::Scratch {
                    slug: "quiz".into(),
                },
                "note",
                Some("111"),
            )
            .await
            .unwrap();

        let alice = input(Agent::Grok, "is that true");
        let mut bob = input(Agent::Grok, "is that true");
        bob.speaker = TurnSpeaker {
            login: "bob".into(),
            display_name: "Bob".into(),
            user_id: "333".into(),
            role: Role::Regular,
        };
        f.runner.run_turn(alice).await.unwrap();
        f.runner.run_turn(bob).await.unwrap();

        let calls = f.llm.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            part(&calls[0], llm::Role::System),
            part(&calls[1], llm::Role::System),
            "the speaker must not change the cached prefix"
        );
        for (call, sheet) in calls.iter().zip(["users/111.md", "users/333.md"]) {
            let user = part(call, llm::Role::User);
            for path in ["LORE.md", sheet, "scratch/quiz.md"] {
                assert!(user.contains(path), "{path} missing from user:\n{user}");
            }
        }
    }

    #[tokio::test]
    async fn provider_failure_and_blank_answer_map_to_notice_and_silence() {
        let paid = fixture(Answer::Provider(402), 30).await;
        assert_eq!(
            paid.runner
                .run_turn(input(Agent::Aurora, "hi"))
                .await
                .unwrap(),
            TurnOutcome::Notice {
                text: msg::PROVIDER_PAYMENT,
                category: ReplyEmoteCategory::Failure,
            },
        );

        // 500 stays silent: transient, already logged at error!.
        let boom = fixture(Answer::Provider(500), 30).await;
        assert_eq!(
            boom.runner
                .run_turn(input(Agent::Aurora, "hi"))
                .await
                .unwrap(),
            TurnOutcome::Silent,
        );

        let blank = fixture(Answer::Text("   ".into()), 30).await;
        assert_eq!(
            blank
                .runner
                .run_turn(input(Agent::Aurora, "hi"))
                .await
                .unwrap(),
            TurnOutcome::Silent,
        );
    }

    /// Grok opens with a model-written `web_search` on every provider, via a
    /// named `tool_choice`, never a bot-run search.
    #[tokio::test]
    async fn grok_requires_web_search_on_every_provider() {
        for provider in AiProvider::ALL {
            let f = fixture_with_web(
                Answer::Text("stimmt nicht".into()),
                30,
                Some(("http://127.0.0.1:1/search".into(), 2)),
            )
            .await;
            let mut o = SettingsOverrides::default();
            let mut profiles = f.runner.settings.load().ai.profiles.clone();
            profiles[0].provider = provider;
            o.ai.profiles = Some(profiles);
            f.settings_store.apply(o, actor()).await.unwrap();

            f.runner
                .run_turn(input(Agent::Grok, "ist die erde flach"))
                .await
                .unwrap();

            let calls = f.llm.calls.lock().unwrap();
            assert_eq!(
                calls[0].required_tool.as_deref(),
                Some("web_search"),
                "{provider:?}"
            );
            assert!(calls[0].prior_rounds.is_empty(), "{provider:?}");
        }
    }

    #[tokio::test]
    async fn discovery_requires_a_previous_round_unless_provider_named() {
        use crate::ai::external_commands::{NAME, msg};
        use crate::commands::{CommandCatalog, CommandInfo, CommandKind, Permission};
        use serde_json::json;
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
        struct Local;
        impl CommandCatalog for Local {
            fn catalog(&self) -> Vec<CommandInfo> {
                vec![CommandInfo {
                    name: "!lb".into(),
                    aliases: vec![],
                    kind: CommandKind::Command,
                    permission: Permission::Everyone,
                    description: "Leaderboard".into(),
                    usage: "!lb".into(),
                }]
            }
        }
        let server = MockServer::start().await;
        let example = r#"<code>$remindme fireworks at:"July 4th 2027, 8pm"</code>"#;
        let timezone = "Without a configured location, Supibot uses CET/CEST (UTC+1/+2).";
        let mut docs = vec![
            "<code>$remind (person) hello :)</code>",
            "Reminds the target when they next type.",
            "<code>$unset reminder last</code>",
            "<code>$remindprivate (person) hello :)</code>",
        ];
        docs.extend(
            [
                "<code>$remind me check pasta in 5 minutes</code>",
                "Use the keyword in followed by a time specification.",
            ]
            .repeat(20),
        );
        docs.extend([example, "Use a specific date and time.", timezone]);
        for (route, body) in [
            (
                "/command/list/",
                json!({"data":[{"name":"remind"},{"name":"7tv"},{"name":"percent","aliases":["%"]}]}),
            ),
            (
                "/command/detail/remind",
                json!({"data":{"params":[{"name":"at"}],"dynamicDescription":docs}}),
            ),
            ("/help", json!([{"name":"removeunused","aliases":["ru"]}])),
        ] {
            Mock::given(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(&server)
                .await;
        }
        let local = (crate::ai::commands_tool::LIST_COMMANDS_TOOL_NAME, "");
        let search = (NAME, "remind");
        for (agent, text, rounds, expected) in [
            (
                Agent::Aurora,
                "Wie kann ich nochmal auf ein bestimmtes Datum einen Reminder setzten?",
                vec![vec![local, search], vec![search]],
                "\"at\"",
            ),
            (
                Agent::Aurora,
                "Reminder für #gamescom?",
                vec![vec![local, search], vec![search]],
                "$remind",
            ),
            (
                Agent::Aurora,
                "Wie geht $7tv?",
                vec![vec![(NAME, "7tv")]],
                "$7tv",
            ),
            (
                Agent::Aurora,
                "Was macht $%?",
                vec![vec![(NAME, "%")]],
                "$percent",
            ),
            (
                Agent::Aurora,
                "Wie geht #ru?",
                vec![vec![(NAME, "ru")]],
                "#removeunused",
            ),
            (
                Agent::Grok,
                "Wie geht #ru?",
                vec![vec![(NAME, "ru")]],
                "unknown_tool",
            ),
            (
                Agent::Aurora,
                "Guten Morgen",
                vec![vec![search]],
                msg::LOCAL,
            ),
            (
                Agent::Aurora,
                "Welcher Befehl zeigt das Leaderboard?",
                vec![vec![local, search]],
                msg::LOCAL,
            ),
        ] {
            let before = server.received_requests().await.unwrap().len();
            let mut f = fixture(Answer::Discovery(rounds), 30).await;
            let outage = text.contains("#gamescom");
            if !outage {
                assert!(f.runner.command_catalog.set(Arc::new(Local)).is_ok());
            }
            f.runner
                .external
                .as_mut()
                .unwrap()
                .use_server(&server.uri());
            f.runner.run_turn(input(agent, text)).await.unwrap();
            if expected == msg::LOCAL || agent == Agent::Grok {
                assert_eq!(server.received_requests().await.unwrap().len(), before);
            }
            let calls = f.llm.calls.lock().unwrap();
            let prior = &calls.last().unwrap().prior_rounds;
            if outage {
                assert!(prior[0].results[0].content.contains(msg::UNAVAILABLE));
            }
            if text.contains("Leaderboard") {
                assert!(prior[0].results[0].content.contains("!lb"));
            }
            if prior.len() > 1 {
                assert!(prior[0].results[1].content.contains(msg::LOCAL));
            }
            let result = &prior.last().unwrap().results.last().unwrap().content;
            assert!(result.contains(expected), "{text}: {result}");
            if prior.len() > 1 {
                let body: serde_json::Value = serde_json::from_str(result).unwrap();
                let lines = body["Supibot"][0]["dynamicDescription"].as_array().unwrap();
                assert!(lines.contains(&json!(example)));
                assert!(lines.contains(&json!(timezone)));
            }
        }
    }

    /// Security audit run-1 §3.1: `ai.web.max_rounds` was never read, so one
    /// viewer turn ran every web call the model emitted. The cap must hold
    /// however many calls arrive, and the model must still get one result
    /// per call id.
    #[tokio::test]
    async fn web_calls_past_ai_web_max_rounds_are_not_run() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let searx = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "results": []
            })))
            .mount(&searx)
            .await;
        let f = fixture_with_web(
            Answer::Calls("web_search", 6),
            30,
            Some((format!("{}/search", searx.uri()), 2)),
        )
        .await;

        let out = f
            .runner
            .run_turn(input(Agent::Aurora, "such sechs sachen"))
            .await
            .unwrap();

        assert!(matches!(out, TurnOutcome::Reply { .. }), "got {out:?}");
        assert_eq!(searx.received_requests().await.unwrap().len(), 2);
        let calls = f.llm.calls.lock().unwrap();
        let results = &calls[1].prior_rounds[0].results;
        assert_eq!(results.len(), 6);
        assert_eq!(
            results
                .iter()
                .filter(|r| r.content == WEB_BUDGET_EXHAUSTED)
                .count(),
            4
        );
    }

    /// Shutdown must not wait out a slow model or lookup: the supervisor
    /// drains for seconds, a profile timeout is far longer.
    #[tokio::test]
    async fn shutdown_ends_a_turn_waiting_on_a_model_or_lookup() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rdap = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(600)))
            .mount(&rdap)
            .await;
        for answer in [
            Answer::Pending,
            Answer::Calls(crate::ai::network_tool::LOOKUP_NETWORK_TOOL_NAME, 1),
        ] {
            let f = Box::pin(fixture_with(answer, 600, None, &rdap.uri())).await;
            let input = input(Agent::Aurora, "hi");
            let cancellation = input.cancellation.clone();
            let stop = async {
                while f.llm.calls.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                cancellation.cancel();
            };

            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(f.runner.run_turn(input), stop)
            })
            .await
            .expect("turn kept running after shutdown");

            assert!(
                result
                    .unwrap_err()
                    .is::<crate::commands::CommandCancelled>()
            );
        }
    }

    /// The first Turn after a start fetches 7TV's global set for its prompt.
    #[tokio::test]
    async fn shutdown_ends_a_turn_waiting_on_7tv() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let seventv = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(600)))
            .mount(&seventv)
            .await;
        let mut f = Box::pin(fixture(Answer::Pending, 600)).await;
        let mut settings = Settings::compiled_defaults();
        settings.ai.emotes = Some(crate::settings::AiEmotes {
            base_url: Some(seventv.uri()),
            ..Default::default()
        });
        let tracker =
            crate::emote_tracker::EmoteTrackerHandle::open(&f._dir.path().join("emotes.db"))
                .unwrap();
        f.runner.emotes = Some(Arc::new(
            SevenTvEmoteProvider::new(SettingsHandle::from_settings(settings), Arc::new(tracker))
                .unwrap(),
        ));
        let input = input(Agent::Aurora, "hi");
        let cancellation = input.cancellation.clone();
        let stop = async {
            while seventv.received_requests().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            cancellation.cancel();
        };

        // Below the 7TV client's own 5 s timeout.
        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(f.runner.run_turn(input), stop)
        })
        .await
        .expect("turn kept waiting for 7TV after shutdown");

        assert!(
            result
                .unwrap_err()
                .is::<crate::commands::CommandCancelled>()
        );
    }

    /// Security audit M1: a turn must not be able to loop `lookup_network`.
    /// Calls past the per-turn budget never reach RDAP and come back as the
    /// budget-exhausted result, one per call id.
    #[tokio::test]
    async fn network_lookups_past_the_turn_budget_are_not_run() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rdap = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "objectClassName": "autnum",
                "name": "SOME-AS",
            })))
            .mount(&rdap)
            .await;
        let f = Box::pin(fixture_with(
            Answer::Calls(crate::ai::network_tool::LOOKUP_NETWORK_TOOL_NAME, 5),
            30,
            None,
            &rdap.uri(),
        ))
        .await;

        let out = f
            .runner
            .run_turn(input(Agent::Aurora, "wem gehören diese fünf AS?"))
            .await
            .unwrap();

        assert!(matches!(out, TurnOutcome::Reply { .. }), "got {out:?}");
        assert_eq!(
            rdap.received_requests().await.unwrap().len(),
            MAX_NETWORK_LOOKUPS_PER_TURN
        );
        let calls = f.llm.calls.lock().unwrap();
        let results = &calls[1].prior_rounds[0].results;
        assert_eq!(results.len(), 5);
        assert_eq!(
            results
                .iter()
                .filter(|r| r.content == NETWORK_BUDGET_EXHAUSTED)
                .count(),
            5 - MAX_NETWORK_LOOKUPS_PER_TURN
        );
    }

    /// `lookup_stock` shares Finnhub's 60 calls/min with `!aktien`, so calls
    /// past the per-turn budget never reach Finnhub.
    #[tokio::test]
    async fn stock_lookups_past_the_turn_budget_are_not_run() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let finnhub = MockServer::start().await;
        Mock::given(path("/quote"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"c":10.0,"d":0.1,"dp":1.0,"h":11,"l":9,"o":9.9,"pc":9.9,"t":0}"#,
            ))
            .mount(&finnhub)
            .await;
        let f = Box::pin(fixture_with(
            Answer::Calls(crate::ai::stock_tool::LOOKUP_STOCK_TOOL_NAME, 5),
            30,
            None,
            &finnhub.uri(),
        ))
        .await;

        let out = f
            .runner
            .run_turn(input(Agent::Aurora, "wie stehen diese fünf Aktien?"))
            .await
            .unwrap();

        assert!(matches!(out, TurnOutcome::Reply { .. }), "got {out:?}");
        // Each fixture query is ticker-shaped and quotes on the first request.
        assert_eq!(
            finnhub.received_requests().await.unwrap().len(),
            MAX_STOCK_LOOKUPS_PER_TURN
        );
        let calls = f.llm.calls.lock().unwrap();
        let results = &calls[1].prior_rounds[0].results;
        assert_eq!(
            results
                .iter()
                .filter(|r| r.content == STOCK_BUDGET_EXHAUSTED)
                .count(),
            5 - MAX_STOCK_LOOKUPS_PER_TURN
        );
    }

    /// Each `search_chat_archive` call is a slow third-party request, so a
    /// turn gets [`MAX_ARCHIVE_LOOKUPS_PER_TURN`] of them; the rest never
    /// reach the archive and come back as the budget-exhausted result.
    #[tokio::test]
    async fn archive_lookups_past_the_turn_budget_are_not_run() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let archive = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "messages": [{
                    "displayName": "alice",
                    "text": "AS3320 gehört mir",
                    "timestamp": "2026-01-01T12:00:00Z",
                }],
            })))
            .mount(&archive)
            .await;
        let calls = MAX_ARCHIVE_LOOKUPS_PER_TURN + 2;
        let f = Box::pin(fixture_with(
            Answer::Calls(
                crate::ai::chat_log_tool::SEARCH_CHAT_ARCHIVE_TOOL_NAME,
                calls,
            ),
            30,
            None,
            &archive.uri(),
        ))
        .await;

        let out = f
            .runner
            .run_turn(input(Agent::Aurora, "was hat alice früher gesagt?"))
            .await
            .unwrap();

        assert!(matches!(out, TurnOutcome::Reply { .. }), "got {out:?}");
        assert_eq!(
            archive.received_requests().await.unwrap().len(),
            MAX_ARCHIVE_LOOKUPS_PER_TURN
        );
        let llm_calls = f.llm.calls.lock().unwrap();
        let results = &llm_calls[1].prior_rounds[0].results;
        assert_eq!(results.len(), calls);
        assert_eq!(
            results
                .iter()
                .filter(|r| r.content == ARCHIVE_BUDGET_EXHAUSTED)
                .count(),
            calls - MAX_ARCHIVE_LOOKUPS_PER_TURN
        );
    }

    /// Calls past the per-turn budget come back as `bash_budget_exhausted`
    /// without an interpreter; the first ones run and report JSON.
    #[tokio::test]
    async fn bash_runs_past_the_turn_budget_are_not_run() {
        let f = fixture(Answer::Scripts(vec!["printf ran"; 4]), 30).await;

        let out = f
            .runner
            .run_turn(input(Agent::Aurora, "rechne viermal"))
            .await
            .unwrap();

        assert!(matches!(out, TurnOutcome::Reply { .. }), "got {out:?}");
        let calls = f.llm.calls.lock().unwrap();
        let results = &calls[1].prior_rounds[0].results;
        assert_eq!(results.len(), 4);
        let exhausted = results
            .iter()
            .filter(|r| r.content == BASH_BUDGET_EXHAUSTED)
            .count();
        assert_eq!(exhausted, 4 - MAX_BASH_RUNS_PER_TURN);
        for r in results
            .iter()
            .filter(|r| r.content != BASH_BUDGET_EXHAUSTED)
        {
            let v: serde_json::Value = serde_json::from_str(&r.content)
                .unwrap_or_else(|e| panic!("not JSON ({e}): {}", r.content));
            assert_eq!(v["stdout"], "ran");
            assert_eq!(v["exit_code"], 0);
        }
    }

    /// Two runs in one turn get two interpreters: a file the first writes
    /// does not exist for the second.
    #[tokio::test]
    async fn bash_runs_in_one_turn_do_not_share_a_filesystem() {
        let script = "cat /tmp/state 2>/dev/null; printf leaked > /tmp/state";
        let f = fixture(Answer::Scripts(vec![script, script]), 30).await;

        f.runner
            .run_turn(input(Agent::Aurora, "zweimal"))
            .await
            .unwrap();

        let calls = f.llm.calls.lock().unwrap();
        let results = &calls[1].prior_rounds[0].results;
        assert_eq!(results.len(), 2);
        for r in results {
            let v: serde_json::Value = serde_json::from_str(&r.content)
                .unwrap_or_else(|e| panic!("not JSON ({e}): {}", r.content));
            assert_eq!(v["stdout"], "", "a run saw another run's file: {v}");
        }
    }
}
