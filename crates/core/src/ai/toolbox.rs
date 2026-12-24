//! The tools Aurora and Grok can call, each one an [`AiTool`] that holds its
//! own clients and states its own [`ToolRules`].
//!
//! The [`Toolbox`] is built once per process. [`Toolbox::for_turn`] picks the
//! tools for one Turn, and [`TurnTools`] runs every call through the same
//! checks: not cancelled, offered this Turn, within its limit. A refused call
//! never reaches the tool. The order of [`Toolbox::add`] calls is the order in
//! the model request, which is part of the prompt-cache prefix.
//!
//! Tools that are not an [`AiTool`] yet, and the Memory tools, come in as the
//! `rest`: definitions plus an executor with its own limits.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use llm::{ToolCall, ToolCallRound, ToolDefinition, ToolExecutor, ToolResultMessage};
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

/// One tool the model can call.
#[async_trait]
pub trait AiTool: Send + Sync {
    /// Model-facing name, description and argument schema.
    fn definition(&self) -> ToolDefinition;
    /// Read once per Turn.
    fn rules(&self) -> ToolRules;
    /// Run one call and return the result text for the model.
    async fn run(&self, call: &ToolCall, turn: &TurnScope<'_>) -> String;
}

/// What the Turn must enforce for a tool. No `Default`: every tool decides
/// every rule.
#[derive(Clone, Copy, Debug)]
pub struct ToolRules {
    pub audience: Audience,
    pub limit: Limit,
    pub on_shutdown: OnShutdown,
    /// Entry on the public `/commands` page; `None` for an internal tool.
    pub public: Option<ViewerToolInfo>,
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
}

/// What happens to a running call when the bot stops.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnShutdown {
    /// Abandon it. Only for tools that wait on a remote service and change
    /// nothing.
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
    /// Fence nonce for viewer-written text in tool results.
    pub nonce: &'a str,
}

/// Every [`AiTool`] of this process, in request order.
#[derive(Default)]
pub struct Toolbox {
    tools: Vec<Box<dyn AiTool>>,
}

impl Toolbox {
    /// Append a tool. Leave out a tool whose backend is not configured: what
    /// is in here is offered to the model and listed on `/commands`.
    pub fn add(&mut self, tool: impl AiTool + 'static) {
        self.tools.push(Box::new(tool));
    }

    /// Public copy of every Viewer-Facing Tool.
    pub fn public_infos(&self) -> impl Iterator<Item = ViewerToolInfo> {
        self.tools.iter().filter_map(|tool| tool.rules().public)
    }

    /// The tools for one Turn and their definitions for the request: `rest`
    /// first, then every tool for this agent in [`Self::add`] order.
    /// `rest_executor` gets the calls to `rest`.
    pub fn for_turn<'a>(
        &'a self,
        scope: TurnScope<'a>,
        rest: Vec<ToolDefinition>,
        rest_executor: &'a dyn ToolExecutor,
    ) -> (TurnTools<'a>, Vec<ToolDefinition>) {
        let rest_names = rest.iter().map(|tool| tool.name.clone()).collect();
        let mut definitions = rest;
        let mut offered = HashMap::new();
        for tool in &self.tools {
            let rules = tool.rules();
            if !rules.audience.includes(scope.input.agent) {
                continue;
            }
            let definition = tool.definition();
            offered.insert(
                definition.name.clone(),
                Offered {
                    tool: tool.as_ref(),
                    budget: match rules.limit {
                        Limit::None => None,
                        Limit::PerTurn(limit) => Some(CallBudget::new(limit)),
                    },
                    on_shutdown: rules.on_shutdown,
                },
            );
            definitions.push(definition);
        }
        let tools = TurnTools {
            scope,
            offered,
            rest_names,
            rest: rest_executor,
        };
        (tools, definitions)
    }
}

/// Per-turn call quota.
pub(crate) struct CallBudget {
    used: AtomicUsize,
    limit: usize,
}

impl CallBudget {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            limit,
        }
    }

    /// Consume one call; `false` once the quota is spent.
    pub(crate) fn try_consume(&self) -> bool {
        self.used
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < self.limit).then_some(n + 1)
            })
            .is_ok()
    }
}

struct Offered<'a> {
    tool: &'a dyn AiTool,
    budget: Option<CallBudget>,
    on_shutdown: OnShutdown,
}

/// Runs the tool calls of one Turn.
pub struct TurnTools<'a> {
    scope: TurnScope<'a>,
    /// By tool name.
    offered: HashMap<String, Offered<'a>>,
    rest_names: HashSet<String>,
    rest: &'a dyn ToolExecutor,
}

