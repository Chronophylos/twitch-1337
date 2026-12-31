//! Cross-field and semantic validation for a resolved `Settings` snapshot.
//! Constant per-knob ranges live on the fields (`#[knob(min, max)]`) and run
//! first through `Knobs::check_knob_ranges`.

use std::collections::BTreeSet;

use super::knob::Knobs;
use super::provider::Efforts;
use super::spoiler::is_valid_game_name;
use super::{AiProvider, AiSettings, FieldError, ProfileKind, ReplyEmotesSettings, Settings};
use crate::ai::proactive::Mode;
use crate::util::net::is_blocked_host_literal;

/// Bootstrap-side context required for cross-field validation. `channel`
/// is the IRC channel from config.toml, used to enforce that
/// `twitch.admin_channel` differs from it.
#[derive(Debug, Clone)]
pub struct ValidationContext {
    pub channel: String,
}

impl Settings {
    pub fn validate(&self, ctx: &ValidationContext) -> Result<(), Vec<FieldError>> {
        let mut errs = self.validate_with(ctx, true).err().unwrap_or_default();
        validate_alert_poll_intervals(&self.alerts, &mut errs);
        validate_schedule_saves(&self.schedules, &mut errs);
        validate_admin_channel_login(self.twitch.admin_channel.as_deref(), &mut errs);
        if errs.is_empty() { Ok(()) } else { Err(errs) }
    }

    /// Boot-time validation keeps rejecting malformed values but tolerates
    /// agent pointers whose profile row disappeared, alert poll intervals at
    /// or above `alerts.max_age_secs`, and interval schedules over 24 h or
    /// with no slot in their active window (a file saved before those rules
    /// must still start the bot; humantime wrote `"2days"`). Runtime
    /// resolution skips only that agent; every save
    /// still uses [`Self::validate`] as the hard gate.
    pub(crate) fn validate_for_load(&self, ctx: &ValidationContext) -> Result<(), Vec<FieldError>> {
        self.validate_with(ctx, false)
    }

    fn validate_with(
        &self,
        ctx: &ValidationContext,
        validate_agent_profile_targets: bool,
    ) -> Result<(), Vec<FieldError>> {
        let mut errs = Vec::new();
        self.check_knob_ranges("", &mut errs);
        validate_reply_emotes(&self.reply_emotes, &mut errs);
        validate_ai(&self.ai, validate_agent_profile_targets, &mut errs);
        validate_spoiler(self, validate_agent_profile_targets, &mut errs);
        validate_feedback(self, validate_agent_profile_targets, &mut errs);
        validate_proactive(self, validate_agent_profile_targets, &mut errs);
        validate_council(self, validate_agent_profile_targets, &mut errs);
        if !super::reupload::EXPIRES_DAYS_CHOICES.contains(&self.reupload.expires_days) {
            errs.push(FieldError {
                field: "reupload.expires_days".into(),
                message: "must be one of 1, 7, 30, 90, 180, 365 or 0 (never)".into(),
            });
        }
        let referral = &self.link_correction.xnotme_referral;
        if referral.len() > 64
            || !referral
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            errs.push(FieldError {
                field: "link_correction.xnotme_referral".into(),
                message: "must be empty or at most 64 chars: a-z, A-Z, 0-9, - _".into(),
            });
        }
        if self.volanta.pilots.len() > super::volanta::MAX_PILOTS {
            errs.push(FieldError {
                field: "volanta.pilots".into(),
                message: format!("at most {} pilots", super::volanta::MAX_PILOTS),
            });
        }
        let mut seen_pilots = std::collections::HashSet::new();
        for (idx, name) in self.volanta.pilots.iter().enumerate() {
            if !super::volanta::is_valid_username(name) {
                errs.push(FieldError {
                    field: format!("volanta.pilots[{idx}]"),
                    message: "Volanta username: 1-32 letters, digits, _ - .".into(),
                });
            } else if !seen_pilots.insert(name.to_ascii_lowercase()) {
                errs.push(FieldError {
                    field: format!("volanta.pilots[{idx}]"),
                    message: "duplicate pilot".into(),
                });
            }
        }
        if let Some(v) = self.twitch.admin_channel.as_deref() {
            let t = v.trim();
            if t.is_empty() {
                errs.push(FieldError {
                    field: "twitch.admin_channel".into(),
                    message: "must not be blank when set".into(),
                });
            } else if t == ctx.channel {
                errs.push(FieldError {
                    field: "twitch.admin_channel".into(),
                    message: format!("must differ from twitch.channel ({:?})", ctx.channel),
                });
            }
        }
        for (idx, id) in self.twitch.hidden_admins.iter().enumerate() {
            if id.trim().is_empty() {
                errs.push(FieldError {
                    field: format!("twitch.hidden_admins[{idx}]"),
                    message: "must not be blank".into(),
                });
            }
        }
        for (idx, id) in self.twitch.viewer_allowlist.iter().enumerate() {
            if id.trim().is_empty() {
                errs.push(FieldError {
                    field: format!("twitch.viewer_allowlist[{idx}]"),
                    message: "must not be blank".into(),
                });
            }
        }
        for (idx, id) in self.twitch.emote_usage_deny_list.iter().enumerate() {
            if id.trim().is_empty() {
                errs.push(FieldError {
                    field: format!("twitch.emote_usage_deny_list[{idx}]"),
                    message: "must not be blank".into(),
                });
            }
        }
        let potat = &self.emote_tracker.potat_attribution;
        if potat.enabled && potat.potat_7tv_user_id.trim().is_empty() {
            errs.push(FieldError {
                field: "emote_tracker.potat_attribution.potat_7tv_user_id".into(),
                message: "must not be blank when attribution is enabled".into(),
            });
        }
        if self.aviationstack.enabled {
            if reqwest::Url::parse(&self.aviationstack.base_url).is_err() {
                errs.push(FieldError {
                    field: "aviationstack.base_url".into(),
                    message: format!(
                        "must be a valid URL (got {:?})",
                        self.aviationstack.base_url
                    ),
                });
            }
            if self.aviationstack.timeout_secs == 0 {
                errs.push(FieldError {
                    field: "aviationstack.timeout_secs".into(),
                    message: "must be > 0".into(),
                });
            }
        }
        // Schedules
        let mut seen_names: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (idx, sc) in self.schedules.iter().enumerate() {
            let prefix = format!("schedules[{idx}]");
            // Per-row validation lives on `Schedule`.
            errs.extend(sc.validate(&prefix));
            // Uniqueness check (cross-row, so it stays here).
            if !sc.name.trim().is_empty() && !seen_names.insert(sc.name.trim()) {
                errs.push(FieldError {
                    field: format!("{prefix}.name"),
                    message: format!("another schedule is already named {:?}", sc.name.trim()),
                });
            }
        }
        validate_alerts(&self.alerts, &mut errs);
        validate_command_execution(&self.commands.execution, &mut errs);
        validate_observability(&self.observability, &mut errs);
        if errs.is_empty() { Ok(()) } else { Err(errs) }
    }
}

