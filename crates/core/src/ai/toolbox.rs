//! The tools Aurora and Grok can call, each one an [`AiTool`] that holds its
//! own clients and states its own [`ToolRules`].
//!
//! The [`Toolbox`] is built once per process. [`Toolbox::definitions`] picks
//! the tools for one Turn, without those a live setting switched off
//! ([`AiTool::enabled`]), and [`TurnTools`] runs every call through the same
//! checks: not cancelled, offered this Turn, within its limit. A refused call
//! never reaches the tool. The order of [`Toolbox::add`] calls is the order in
//! the model request, which is part of the prompt-cache prefix.
//!
//! The Memory tools stay outside as the `rest`: definitions plus an executor
//! with its own limits. They share one write limit and what a run knows about
//! its chat, and the Ritual uses the same executor.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use llm::{
    ToolCall, ToolCallRound, ToolDefinition, ToolExecutor, ToolImage, ToolResultMessage, TraceIds,
};
use parking_lot::Mutex;
use tracing::warn;

use crate::ai::turn_input::TurnInput;
use crate::commands::CommandCancelled;
use crate::twitch::mouth::Agent;

/// Model-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    pub const CANCELLED: &str = "cancelled";
    pub const UNKNOWN_TOOL: &str = "unknown_tool";

    pub fn call_limit_reached(tool: impl Display) -> String {
        format!(
            "call_limit_reached: this turn's {tool} limit is used up; \
             answer with what you already have"
        )
    }
}

/// Bytes of base64 image data one Turn may show to its model. Every later
/// round sends them again, and `nano-gpt.com` takes only 4.5 MB per request,
/// the least of the providers in use.
const MAX_IMAGE_BYTES_PER_TURN: usize = 4 * 1024 * 1024;

/// One tool the model can call.
#[async_trait]
pub trait AiTool: Send + Sync {
    /// Model-facing name, description and argument schema. Read once, when the
    /// tool is added.
    fn definition(&self) -> ToolDefinition;
    /// Whether the tool is offered at all, for one with a live on/off setting.
    /// Read on every Turn and every `/commands` view.
    fn enabled(&self) -> bool {
        true
    }
    /// Read on every Turn, so a limit can follow a live setting.
    fn rules(&self) -> ToolRules;
    /// Run one call and return the result text for the model.
    async fn run(&self, call: &ToolCall, turn: &TurnScope<'_>) -> String;
    /// The provider refused the image this call showed. Return a text result to
    /// use instead. Not counted against the limit.
    async fn image_refused(
        &self,
        _call: &ToolCall,
        _image: ToolImage,
        _turn: &TurnScope<'_>,
    ) -> String {
        llm::IMAGE_REFUSED.to_owned()
    }
}

/// What the Turn must enforce for a tool. No `Default`: every tool decides
/// every rule.
#[derive(Clone, Copy, Debug)]
pub struct ToolRules {
    pub audience: Audience,
    /// The tool acts as the viewer who asked, or on something that is theirs. A
    /// Proactive Turn has no such viewer, so it is not offered there and a call
    /// anyway is refused (ADR-0022).
    pub needs_viewer: bool,
    pub limit: Limit,
    pub on_shutdown: OnShutdown,
    /// Entry on the public `/commands` page; `None` for an internal tool.
    pub public: Option<ViewerToolInfo>,
}

impl ToolRules {
    fn offered_in(&self, input: &TurnInput) -> bool {
        self.audience.includes(input.agent()) && (!self.needs_viewer || input.viewer().is_some())
    }
}

/// Which agents are offered a tool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Audience {
    Aurora,
    /// Aurora and Grok.
    Both,
}

impl Audience {
    /// `Utility` speaks as Aurora.
    fn includes(self, agent: Agent) -> bool {
        match self {
            Self::Aurora => agent != Agent::Grok,
            Self::Both => true,
        }
    }
}

/// Calls allowed per Turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Limit {
    None,
    PerTurn(usize),
    /// One counter for every tool that gives the same name. The name is shown
    /// to the model when the limit is reached.
    Shared(&'static str, usize),
}