#[async_trait]
impl ToolExecutor for TurnTools<'_> {
    fn round_finished(&self, round: &ToolCallRound) {
        self.rest.round_finished(round);
    }

    async fn execute(&self, call: &ToolCall) -> ToolResultMessage {
        let cancellation = &self.scope.input.cancellation;
        if cancellation.is_cancelled() {
            return ToolResultMessage::for_call(call, msg::CANCELLED);
        }
        let Some(offered) = self.offered.get(&call.name) else {
            if self.rest_names.contains(&call.name) {
                return self.rest.execute(call).await;
            }
            warn!(tool = %call.name, "model called a tool not offered this turn");
            return ToolResultMessage::for_call(call, msg::UNKNOWN_TOOL);
        };
        if offered.budget.as_ref().is_some_and(|b| !b.try_consume()) {
            return ToolResultMessage::for_call(call, msg::call_limit_reached(&call.name));
        }
        let run = offered.tool.run(call, &self.scope);
        let content = match offered.on_shutdown {
            OnShutdown::Finish => run.await,
            OnShutdown::Drop => match cancellation.race(run).await {
                Ok(content) => content,
                Err(CommandCancelled) => msg::CANCELLED.to_owned(),
            },
        };
        ToolResultMessage::for_call(call, content)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::ai::memory::types::Role;
    use crate::ai::turn_input::TurnSpeaker;
    use crate::commands::CommandCancellation;

    const DONE: &str = "done";
    const REST: &str = "rest";

    /// Counts its runs. With `stops_bot`, the bot stops while it runs.
    struct FakeTool {
        name: &'static str,
        audience: Audience,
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
        rounds: AtomicUsize,
    }

    #[async_trait]
    impl ToolExecutor for Rest {
        async fn execute(&self, call: &ToolCall) -> ToolResultMessage {
            self.runs.fetch_add(1, Ordering::SeqCst);
            ToolResultMessage::for_call(call, REST)
        }

        fn round_finished(&self, _: &ToolCallRound) {
            self.rounds.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn input(agent: Agent) -> TurnInput {
        TurnInput {
            agent,
            instruction: "hi".into(),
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
            commands: None,
            cancellation: CommandCancellation::new(),
        }
    }

    fn scope(input: &TurnInput) -> TurnScope<'_> {
        TurnScope { input, nonce: "n" }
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

    #[test]
    fn request_lists_the_rest_then_the_agents_tools_in_add_order() {
        let mut toolbox = Toolbox::default();
        toolbox.add(FakeTool::new("zebra"));
        toolbox.add(FakeTool {
            audience: Audience::Aurora,
            ..FakeTool::new("only_aurora")
        });
        toolbox.add(FakeTool::new("ant"));

        for (agent, expected) in [
            (Agent::Aurora, vec!["memory", "zebra", "only_aurora", "ant"]),
            (Agent::Grok, vec!["memory", "zebra", "ant"]),
        ] {
            let input = input(agent);
            let rest = Rest::default();
            let (_, definitions) =
                toolbox.for_turn(scope(&input), vec![definition("memory")], &rest);
            let names: Vec<_> = definitions.iter().map(|d| d.name.as_str()).collect();
            assert_eq!(names, expected, "{agent:?}");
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
        let (tools, _) = toolbox.for_turn(scope(&grok), vec![definition("memory")], &rest);
        assert_eq!(call(&tools, "lookup").await, msg::UNKNOWN_TOOL);
        assert_eq!(call(&tools, "made_up").await, msg::UNKNOWN_TOOL);
        grok.cancellation.cancel();
        assert_eq!(call(&tools, "lookup").await, msg::CANCELLED);
        assert_eq!(call(&tools, "memory").await, msg::CANCELLED);

        let aurora = input(Agent::Aurora);
        let (tools, _) = toolbox.for_turn(scope(&aurora), Vec::new(), &rest);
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
            let (tools, _) = toolbox.for_turn(scope(&input), Vec::new(), &rest);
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
            let (tools, _) = toolbox.for_turn(scope(&input), Vec::new(), &rest);
            assert_eq!(call(&tools, "tool").await, expected, "{on_shutdown:?}");
        }
    }

    #[tokio::test]
    async fn the_rest_gets_its_own_calls_and_every_finished_round() {
        let toolbox = Toolbox::default();
        let input = input(Agent::Aurora);
        let rest = Rest::default();
        let (tools, _) = toolbox.for_turn(scope(&input), vec![definition("memory")], &rest);

        assert_eq!(call(&tools, "memory").await, REST);
        tools.round_finished(&ToolCallRound {
            calls: Vec::new(),
            results: Vec::new(),
            reasoning_content: None,
        });

        assert_eq!(rest.runs.load(Ordering::SeqCst), 1);
        assert_eq!(rest.rounds.load(Ordering::SeqCst), 1);
    }
}