/// Save-only: the IRC client refuses to join anything that is not a Twitch
/// login, and `admin_channel` is applied at the next start, so a bad value
/// would only surface as a failed boot. Not part of the load check, so a file
/// saved before this rule still boots (startup skips the channel instead).
fn validate_admin_channel_login(admin_channel: Option<&str>, errs: &mut Vec<FieldError>) {
    let Some(v) = admin_channel.filter(|v| !v.trim().is_empty()) else {
        return;
    };
    if twitch_irc::validate::validate_login(v).is_err() {
        errs.push(FieldError {
            field: "twitch.admin_channel".into(),
            message: "must be a Twitch login: 1-25 of a-z, 0-9, _ (no #, no uppercase)".into(),
        });
    }
}

fn validate_reply_emotes(settings: &ReplyEmotesSettings, errs: &mut Vec<FieldError>) {
    let pools = [
        ("reply_emotes.invalid", settings.invalid.as_slice()),
        ("reply_emotes.denied", settings.denied.as_slice()),
        ("reply_emotes.cooldown", settings.cooldown.as_slice()),
        ("reply_emotes.timeout", settings.timeout.as_slice()),
        ("reply_emotes.limit", settings.limit.as_slice()),
        ("reply_emotes.failure", settings.failure.as_slice()),
        ("reply_emotes.unavailable", settings.unavailable.as_slice()),
    ];

    for (field, pool) in pools {
        if pool.len() > 20 {
            errs.push(FieldError {
                field: field.into(),
                message: format!("must contain at most 20 entries (got {})", pool.len()),
            });
        }

        let mut seen = BTreeSet::new();
        for emote in pool {
            push_emote_token_errors(field, emote, errs);
            if !seen.insert(emote) {
                errs.push(FieldError {
                    field: field.into(),
                    message: format!("duplicate entry {emote:?}"),
                });
            }
        }
    }
}

/// One emote is one chat token: non-empty, no whitespace or control
/// characters, at most 25 characters.
fn push_emote_token_errors(field: &str, emote: &str, errs: &mut Vec<FieldError>) {
    let mut push = |message: &str| {
        errs.push(FieldError {
            field: field.into(),
            message: message.into(),
        });
    };
    if emote.is_empty() {
        push("entries must not be empty");
    }
    if emote
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        push("entries must be single tokens without whitespace or control characters");
    }
    if emote.chars().count() > 25 {
        push("entries must contain at most 25 characters");
    }
}

/// `council.rat.guard_profile` is an optional Chat-profile pointer: empty
/// turns chat delivery off. Like the agent pointers, the target check only
/// gates saves.
fn validate_council(s: &Settings, validate_profile_target: bool, errs: &mut Vec<FieldError>) {
    let rat = &s.council.rat;
    for (field, emote) in [
        ("council.rat.emotes.working", rat.emotes.working.as_str()),
        ("council.rat.emotes.sleeping", rat.emotes.sleeping.as_str()),
        ("council.rat.emotes.stern", rat.emotes.stern.as_str()),
        ("council.rat.emotes.shake", rat.emotes.shake.as_str()),
    ] {
        push_emote_token_errors(field, emote, errs);
    }
    let name = rat.guard_profile.as_str();
    if !validate_profile_target || name.is_empty() {
        return;
    }
    let field = "council.rat.guard_profile";
    match s.ai.by_name(name) {
        None => errs.push(FieldError {
            field: field.into(),
            message: format!("no profile named {name:?}"),
        }),
        Some(p) if p.kind != ProfileKind::Chat => errs.push(FieldError {
            field: field.into(),
            message: format!("{name:?} is a decision profile; pick a chat profile"),
        }),
        Some(_) => {}
    }
}