/// What happens to a running call when the bot stops.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnShutdown {
    /// Abandon it. Only for tools that change nothing and wait on a remote
    /// service or on work the command task group joins.
    Drop,
    /// Let it run to its end.
    Finish,
}

/// Public copy for one Viewer-Facing Tool. This is not model prompt text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewerToolInfo {
    pub display_name: &'static str,
    pub description: &'static str,
    pub example: &'static str,
}

/// What a tool may read about the Turn it runs in.
pub struct TurnScope<'a> {
    pub input: &'a TurnInput,
    /// People in Recent Chat, login to user id. Empty for Grok.
    pub recent_users: &'a BTreeMap<String, String>,
    /// Trace ids for a model call the tool makes itself.
    pub trace: &'a TraceIds,
    /// Fence nonce for viewer-written text in tool results.
    pub nonce: &'a str,
    ran: Mutex<RanTools>,
    images: Mutex<TurnImages>,
}

impl<'a> TurnScope<'a> {
    pub fn new(
        input: &'a TurnInput,
        recent_users: &'a BTreeMap<String, String>,
        trace: &'a TraceIds,
        nonce: &'a str,
    ) -> Self {
        Self {
            input,
            recent_users,
            trace,
            nonce,
            ran: Mutex::default(),
            images: Mutex::default(),
        }
    }

    /// Whether this Turn's model can view images. Without this call it cannot.
    pub fn with_images(self, view_images: bool) -> Self {
        if view_images {
            self.images.lock().room = MAX_IMAGE_BYTES_PER_TURN;
        }
        self
    }

    /// Bytes of base64 a tool may still pass to [`Self::show_image`]; 0 when
    /// the model cannot view images.
    pub fn image_room(&self) -> usize {
        self.images.lock().room
    }

    /// Show the model an image together with the result of the running call.
    pub fn show_image(&self, image: ToolImage) {
        let mut images = self.images.lock();
        images.room = images.room.saturating_sub(image.data_url().len());
        images.pending = Some(image);
    }

    /// Whether the model has already read a result this [`AiTool`] gave: it ran
    /// to its end in an earlier round of this Turn. A refused or dropped call
    /// does not count, nor does one from the current round.
    pub fn ran_earlier(&self, tool: &str) -> bool {
        let ran = self.ran.lock();
        ran.first.get(tool).is_some_and(|round| *round < ran.round)
    }
}

#[derive(Default)]
struct RanTools {
    /// Rounds finished so far.
    round: usize,
    /// The round each tool first ran to its end in, by name.
    first: HashMap<String, usize>,
}

#[derive(Default)]
struct TurnImages {
    room: usize,
    /// Shown by the running call. Calls of one Turn run one after the other.
    pending: Option<ToolImage>,
}

/// Every [`AiTool`] of this process, in request order.
#[derive(Default)]
pub struct Toolbox {
    tools: Vec<Entry>,
}

struct Entry {
    definition: ToolDefinition,
    tool: Box<dyn AiTool>,
}

impl Toolbox {
    /// Append a tool. Leave out a tool whose backend is not configured: what
    /// is in here is offered to the model and listed on `/commands`.
    pub fn add(&mut self, tool: impl AiTool + 'static) {
        self.tools.push(Entry {
            definition: tool.definition(),
            tool: Box::new(tool),
        });
    }

    /// Public copy of every Viewer-Facing Tool.
    pub fn public_infos(&self) -> impl Iterator<Item = ViewerToolInfo> {
        self.tools
            .iter()
            .filter(|entry| entry.tool.enabled())
            .filter_map(|entry| entry.tool.rules().public)
    }

    /// The definitions for one request: `rest` first, then every tool for this
    /// Turn in [`Self::add`] order.
    pub fn definitions(&self, input: &TurnInput, rest: Vec<ToolDefinition>) -> Vec<ToolDefinition> {
        let mut definitions = rest;
        definitions.extend(
            self.tools
                .iter()
                .filter(|entry| entry.tool.enabled() && entry.tool.rules().offered_in(input))
                .map(|entry| entry.definition.clone()),
        );
        definitions
    }

    /// Runs the calls of one Turn. `offered` is what [`Self::definitions`]
    /// returned for it; `rest_executor` gets the calls to `rest`.
    pub fn for_turn<'a>(
        &'a self,
        scope: TurnScope<'a>,
        offered: &[ToolDefinition],
        rest_executor: &'a dyn ToolExecutor,
    ) -> TurnTools<'a> {
        let mut tools = HashMap::new();
        let mut rest_names = HashSet::new();
        let mut shared: HashMap<&'static str, Arc<CallBudget>> = HashMap::new();
        for definition in offered {
            let Some(entry) = self
                .tools
                .iter()
                .find(|entry| entry.definition.name == definition.name)
            else {
                rest_names.insert(definition.name.clone());
                continue;
            };
            let name = entry.definition.name.as_str();
            let rules = entry.tool.rules();
            let budget = match rules.limit {
                Limit::None => None,
                Limit::PerTurn(limit) => Some((name, Arc::new(CallBudget::new(limit)))),
                Limit::Shared(group, limit) => {
                    let budget = shared
                        .entry(group)
                        .or_insert_with(|| Arc::new(CallBudget::new(limit)));
                    Some((group, Arc::clone(budget)))
                }
            };
            tools.insert(
                name,
                Offered {
                    tool: entry.tool.as_ref(),
                    budget,
                    on_shutdown: rules.on_shutdown,
                },
            );
        }
        TurnTools {
            scope,
            offered: tools,
            rest_names,
            rest: rest_executor,
        }
    }
}

/// Per-turn call quota.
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

struct Offered<'a> {
    tool: &'a dyn AiTool,
    /// Name of the limit, for the refusal, and its counter.
    budget: Option<(&'a str, Arc<CallBudget>)>,
    on_shutdown: OnShutdown,
}

/// Runs the tool calls of one Turn.
pub struct TurnTools<'a> {
    scope: TurnScope<'a>,
    /// By tool name.
    offered: HashMap<&'a str, Offered<'a>>,
    rest_names: HashSet<String>,
    rest: &'a dyn ToolExecutor,
}

impl TurnTools<'_> {
    /// Whether this Turn's request lists the tool.
    pub fn offers(&self, name: &str) -> bool {
        self.offered.contains_key(name) || self.rest_names.contains(name)
    }
}