fn validate_ai(ai: &AiSettings, validate_agent_profile_targets: bool, errs: &mut Vec<FieldError>) {
    fn err(errs: &mut Vec<FieldError>, field: &str, msg: String) {
        errs.push(FieldError {
            field: field.into(),
            message: msg,
        });
    }

    if ai.aurora.persona_name.trim().is_empty() {
        err(errs, "ai.aurora.persona_name", "must not be empty".into());
    }
    if ai.grok.persona_name.trim().is_empty() {
        err(errs, "ai.grok.persona_name", "must not be empty".into());
    }
    if ai.aurora.reply_target_chars > ai.aurora.reply_soft_chars {
        err(
            errs,
            "ai.aurora.reply_target_chars",
            format!(
                "must be <= reply_soft_chars ({} > {})",
                ai.aurora.reply_target_chars, ai.aurora.reply_soft_chars
            ),
        );
    }
    if ai.aurora.reply_soft_chars > ai.aurora.reply_hard_chars {
        err(
            errs,
            "ai.aurora.reply_soft_chars",
            format!(
                "must be <= reply_hard_chars ({} > {})",
                ai.aurora.reply_soft_chars, ai.aurora.reply_hard_chars
            ),
        );
    }
    if ai.recap.merge_width < 2 || ai.recap.merge_width > ai.recap.max_notes {
        err(
            errs,
            "ai.recap.merge_width",
            format!(
                "must be 2..=max_notes (got {} vs max_notes {})",
                ai.recap.merge_width, ai.recap.max_notes
            ),
        );
    }
    if ai.history.length > 0 && ai.history.length < ai.history.n.saturating_add(ai.recap.batch_size)
    {
        err(
            errs,
            "ai.history.length",
            format!(
                "must be >= n + batch_size ({} < {} + {})",
                ai.history.length, ai.history.n, ai.recap.batch_size
            ),
        );
    }
    let fixed = ai.memory.soul_bytes.checked_add(ai.memory.lore_bytes);
    if fixed.is_none_or(|fixed| ai.memory.inject_byte_budget < fixed) {
        err(
            errs,
            "ai.memory.inject_byte_budget",
            "must be >= soul_bytes + lore_bytes".into(),
        );
    }
    for (field, value) in [
        ("ai.dreamer.run_at", ai.dreamer.run_at.as_str()),
        ("ai.emotes_agent.run_at", ai.emotes_agent.run_at.as_str()),
    ] {
        if jiff::civil::Time::strptime("%H:%M", value).is_err() {
            err(errs, field, format!("must be HH:MM (got {value:?})"));
        }
    }
    if ai.profiles.is_empty() {
        err(
            errs,
            "ai.profiles",
            "at least one profile is required".into(),
        );
    }
    // Agents drive an `LlmClient`; a Decision profile has none (ADR-0010).
    let require_chat = |errs: &mut Vec<FieldError>, field: &str, name: &str| {
        if ai
            .by_name(name)
            .is_some_and(|p| p.kind == ProfileKind::Decision)
        {
            err(
                errs,
                field,
                format!("{name:?} is a decision profile; pick a chat profile"),
            );
        }
    };
    for (field, name) in [
        ("ai.aurora.profile", ai.aurora.profile.as_str()),
        ("ai.grok.profile", ai.grok.profile.as_str()),
        ("ai.dreamer.profile", ai.dreamer.profile.as_str()),
        ("ai.emotes_agent.profile", ai.emotes_agent.profile.as_str()),
        ("ai.media.profile", ai.media.profile.as_str()),
    ] {
        if name.trim().is_empty() {
            err(errs, field, "must not be empty".into());
        } else if validate_agent_profile_targets && ai.by_name(name).is_none() {
            err(errs, field, format!("no profile named {name:?}"));
        } else if validate_agent_profile_targets {
            require_chat(errs, field, name);
        }
    }
    if let Some(name) = ai.recap.profile.as_deref() {
        if name.trim().is_empty() {
            err(
                errs,
                "ai.recap.profile",
                "must be non-blank when set".into(),
            );
        } else if validate_agent_profile_targets && ai.by_name(name).is_none() {
            err(
                errs,
                "ai.recap.profile",
                format!("no profile named {name:?}"),
            );
        } else if validate_agent_profile_targets {
            require_chat(errs, "ai.recap.profile", name);
        }
    }

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for (idx, p) in ai.profiles.iter().enumerate() {
        let at = |f: &str| format!("ai.profiles[{idx}].{f}");
        let caps = p.provider.caps();

        if p.name.trim().is_empty() {
            err(errs, &at("name"), "must not be blank".into());
        } else if !seen.insert(p.name.as_str()) {
            err(
                errs,
                &at("name"),
                format!("duplicate profile name {:?}", p.name),
            );
        }
        if validate_agent_profile_targets && let Some(name) = p.fallback.as_deref() {
            let field = at("fallback");
            if name == p.name {
                err(errs, &field, "must be another profile".into());
            } else if ai.by_name(name).is_none() {
                err(errs, &field, format!("no profile named {name:?}"));
            } else {
                require_chat(errs, &field, name);
            }
        }
        if p.kind == ProfileKind::Decision {
            if p.provider != AiProvider::OpenRouter {
                err(
                    errs,
                    &at("provider"),
                    "decision profiles require the open_router provider".into(),
                );
            }
            if p.reasoning_effort.is_some() {
                err(
                    errs,
                    &at("reasoning_effort"),
                    "must be unset for a decision profile".into(),
                );
            }
            if p.service_tier.is_some() {
                err(
                    errs,
                    &at("service_tier"),
                    "must be unset for a decision profile".into(),
                );
            }
        }
        if p.timeout == 0 || p.timeout > 600 {
            err(errs, &at("timeout"), "must be between 1 and 600".into());
        }
        match p.base_url.as_deref().map(str::trim) {
            None | Some("") => {
                if caps.default_base_url.is_none() {
                    err(
                        errs,
                        &at("base_url"),
                        format!(
                            "required for provider {:?} (no default)",
                            p.provider.as_str()
                        ),
                    );
                }
            }
            Some(u) => {
                if reqwest::Url::parse(u).is_err() {
                    err(errs, &at("base_url"), format!("not a valid URL: {u:?}"));
                }
            }
        }
        // Missing key names are a runtime resolve failure (`LlmRegistry`),
        // not a settings-file error. Requiring one here would refuse
        // every pre-named-keys settings.ron (profiles folded from
        // `ai.connection` have `key: None` and a leftover `[ai].api_key`).
        // `/ai-profiles` create/edit still refuse a blank key for every
        // OpenAI-family provider with a model set.
        if let Some(k) = p.key.as_deref()
            && k.trim().is_empty()
        {
            err(errs, &at("key"), "must be non-empty when set".into());
        }
        if let Some(v) = p.reasoning_effort.as_deref() {
            if v.trim().is_empty() {
                err(
                    errs,
                    &at("reasoning_effort"),
                    "must be non-empty when set".into(),
                );
            } else if !caps.allows_effort(v.trim()) {
                err(
                    errs,
                    &at("reasoning_effort"),
                    match caps.efforts {
                        Efforts::Fixed(list) => format!(
                            "{:?} does not accept {v:?} (allowed: {})",
                            p.provider.as_str(),
                            list.join(", ")
                        ),
                        Efforts::None | Efforts::FreeText => {
                            format!("{:?} has no reasoning effort setting", p.provider.as_str())
                        }
                    },
                );
            }
        }
        if let Some(v) = p.service_tier.as_deref() {
            let trimmed = v.trim();
            if !caps.service_tier {
                err(
                    errs,
                    &at("service_tier"),
                    format!("{:?} has no service tier setting", p.provider.as_str()),
                );
            } else if !matches!(trimmed, "flex" | "priority") {
                err(
                    errs,
                    &at("service_tier"),
                    format!("must be one of 'flex' | 'priority' (got {v:?})"),
                );
            }
        }
    }

    if let Some(chat_logs) = &ai.chat_logs {
        if reqwest::Url::parse(&chat_logs.base_url).is_err() {
            err(
                errs,
                "ai.chat_logs.base_url",
                format!("must be a valid URL (got {:?})", chat_logs.base_url),
            );
        }
        if !(0.0..=1.0).contains(&chat_logs.prefill_threshold) {
            err(
                errs,
                "ai.chat_logs.prefill_threshold",
                format!("must be 0.0..=1.0 (got {})", chat_logs.prefill_threshold),
            );
        }
        if ai.history.length == 0 {
            err(
                errs,
                "ai.chat_logs",
                "requires ai.history.length > 0".into(),
            );
        }
    }
    if let Some(web) = &ai.web
        && reqwest::Url::parse(&web.base_url).is_err()
    {
        err(
            errs,
            "ai.web.base_url",
            format!("must be a valid URL (got {:?})", web.base_url),
        );
    }
    // Not echoed: a rejected address may hold a password.
    if !reqwest::Url::parse(&ai.paste.base_url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && !is_blocked_host_literal(&url)
    }) {
        err(
            errs,
            "ai.paste.base_url",
            "must be a public https:// address without user name, ? or #".into(),
        );
    }
    if !super::ai::PASTE_EXPIRES.contains(&ai.paste.expires.as_str()) {
        err(
            errs,
            "ai.paste.expires",
            format!("must be one of {}", super::ai::PASTE_EXPIRES.join(", ")),
        );
    }
    if let Some(em) = &ai.emotes {
        if em.min_baseline_emotes > em.max_prompt_emotes {
            err(
                errs,
                "ai.emotes.min_baseline_emotes",
                "must be <= max_prompt_emotes".into(),
            );
        }
        // Pinned core is injected before scoring/baseline; if it alone exceeds
        // the window cap there is no room left for any scored or baseline emote.
        // (Names absent from the glossary are dropped with a warning at the
        // provider, not rejected here — see SevenTvEmoteProvider.)
        if em.pinned_emotes.len() > em.max_prompt_emotes {
            err(
                errs,
                "ai.emotes.pinned_emotes",
                format!(
                    "must have <= max_prompt_emotes entries (got {}, max {})",
                    em.pinned_emotes.len(),
                    em.max_prompt_emotes
                ),
            );
        }
        if let Some(url) = em.base_url.as_deref()
            && url.trim().is_empty()
        {
            err(
                errs,
                "ai.emotes.base_url",
                "must be non-empty when set".into(),
            );
        }
    }
}

fn validate_spoiler(s: &Settings, validate_profile_target: bool, errs: &mut Vec<FieldError>) {
    let sp = &s.spoiler;
    if !is_valid_game_name(&sp.default_game) {
        errs.push(FieldError {
            field: "spoiler.default_game".into(),
            message: "must be 1-40 chars: letters, digits, spaces, : - '".into(),
        });
    }
    if validate_profile_target {
        validate_decision_pointer(s, "spoiler.profile", &sp.profile, errs);
    }
}

/// `feedback.profile` is an optional Decision-profile pointer, like
/// `spoiler.profile` (ADR-0010).
fn validate_feedback(s: &Settings, validate_profile_target: bool, errs: &mut Vec<FieldError>) {
    if validate_profile_target {
        validate_decision_pointer(s, "feedback.profile", &s.feedback.profile, errs);
    }
}

/// A running mode needs a Decision profile with a model. Whether its key
/// exists is only known at runtime, where a missing one stops the mode.
fn validate_proactive(s: &Settings, validate_profile_target: bool, errs: &mut Vec<FieldError>) {
    if !validate_profile_target {
        return;
    }
    let proactive = &s.ai.proactive;
    let field = "ai.proactive.profile";
    validate_decision_pointer(s, field, &proactive.profile, errs);
    if proactive.mode == Mode::Disabled {
        return;
    }
    let problem = if proactive.profile.is_empty() {
        "must name a decision profile while the mode on /aurora is not Disabled"
    } else if s
        .ai
        .by_name(&proactive.profile)
        .is_some_and(|p| p.model.trim().is_empty())
    {
        "this profile has no model"
    } else {
        return;
    };
    errs.push(FieldError {
        field: field.into(),
        message: problem.into(),
    });
}

/// Empty means the feature is off. Like the agent pointers, the target check
/// only gates saves; boot load stays lenient.
fn validate_decision_pointer(s: &Settings, field: &str, name: &str, errs: &mut Vec<FieldError>) {
    if name.is_empty() {
        return;
    }
    match s.ai.by_name(name) {
        None => errs.push(FieldError {
            field: field.into(),
            message: format!("no profile named {name:?}"),
        }),
        Some(p) if p.kind != ProfileKind::Decision => errs.push(FieldError {
            field: field.into(),
            message: format!("{name:?} is a chat profile; pick a decision profile"),
        }),
        Some(_) => {}
    }
}

fn validate_alerts(a: &crate::settings::AlertsSettings, errs: &mut Vec<FieldError>) {
    if crate::settings::alerts::class_rank(&a.solar.min_class).is_none() {
        errs.push(FieldError {
            field: "alerts.solar.min_class".into(),
            message: format!(
                "must be a GOES class like A, B, C, M, X or M6, M6.5 (got {:?})",
                a.solar.min_class
            ),
        });
    }
}

/// Save-time only, see [`Settings::validate_for_load`]. An event can be a full
/// interval old when its poll sees it; at or above the cutoff it would be
/// marked seen without ever reaching chat. F1 is exempt: it keeps its own
/// window up to the race start.
fn validate_alert_poll_intervals(a: &crate::settings::AlertsSettings, errs: &mut Vec<FieldError>) {
    for (field, poll_secs) in [
        ("alerts.quake.poll_secs", a.quake.poll_secs),
        ("alerts.solar.poll_secs", a.solar.poll_secs),
        ("alerts.cme.poll_secs", a.cme.poll_secs),
        ("alerts.radiation.poll_secs", a.radiation.poll_secs),
    ] {
        if poll_secs >= a.max_age_secs {
            errs.push(FieldError {
                field: field.into(),
                message: format!(
                    "must be below alerts.max_age_secs ({} s), or events are absorbed \
                     as stale before they are announced (got {poll_secs})",
                    a.max_age_secs
                ),
            });
        }
    }
}

/// Save-time only, see [`Settings::validate_for_load`]: an interval whose
/// slots all fall outside its active window would never fire, and one over
/// [`crate::schedule::MAX_INTERVAL`] only has the midnight slot.
fn validate_schedule_saves(schedules: &[crate::schedule::Schedule], errs: &mut Vec<FieldError>) {
    for (idx, sc) in schedules.iter().enumerate() {
        if let crate::schedule::Trigger::Interval { every, .. } = sc.trigger
            && every > crate::schedule::MAX_INTERVAL
        {
            errs.push(FieldError {
                field: format!("schedules[{idx}].trigger.every"),
                message: "must be at most 24 hours".into(),
            });
        }
        if !sc.trigger.has_slot_in_window() {
            errs.push(FieldError {
                field: format!("schedules[{idx}].trigger.active_from"),
                message: "no slot of this interval falls inside the active time window, so it \
                          would never fire; widen the window or shorten the interval"
                    .into(),
            });
        }
    }
}