#[async_trait]
impl ToolExecutor for TurnTools<'_> {
    fn round_finished(&self, _: &ToolCallRound) {
        self.scope.ran.lock().round += 1;
    }

    async fn image_refused(&self, call: &ToolCall, image: ToolImage) -> String {
        let Some(offered) = self.offered.get(call.name.as_str()) else {
            return llm::IMAGE_REFUSED.to_owned();
        };
        // The provider will not take the next one either.
        self.scope.images.lock().room = 0;
        let run = offered.tool.image_refused(call, image, &self.scope);
        self.scope
            .input
            .cancellation
            .race(run)
            .await
            .unwrap_or_else(|CommandCancelled| msg::CANCELLED.to_owned())
    }

    async fn execute(&self, call: &ToolCall) -> ToolResultMessage {
        let cancellation = &self.scope.input.cancellation;
        if cancellation.is_cancelled() {
            return ToolResultMessage::for_call(call, msg::CANCELLED);
        }
        let Some(offered) = self.offered.get(call.name.as_str()) else {
            if self.rest_names.contains(&call.name) {
                return self.rest.execute(call).await;
            }
            warn!(tool = %call.name, "model called a tool not offered this turn");
            return ToolResultMessage::for_call(call, msg::UNKNOWN_TOOL);
        };
        if let Some((limit, budget)) = &offered.budget
            && !budget.try_consume()
        {
            return ToolResultMessage::for_call(call, msg::call_limit_reached(limit));
        }
        let run = offered.tool.run(call, &self.scope);
        let content = match offered.on_shutdown {
            OnShutdown::Finish => run.await,
            OnShutdown::Drop => match cancellation.race(run).await {
                Ok(content) => content,
                Err(CommandCancelled) => return ToolResultMessage::for_call(call, msg::CANCELLED),
            },
        };
        let mut ran = self.scope.ran.lock();
        let round = ran.round;
        ran.first.entry(call.name.clone()).or_insert(round);
        ToolResultMessage {
            image: self.scope.images.lock().pending.take(),
            ..ToolResultMessage::for_call(call, content)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DONE: &str = "done";
    const REST: &str = "rest";
    static TRACE: TraceIds = TraceIds {
        user: None,
        session_id: None,
    };
    static RECENT_USERS: BTreeMap<String, String> = BTreeMap::new();

    /// Counts its runs. With `stops_bot`, the bot stops while it runs.
    struct FakeTool {
        name: &'static str,
        audience: Audience,
        needs_viewer: bool,
        limit: Limit,
        on_shutdown: OnShutdown,
        stops_bot: bool,
        runs: Arc<AtomicUsize>,
    }

    impl FakeTool {
        fn new(name: &'static str) -> Self {
            Self {
                name,
                audience: Audience::Both,
                needs_viewer: false,
                limit: Limit::None,
                on_shutdown: OnShutdown::Finish,
                stops_bot: false,
                runs: Arc::default(),
            }
        }
    }

    fn definition(name: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.into(),
            description: String::new(),
            parameters: serde_json::json!({}),
        }
    }

    #[async_trait]
    impl AiTool for FakeTool {
        fn definition(&self) -> ToolDefinition {
            definition(self.name)
        }

        fn rules(&self) -> ToolRules {
            ToolRules {
                audience: self.audience,
                needs_viewer: self.needs_viewer,
                limit: self.limit,
                on_shutdown: self.on_shutdown,
                public: None,
            }
        }

        async fn run(&self, _: &ToolCall, turn: &TurnScope<'_>) -> String {
            self.runs.fetch_add(1, Ordering::SeqCst);
            if self.stops_bot {
                turn.input.cancellation.cancel();
                tokio::task::yield_now().await;
            }
            DONE.to_owned()
        }
    }

    /// Stands in for the tools outside the toolbox.
    #[derive(Default)]
    struct Rest {
        runs: AtomicUsize,
    }

    #[async_trait]
    impl ToolExecutor for Rest {
        async fn execute(&self, call: &ToolCall) -> ToolResultMessage {
            self.runs.fetch_add(1, Ordering::SeqCst);
            ToolResultMessage::for_call(call, REST)
        }
    }

    fn input(agent: Agent) -> TurnInput {
        TurnInput::asked(agent, "hi")
    }

    /// One Turn's tools, with `rest` as the tools outside the toolbox.
    fn turn<'a>(
        toolbox: &'a Toolbox,
        input: &'a TurnInput,
        rest_names: &[&str],
        rest: &'a Rest,
    ) -> TurnTools<'a> {
        let rest_definitions = rest_names.iter().map(|name| definition(name)).collect();
        let scope = TurnScope::new(input, &RECENT_USERS, &TRACE, "n");
        let offered = toolbox.definitions(input, rest_definitions);
        toolbox.for_turn(scope, &offered, rest)
    }

    async fn call(tools: &TurnTools<'_>, name: &str) -> String {
        let call = ToolCall {
            id: "call_1".into(),
            name: name.into(),
            arguments: serde_json::json!({}),
            arguments_parse_error: None,
        };
        let result = tools.execute(&call).await;
        assert_eq!(
            (result.tool_call_id, result.tool_name),
            (call.id, call.name)
        );
        result.content
    }

    fn finish_round(tools: &TurnTools<'_>) {
        tools.round_finished(&ToolCallRound {
            calls: Vec::new(),
            results: Vec::new(),
            reasoning_content: None,
        });
    }

    #[test]
    fn request_lists_the_rest_then_the_agents_tools_in_add_order() {
        let mut toolbox = Toolbox::default();
        toolbox.add(FakeTool::new("zebra"));
        toolbox.add(FakeTool {
            audience: Audience::Aurora,
            ..FakeTool::new("only_aurora")
        });
        toolbox.add(FakeTool {
            needs_viewer: true,
            ..FakeTool::new("for_viewer")
        });
        toolbox.add(FakeTool::new("ant"));

        for (input, expected) in [
            (
                input(Agent::Aurora),
                vec!["memory", "zebra", "only_aurora", "for_viewer", "ant"],
            ),
            (
                input(Agent::Grok),
                vec!["memory", "zebra", "for_viewer", "ant"],
            ),
            (
                TurnInput::observed("hi"),
                vec!["memory", "zebra", "only_aurora", "ant"],
            ),
        ] {
            let definitions = toolbox.definitions(&input, vec![definition("memory")]);
            let names: Vec<_> = definitions.iter().map(|d| d.name.as_str()).collect();
            assert_eq!(names, expected);
        }
    }

    /// A limit of 0 shows which check answers: cancelled, then offered, then
    /// the limit. None of the three may reach the tool.
    #[tokio::test]
    async fn refused_calls_are_checked_in_order_and_never_run() {
        let tool = FakeTool {
            audience: Audience::Aurora,
            limit: Limit::PerTurn(0),
            ..FakeTool::new("lookup")
        };
        let runs = tool.runs.clone();
        let mut toolbox = Toolbox::default();
        toolbox.add(tool);
        let rest = Rest::default();

        let grok = input(Agent::Grok);
        let tools = turn(&toolbox, &grok, &["memory"], &rest);
        assert!(tools.offers("memory") && !tools.offers("lookup"));
        assert_eq!(call(&tools, "lookup").await, msg::UNKNOWN_TOOL);
        assert_eq!(call(&tools, "made_up").await, msg::UNKNOWN_TOOL);
        grok.cancellation.cancel();
        assert_eq!(call(&tools, "lookup").await, msg::CANCELLED);
        assert_eq!(call(&tools, "memory").await, msg::CANCELLED);

        let aurora = input(Agent::Aurora);
        let tools = turn(&toolbox, &aurora, &[], &rest);
        assert!(tools.offers("lookup"));
        assert_eq!(
            call(&tools, "lookup").await,
            msg::call_limit_reached("lookup")
        );
        aurora.cancellation.cancel();
        assert_eq!(call(&tools, "lookup").await, msg::CANCELLED);

        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert_eq!(rest.runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_limit_counts_one_tool_in_one_turn() {
        let limited = FakeTool {
            limit: Limit::PerTurn(2),
            ..FakeTool::new("limited")
        };
        let runs = limited.runs.clone();
        let mut toolbox = Toolbox::default();
        toolbox.add(limited);
        toolbox.add(FakeTool {
            limit: Limit::PerTurn(1),
            ..FakeTool::new("other")
        });
        let input = input(Agent::Aurora);
        let rest = Rest::default();

        for _turn in 0..2 {
            let tools = turn(&toolbox, &input, &[], &rest);
            assert_eq!(call(&tools, "limited").await, DONE);
            assert_eq!(call(&tools, "limited").await, DONE);
            assert_eq!(
                call(&tools, "limited").await,
                msg::call_limit_reached("limited")
            );
            assert_eq!(call(&tools, "other").await, DONE);
        }
        assert_eq!(runs.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn a_shared_limit_is_one_counter_for_all_its_tools() {
        let mut toolbox = Toolbox::default();
        for (name, group) in [("search", "web"), ("read", "web"), ("other", "else")] {
            toolbox.add(FakeTool {
                limit: Limit::Shared(group, 2),
                ..FakeTool::new(name)
            });
        }
        let input = input(Agent::Aurora);
        let rest = Rest::default();
        let tools = turn(&toolbox, &input, &[], &rest);

        assert_eq!(call(&tools, "search").await, DONE);
        assert_eq!(call(&tools, "read").await, DONE);
        assert_eq!(call(&tools, "search").await, msg::call_limit_reached("web"));
        assert_eq!(call(&tools, "read").await, msg::call_limit_reached("web"));
        assert_eq!(call(&tools, "other").await, DONE);
    }

    #[tokio::test]
    async fn shutdown_drops_or_finishes_a_running_tool_as_it_asks() {
        for (on_shutdown, expected) in [
            (OnShutdown::Drop, msg::CANCELLED),
            (OnShutdown::Finish, DONE),
        ] {
            let mut toolbox = Toolbox::default();
            toolbox.add(FakeTool {
                on_shutdown,
                stops_bot: true,
                ..FakeTool::new("tool")
            });
            let input = input(Agent::Aurora);
            let rest = Rest::default();
            let tools = turn(&toolbox, &input, &[], &rest);
            assert_eq!(call(&tools, "tool").await, expected, "{on_shutdown:?}");
        }
    }

    /// Shows an image while there is room. Describing a refused one takes
    /// forever once the bot stops.
    struct ImageTool;

    #[async_trait]
    impl AiTool for ImageTool {
        fn definition(&self) -> ToolDefinition {
            definition("look")
        }

        fn rules(&self) -> ToolRules {
            FakeTool::new("look").rules()
        }

        async fn run(&self, _: &ToolCall, turn: &TurnScope<'_>) -> String {
            if turn.image_room() > 0 {
                turn.show_image(ToolImage::new("data".into(), String::new()));
            }
            DONE.to_owned()
        }

        async fn image_refused(&self, _: &ToolCall, _: ToolImage, turn: &TurnScope<'_>) -> String {
            if turn.input.cancellation.is_cancelled() {
                std::future::pending::<()>().await;
            }
            "description".to_owned()
        }
    }

    #[tokio::test]
    async fn after_a_refused_image_the_turn_shows_no_more_and_can_still_stop() {
        let mut toolbox = Toolbox::default();
        toolbox.add(ImageTool);
        let input = input(Agent::Aurora);
        let rest = Rest::default();
        let offered = toolbox.definitions(&input, Vec::new());
        let scope = TurnScope::new(&input, &RECENT_USERS, &TRACE, "n").with_images(true);
        let tools = toolbox.for_turn(scope, &offered, &rest);
        let call = ToolCall {
            id: "call_1".into(),
            name: "look".into(),
            arguments: serde_json::json!({}),
            arguments_parse_error: None,
        };

        let image = tools.execute(&call).await.image.expect("there is room");
        assert_eq!(
            tools.image_refused(&call, image.clone()).await,
            "description"
        );
        assert!(tools.execute(&call).await.image.is_none());

        input.cancellation.cancel();
        let stopped = tools.image_refused(&call, image);
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(5), stopped).await;
        assert_eq!(
            stopped.expect("kept running after shutdown"),
            msg::CANCELLED
        );
    }

    #[tokio::test]
    async fn a_tool_ran_earlier_only_once_its_round_is_finished() {
        let mut toolbox = Toolbox::default();
        toolbox.add(FakeTool::new("tool"));
        toolbox.add(FakeTool::new("other"));
        let input = input(Agent::Aurora);
        let rest = Rest::default();
        let tools = turn(&toolbox, &input, &[], &rest);

        finish_round(&tools);
        assert_eq!(call(&tools, "tool").await, DONE);
        assert!(!tools.scope.ran_earlier("tool"), "same round");
        finish_round(&tools);
        assert!(tools.scope.ran_earlier("tool"));
        assert_eq!(call(&tools, "tool").await, DONE);
        assert!(tools.scope.ran_earlier("tool"), "a repeat hides the first");
        assert!(!tools.scope.ran_earlier("other"), "never called");
    }

    #[tokio::test]
    async fn a_refused_or_cancelled_call_never_counts_as_ran_earlier() {
        let limited = FakeTool {
            limit: Limit::PerTurn(0),
            ..FakeTool::new("tool")
        };
        let not_offered = FakeTool {
            audience: Audience::Aurora,
            ..FakeTool::new("tool")
        };
        let dropped = FakeTool {
            on_shutdown: OnShutdown::Drop,
            stops_bot: true,
            ..FakeTool::new("tool")
        };
        for (tool, already_stopped, expected) in [
            (limited, false, msg::call_limit_reached("tool")),
            (not_offered, false, msg::UNKNOWN_TOOL.to_owned()),
            (dropped, false, msg::CANCELLED.to_owned()),
            (FakeTool::new("tool"), true, msg::CANCELLED.to_owned()),
        ] {
            let mut toolbox = Toolbox::default();
            toolbox.add(tool);
            let input = input(Agent::Grok);
            if already_stopped {
                input.cancellation.cancel();
            }
            let rest = Rest::default();
            let tools = turn(&toolbox, &input, &[], &rest);

            assert_eq!(call(&tools, "tool").await, expected);
            finish_round(&tools);
            assert!(!tools.scope.ran_earlier("tool"), "{expected}");
        }
    }
}