/// The OTel filters are parsed by the same function the live reload uses, so
/// a saved string can never fail to apply.
fn validate_observability(o: &crate::settings::ObservabilitySettings, errs: &mut Vec<FieldError>) {
    for (field, directives) in [
        ("observability.otel.logs_filter", &o.otel.logs_filter),
        ("observability.otel.traces_filter", &o.otel.traces_filter),
    ] {
        if let Err(error) = crate::util::observability::parse_otel_filter(directives) {
            errs.push(FieldError {
                field: field.into(),
                message: format!(
                    "{error} (got {directives:?}; expected comma-separated \
                     `target=level` directives like `warn,twitch_1337=debug`)"
                ),
            });
        }
    }
}

/// A per-user or per-command limit above its global counterpart could never
/// be reached, so it is rejected instead of silently capped. The error names
/// the narrower knob, the one the owner most likely just raised.
fn validate_command_execution(
    e: &crate::settings::CommandExecutionSettings,
    errs: &mut Vec<FieldError>,
) {
    for (field, value, global_field, global) in [
        (
            "max_active_per_user",
            e.max_active_per_user,
            "max_active",
            e.max_active,
        ),
        (
            "max_active_per_command",
            e.max_active_per_command,
            "max_active",
            e.max_active,
        ),
        (
            "max_pending_per_user",
            e.max_pending_per_user,
            "max_pending",
            e.max_pending,
        ),
        (
            "max_pending_per_command",
            e.max_pending_per_command,
            "max_pending",
            e.max_pending,
        ),
    ] {
        if value > global {
            errs.push(FieldError {
                field: format!("commands.execution.{field}"),
                message: format!(
                    "must be <= commands.execution.{global_field} ({global}) (got {value})"
                ),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{AiChatLogs, AiEmotes, AiProfile, AiProvider, AiWeb, ProfileKind};

    type Edit = fn(&mut Settings);

    fn ctx() -> ValidationContext {
        ValidationContext {
            channel: "test".into(),
        }
    }

    fn field_errors(s: &Settings) -> Vec<FieldError> {
        s.validate(&ctx()).err().unwrap_or_default()
    }

    fn profile(provider: AiProvider) -> AiProfile {
        AiProfile {
            name: "p".into(),
            key: Some("k".into()),
            provider,
            base_url: Some("https://example.test/v1".into()),
            model: "m".into(),
            timeout: 30,
            reasoning_effort: None,
            service_tier: None,
            ..Default::default()
        }
    }

    fn decision_profile() -> AiProfile {
        AiProfile {
            name: "d".into(),
            kind: ProfileKind::Decision,
            ..profile(AiProvider::OpenRouter)
        }
    }

    fn with_profiles(list: Vec<AiProfile>, active: &str) -> Settings {
        let mut s = Settings::compiled_defaults();
        s.ai.profiles = list;
        s.ai.aurora.profile = active.to_string();
        s.ai.grok.profile = active.to_string();
        s.ai.dreamer.profile = active.to_string();
        s.ai.emotes_agent.profile = active.to_string();
        s.ai.media.profile = active.to_string();
        s
    }

    fn schedule(name: &str) -> crate::schedule::Schedule {
        crate::schedule::Schedule {
            ping: None,
            name: name.into(),
            message: "hi".into(),
            trigger: crate::schedule::Trigger::Interval {
                every: std::time::Duration::from_secs(3600),
                days: crate::schedule::WeekdaySet::default(),
                active_from: None,
                active_to: None,
            },
            start_date: None,
            end_date: None,
            enabled: true,
        }
    }

    /// Each edit breaks one rule on top of the compiled defaults; the save
    /// must flag that field.
    #[test]
    fn save_rejects_invalid_values() {
        let cases: &[(&str, Edit)] = &[
            // Knob ranges, one inside an optional section.
            ("cooldowns.spoiler", |s| s.cooldowns.spoiler = 0),
            ("ai.media.timeout", |s| s.ai.media.timeout = 0),
            ("ai.memory.inject_byte_budget", |s| {
                s.ai.memory.soul_bytes = usize::MAX;
                s.ai.memory.inject_byte_budget = usize::MAX;
            }),
            ("cooldowns.servers", |s| s.cooldowns.servers = 0),
            ("suspend.default_duration_secs", |s| {
                s.suspend.default_duration_secs = 0;
            }),
            ("spoiler.confidence_floor", |s| {
                s.spoiler.confidence_floor = 101;
            }),
            ("feedback.noise_floor", |s| s.feedback.noise_floor = 101),
            ("feedback.close_poll_secs", |s| {
                s.feedback.close_poll_secs = 59;
            }),
            ("emote_tracker.potat_attribution.window_secs", |s| {
                s.emote_tracker.potat_attribution.window_secs = 2;
            }),
            ("web.session_ttl_secs", |s| s.web.session_ttl_secs = 60),
            ("alerts.quake.min_mag_tenths", |s| {
                s.alerts.quake.min_mag_tenths = 500;
            }),
            ("ai.aurora.max_turn_rounds", |s| {
                s.ai.aurora.max_turn_rounds = 0;
            }),
            ("ai.aurora.reply_target_chars", |s| {
                s.ai.aurora.reply_target_chars = 0;
            }),
            ("ai.aurora.reply_hard_chars", |s| {
                s.ai.aurora.reply_hard_chars = 501;
            }),
            ("ai.dreamer.max_writes_per_turn", |s| {
                s.ai.dreamer.max_writes_per_turn = 0;
            }),
            ("ai.dreamer.max_writes_per_turn", |s| {
                s.ai.dreamer.max_writes_per_turn = 65;
            }),
            ("ai.web.max_rounds", |s| {
                s.ai.web = Some(AiWeb {
                    max_rounds: 12,
                    ..Default::default()
                });
            }),
            // Cross-field rules, one past the boundary.
            ("ai.aurora.reply_target_chars", |s| {
                s.ai.aurora.reply_target_chars = s.ai.aurora.reply_soft_chars + 1;
            }),
            ("ai.aurora.reply_soft_chars", |s| {
                s.ai.aurora.reply_soft_chars = s.ai.aurora.reply_hard_chars + 1;
            }),
            ("ai.recap.merge_width", |s| s.ai.recap.merge_width = 1),
            ("ai.recap.merge_width", |s| {
                s.ai.recap.merge_width = s.ai.recap.max_notes + 1;
            }),
            ("ai.history.length", |s| {
                s.ai.history.length = s.ai.history.n + s.ai.recap.batch_size - 1;
            }),
            ("ai.memory.inject_byte_budget", |s| {
                s.ai.memory.inject_byte_budget =
                    s.ai.memory.soul_bytes + s.ai.memory.lore_bytes - 1;
            }),
            ("ai.chat_logs.prefill_threshold", |s| {
                s.ai.chat_logs = Some(AiChatLogs {
                    prefill_threshold: 1.5,
                    ..Default::default()
                });
            }),
            ("ai.emotes.pinned_emotes", |s| {
                s.ai.emotes = Some(AiEmotes {
                    max_prompt_emotes: 2,
                    min_baseline_emotes: 0,
                    pinned_emotes: vec!["A".into(), "B".into(), "C".into()],
                    ..Default::default()
                });
            }),
            // Single-field rules.
            ("ai.aurora.persona_name", |s| {
                s.ai.aurora.persona_name = "  ".into();
            }),
            ("ai.grok.persona_name", |s| {
                s.ai.grok.persona_name = "  ".into();
            }),
            ("ai.recap.profile", |s| {
                s.ai.recap.profile = Some("  ".into());
            }),
            ("ai.dreamer.run_at", |s| {
                s.ai.dreamer.run_at = "not-a-time".into();
            }),
            ("ai.emotes_agent.run_at", |s| {
                s.ai.emotes_agent.run_at = "25:99".into();
            }),
            ("ai.profiles", |s| s.ai.profiles.clear()),
            ("ai.profiles[0].base_url", |s| {
                s.ai.profiles[0].base_url = Some("not a url".into());
            }),
            ("ai.profiles[0].service_tier", |s| {
                s.ai.profiles[0].service_tier = Some("turbo".into());
            }),
            ("ai.profiles[0].name", |s| {
                s.ai.profiles[0].name = "   ".into();
            }),
            ("ai.profiles[1].name", |s| {
                let same = s.ai.profiles[0].clone();
                s.ai.profiles.push(same);
            }),
            ("ai.profiles[1].provider", |s| {
                s.ai.profiles.push(AiProfile {
                    provider: AiProvider::OpenAi,
                    ..decision_profile()
                });
            }),
            ("ai.profiles[1].reasoning_effort", |s| {
                s.ai.profiles.push(AiProfile {
                    reasoning_effort: Some("high".into()),
                    ..decision_profile()
                });
            }),
            ("ai.profiles[1].service_tier", |s| {
                s.ai.profiles.push(AiProfile {
                    service_tier: Some("flex".into()),
                    ..decision_profile()
                });
            }),
            ("twitch.emote_usage_deny_list[1]", |s| {
                s.twitch.emote_usage_deny_list = vec!["ok".into(), "  ".into()];
            }),
            ("emote_tracker.potat_attribution.potat_7tv_user_id", |s| {
                s.emote_tracker.potat_attribution.potat_7tv_user_id = "  ".into();
            }),
            ("aviationstack.base_url", |s| {
                s.aviationstack.enabled = true;
                s.aviationstack.base_url = "not a url".into();
            }),
            ("ai.paste.base_url", |s| {
                s.ai.paste.base_url = "http://paste.example/".into();
            }),
            ("ai.paste.base_url", |s| {
                s.ai.paste.base_url = "https://me:pw@paste.example/".into();
            }),
            ("ai.paste.base_url", |s| {
                s.ai.paste.base_url = "https://paste.example/?x".into();
            }),
            ("ai.paste.base_url", |s| {
                s.ai.paste.base_url = "https://paste.example/#x".into();
            }),
            ("ai.paste.base_url", |s| {
                s.ai.paste.base_url = "https://192.168.0.1/".into();
            }),
            ("ai.paste.expires", |s| s.ai.paste.expires = "2weeks".into()),
            ("spoiler.default_game", |s| {
                s.spoiler.default_game = "x.".into();
            }),
            ("link_correction.xnotme_referral", |s| {
                s.link_correction.xnotme_referral = "abc&x=1".into();
            }),
            ("link_correction.xnotme_referral", |s| {
                s.link_correction.xnotme_referral = "a".repeat(65);
            }),
            ("alerts.solar.min_class", |s| {
                s.alerts.solar.min_class = "Q".into();
            }),
            ("schedules[1].name", |s| {
                s.schedules = vec![schedule("a"), schedule("a")];
            }),
        ];
        for (field, edit) in cases {
            let mut s = Settings::compiled_defaults();
            edit(&mut s);
            let errs = field_errors(&s);
            assert!(errs.iter().any(|e| e.field == *field), "{field}: {errs:?}");
        }
    }

    /// Each edit sits on a rule's boundary, or in a section that is off, on
    /// top of the compiled defaults; the save must pass.
    #[test]
    fn save_accepts_values_on_the_boundary() {
        let cases: &[(&str, Edit)] = &[
            ("range maxima are inclusive", |s| {
                s.spoiler.confidence_floor = 100;
                s.feedback.noise_floor = 100;
                s.feedback.close_poll_secs = 60;
            }),
            ("reply target == soft", |s| {
                s.ai.aurora.reply_target_chars = s.ai.aurora.reply_soft_chars;
            }),
            ("merge width 2", |s| s.ai.recap.merge_width = 2),
            ("merge width == max notes", |s| {
                s.ai.recap.merge_width = s.ai.recap.max_notes;
            }),
            ("history length == n + batch", |s| {
                s.ai.history.length = s.ai.history.n + s.ai.recap.batch_size;
            }),
            ("history length 0", |s| s.ai.history.length = 0),
            ("inject budget == soul + lore", |s| {
                s.ai.memory.inject_byte_budget = s.ai.memory.soul_bytes + s.ai.memory.lore_bytes;
            }),
            ("prefill threshold 0", |s| {
                s.ai.chat_logs = Some(AiChatLogs {
                    prefill_threshold: 0.0,
                    ..Default::default()
                });
            }),
            ("prefill threshold 1", |s| {
                s.ai.chat_logs = Some(AiChatLogs {
                    prefill_threshold: 1.0,
                    ..Default::default()
                });
            }),
            ("pinned emotes == max", |s| {
                s.ai.emotes = Some(AiEmotes {
                    max_prompt_emotes: 2,
                    min_baseline_emotes: 0,
                    pinned_emotes: vec!["PepeLa".into(), "okjj".into()],
                    ..Default::default()
                });
            }),
            ("disabled aviationstack skips its checks", |s| {
                s.aviationstack.enabled = false;
                s.aviationstack.base_url = "not a url".into();
                s.aviationstack.timeout_secs = 0;
            }),
            ("64-char referral code", |s| {
                s.link_correction.xnotme_referral = "aZ0-_123".repeat(8);
            }),
            ("admin channel login", |s| {
                s.twitch.admin_channel = Some("admin_chan42".into());
            }),
            ("zero pending disables queueing", |s| {
                let e = &mut s.commands.execution;
                e.max_pending = 0;
                e.max_pending_per_user = 0;
                e.max_pending_per_command = 0;
            }),
            ("paste service below a path", |s| {
                s.ai.paste.base_url = "https://example.org/privatebin".into();
            }),
            ("20 reply emotes per pool", |s| {
                s.reply_emotes.denied = (0..20).map(|n| format!("Emöte{n}")).collect();
            }),
        ];
        for (label, edit) in cases {
            let mut s = Settings::compiled_defaults();
            edit(&mut s);
            s.validate(&ctx())
                .unwrap_or_else(|e| panic!("{label}: {e:?}"));
        }
    }

    #[test]
    fn admin_channel_must_be_another_twitch_login() {
        for bad in [
            "",
            "test",
            "#admins",
            "Admins",
            " admins",
            "a".repeat(26).as_str(),
        ] {
            let mut s = Settings::compiled_defaults();
            s.twitch.admin_channel = Some(bad.into());
            let errs = field_errors(&s);
            assert!(
                errs.iter().any(|e| e.field == "twitch.admin_channel"),
                "{bad:?}: {errs:?}"
            );
        }
    }

    #[test]
    fn profile_pointers_need_an_existing_profile_of_the_right_kind_on_save_only() {
        type Point = fn(&mut Settings, String);
        // (field, setter, a profile of the right kind, one of the wrong kind, may be empty)
        let pointers: [(&str, Point, &str, &str, bool); 10] = [
            (
                "ai.proactive.profile",
                |s, to| s.ai.proactive.profile = to,
                "d",
                "p",
                true,
            ),
            (
                "ai.aurora.profile",
                |s, to| s.ai.aurora.profile = to,
                "p",
                "d",
                false,
            ),
            (
                "ai.grok.profile",
                |s, to| s.ai.grok.profile = to,
                "p",
                "d",
                false,
            ),
            (
                "ai.dreamer.profile",
                |s, to| s.ai.dreamer.profile = to,
                "p",
                "d",
                false,
            ),
            (
                "ai.emotes_agent.profile",
                |s, to| s.ai.emotes_agent.profile = to,
                "p",
                "d",
                false,
            ),
            (
                "ai.media.profile",
                |s, to| s.ai.media.profile = to,
                "p",
                "d",
                false,
            ),
            (
                "ai.recap.profile",
                |s, to| s.ai.recap.profile = Some(to),
                "p",
                "d",
                false,
            ),
            (
                "council.rat.guard_profile",
                |s, to| s.council.rat.guard_profile = to,
                "p",
                "d",
                true,
            ),
            (
                "spoiler.profile",
                |s, to| s.spoiler.profile = to,
                "d",
                "p",
                true,
            ),
            (
                "feedback.profile",
                |s, to| s.feedback.profile = to,
                "d",
                "p",
                true,
            ),
        ];
        for (field, point, right, wrong, may_be_empty) in pointers {
            let mut targets = vec![(right, true), (wrong, false), ("ghost", false)];
            if may_be_empty {
                targets.push(("", true));
            }
            for (target, ok) in targets {
                let mut s = with_profiles(
                    vec![profile(AiProvider::OpenRouter), decision_profile()],
                    "p",
                );
                s.ai.recap.profile = Some("p".into());
                point(&mut s, target.into());
                let errs = field_errors(&s);
                if ok {
                    assert!(errs.is_empty(), "{field} -> {target:?}: {errs:?}");
                } else {
                    assert!(
                        errs.iter().any(|e| e.field == field),
                        "{field} -> {target:?}: {errs:?}"
                    );
                }
                s.validate_for_load(&ctx())
                    .unwrap_or_else(|e| panic!("{field} -> {target:?}: {e:?}"));
            }
        }
    }

    #[test]
    fn a_fallback_is_another_chat_profile_on_save_only() {
        for (target, ok) in [("q", true), ("p", false), ("d", false), ("ghost", false)] {
            let mut p = profile(AiProvider::OpenRouter);
            p.fallback = Some(target.into());
            let mut q = profile(AiProvider::OpenRouter);
            q.name = "q".into();
            let s = with_profiles(vec![p, q, decision_profile()], "p");
            let errs = field_errors(&s);
            let refused = errs.iter().any(|e| e.field == "ai.profiles[0].fallback");
            assert_eq!(refused, !ok, "{target}: {errs:?}");
            s.validate_for_load(&ctx())
                .unwrap_or_else(|e| panic!("{target}: {e:?}"));
        }
    }

    #[test]
    fn a_running_proactive_mode_needs_a_profile_with_a_model_on_save_only() {
        for (mode, target, model, ok) in [
            (Mode::Disabled, "", "m", true),
            (Mode::Observe, "d", "m", true),
            (Mode::Observe, "", "m", false),
            (Mode::Observe, "d", " ", false),
            (Mode::Active, "", "m", false),
        ] {
            let mut decision = decision_profile();
            decision.model = model.into();
            let mut s = with_profiles(vec![profile(AiProvider::OpenRouter), decision], "p");
            s.ai.recap.profile = Some("p".into());
            s.ai.proactive.mode = mode;
            s.ai.proactive.profile = target.into();
            let errs = field_errors(&s);
            let refused = errs.iter().any(|e| e.field == "ai.proactive.profile");
            assert_eq!(refused, !ok, "{mode:?} {target:?} {model:?}: {errs:?}");
            s.validate_for_load(&ctx()).unwrap();
        }
    }

    #[test]
    fn council_emotes_must_be_single_tokens() {
        for bad in ["", "two words", "tab\there", &"x".repeat(26)] {
            let mut s = Settings::compiled_defaults();
            s.council.rat.emotes.stern = bad.to_string();
            let errs = s.validate(&ctx()).expect_err("must fail");
            assert!(
                errs.iter().any(|e| e.field == "council.rat.emotes.stern"),
                "{bad:?}: {errs:?}"
            );
        }
    }

    #[test]
    fn otel_filters_reject_bad_directives_and_blank() {
        let mut s = Settings::compiled_defaults();
        s.observability.otel.logs_filter = "warn,twitch_1337=loud".into();
        s.observability.otel.traces_filter = "  ".into();
        let errs = s.validate(&ctx()).expect_err("bad filters must fail");
        let fields: Vec<&str> = errs.iter().map(|e| e.field.as_str()).collect();
        assert_eq!(
            fields,
            [
                "observability.otel.logs_filter",
                "observability.otel.traces_filter"
            ],
            "{errs:?}"
        );

        s.observability.otel.logs_filter = "off".into();
        s.observability.otel.traces_filter = "info,hyper=debug".into();
        s.validate(&ctx()).expect("well-formed directives pass");
    }

    #[test]
    fn profile_fields_follow_provider_caps() {
        let cases = [
            (
                "ai.profiles[0].reasoning_effort",
                AiProfile {
                    reasoning_effort: Some("xhigh".into()),
                    ..profile(AiProvider::OpenAi)
                },
            ),
            (
                "ai.profiles[0].service_tier",
                AiProfile {
                    service_tier: Some("flex".into()),
                    ..profile(AiProvider::OpenAi)
                },
            ),
            (
                "ai.profiles[0].base_url",
                AiProfile {
                    base_url: None,
                    ..profile(AiProvider::OpenAiCompatible)
                },
            ),
        ];
        for (field, p) in cases {
            let errs = field_errors(&with_profiles(vec![p], "p"));
            assert!(errs.iter().any(|e| e.field == field), "{field}: {errs:?}");
        }
    }

    /// Schedule names end up in dashboard URL paths and form values.
    #[test]
    fn validate_rejects_unsafe_schedule_names() {
        for name in ["morning/evening", "foo&bar", "foo bar", "foo\nbar"] {
            let mut s = Settings::compiled_defaults();
            s.schedules = vec![schedule(name)];
            let errs = s.validate(&ctx()).expect_err(name);
            assert!(
                errs.iter().any(|e| e.field == "schedules[0].name"),
                "{name:?}: {errs:?}"
            );
        }
    }

    /// Rules newer than some saved files: they block a save, but such a file
    /// still loads.
    #[test]
    fn newer_rules_are_rejected_on_save_only() {
        fn every(
            name: &str,
            secs: u64,
            window: Option<(jiff::civil::Time, jiff::civil::Time)>,
        ) -> crate::schedule::Schedule {
            crate::schedule::Schedule {
                trigger: crate::schedule::Trigger::Interval {
                    every: std::time::Duration::from_secs(secs),
                    days: crate::schedule::WeekdaySet::default(),
                    active_from: window.map(|(from, _)| from),
                    active_to: window.map(|(_, to)| to),
                },
                ..schedule(name)
            }
        }
        let cases: [(&str, Edit, &[&str]); 3] = [
            (
                "alert poll interval must stay below max age",
                |s| {
                    s.alerts.max_age_secs = 600;
                    s.alerts.quake.poll_secs = 600;
                    s.alerts.solar.poll_secs = 599;
                    s.alerts.f1.poll_secs = 3_600;
                },
                &[
                    "alerts.quake.poll_secs",
                    "alerts.cme.poll_secs",
                    "alerts.radiation.poll_secs",
                ],
            ),
            (
                "schedule without a slot in its window",
                |s| {
                    let window = (
                        jiff::civil::time(8, 0, 0, 0),
                        jiff::civil::time(10, 0, 0, 0),
                    );
                    s.schedules = vec![schedule("ok"), every("never", 12 * 3600, Some(window))];
                },
                &["schedules[1].trigger.active_from"],
            ),
            (
                "interval over a day",
                |s| {
                    s.schedules = vec![
                        every("daily", 86_400, None),
                        every("two-days", 172_800, None),
                    ];
                },
                &["schedules[1].trigger.every"],
            ),
        ];
        for (label, edit, expected) in cases {
            let mut s = Settings::compiled_defaults();
            edit(&mut s);
            let errs = field_errors(&s);
            let fields: Vec<&str> = errs.iter().map(|e| e.field.as_str()).collect();
            assert_eq!(fields, expected, "{label}");
            s.validate_for_load(&ctx())
                .unwrap_or_else(|e| panic!("{label}: {e:?}"));
        }
    }

    type CommandExecutionCase = (
        &'static str,
        fn(&mut crate::settings::CommandExecutionSettings),
    );

    #[test]
    fn command_execution_scoped_limits_cannot_exceed_global() {
        let cases: [CommandExecutionCase; 4] = [
            ("max_active_per_user", |e| {
                e.max_active = 4;
                e.max_active_per_user = 5;
                e.max_active_per_command = 4;
            }),
            ("max_active_per_command", |e| {
                e.max_active = 4;
                e.max_active_per_user = 4;
                e.max_active_per_command = 5;
            }),
            ("max_pending_per_user", |e| {
                e.max_pending = 4;
                e.max_pending_per_user = 5;
                e.max_pending_per_command = 4;
            }),
            ("max_pending_per_command", |e| {
                e.max_pending = 4;
                e.max_pending_per_user = 4;
                e.max_pending_per_command = 5;
            }),
        ];
        for (knob, mutate) in cases {
            let mut s = Settings::compiled_defaults();
            mutate(&mut s.commands.execution);
            let fields: Vec<String> = field_errors(&s).into_iter().map(|e| e.field).collect();
            assert_eq!(
                fields,
                [format!("commands.execution.{knob}")],
                "{knob}: only the scoped knob is flagged"
            );
        }

        // Equal to the global is allowed.
        let mut s = Settings::compiled_defaults();
        let e = &mut s.commands.execution;
        e.max_active = 3;
        e.max_active_per_user = 3;
        e.max_active_per_command = 3;
        e.max_pending = 8;
        assert!(s.validate(&ctx()).is_ok());
    }
}
