//! The transcripts of the agents that work for the session, for the clients
//! that watch them.
use smelt_core::agents::{Agent, LiveTool};
use smelt_core::history_blocks::build_agent_transcript;
use smelt_core::lua::LuaRuntime;
use smelt_core::part::Part as _;
use smelt_core::Block;
use smelt_session::Session;
use smelt_transcript::content::transcript::Transcript;
use smelt_transcript::transcript_model::BlockHistory;
use std::time::Duration;

/// The transcript of an agent, as of the last time that somebody watched it.
#[derive(Default)]
pub(super) struct AgentTranscript {
    transcript: Transcript,
    /// How many of its blocks show the history of the agent.
    settled: usize,
    /// What it shows, once it shows anything.
    shows: Option<Shows>,
}

#[derive(PartialEq)]
struct Shows {
    revision: u64,
    history_revision: u64,
    task: String,
}

/// What an agent has that its transcript does not show yet.
struct News {
    now: Shows,
    /// The session of the agent if its history changed.
    session: Option<Session>,
    reasoning: String,
    text: String,
    tools: Vec<LiveTool>,
    error: Option<String>,
}

impl AgentTranscript {
    pub(super) fn blocks(&self) -> &BlockHistory {
        &self.transcript.history
    }

    fn news(&self, agent: &Agent, now_ms: u64) -> Option<News> {
        let now = Shows {
            revision: agent.revision,
            history_revision: agent.history_revision,
            task: agent.info.task.clone(),
        };
        let shows = self.shows.as_ref();
        if shows == Some(&now) {
            return None;
        }
        let same_history = shows.is_some_and(|shows| {
            shows.history_revision == now.history_revision && shows.task == now.task
        });
        let mut tools = agent.live_tools.clone();
        for state in tools.iter_mut().map(|tool| &mut tool.state) {
            if let Some(since) = state.called_at_ms.filter(|_| state.elapsed_active) {
                state.elapsed = Some(Duration::from_millis(now_ms.saturating_sub(since)));
            }
        }
        Some(News {
            now,
            session: (!same_history).then(|| agent.session.clone()),
            reasoning: agent.streaming_reasoning.clone(),
            text: agent.streaming_text.clone(),
            tools,
            error: agent.info.error.clone(),
        })
    }

    fn show(&mut self, news: News, lua: &LuaRuntime) {
        if let Some(session) = &news.session {
            let history = build_agent_transcript(lua, &news.now.task, session).history;
            self.settled = history.record_count();
            self.transcript.history.take_over(0, &history);
        }
        self.transcript
            .history
            .take_over(self.settled, &news.live_blocks(lua));
        self.shows = Some(news.now);
    }
}

impl super::Session {
    /// Brings the transcript of the agent whose session is `session` up to
    /// date, if this session has that agent.
    pub(super) fn refresh_agent_transcript(&mut self, session: String) {
        let now_ms = self.now_ms();
        let Some(agent) = self.core.agents.by_session(&session) else {
            return;
        };
        let agents = &mut self.clients.feed.agents;
        let mut transcript = agents.remove(&session).unwrap_or_default();
        if let Some(news) = transcript.news(agent, now_ms) {
            self.with_lua(|lua| transcript.show(news, lua));
        }
        self.clients.feed.agents.insert(session, transcript);
    }
}

impl News {
    /// What the history of the agent does not hold yet.
    fn live_blocks(&self, lua: &LuaRuntime) -> BlockHistory {
        let mut live = Transcript::new();
        live.push(Block::Thinking {
            title: None,
            summary_titles: Vec::new(),
            content: self.reasoning.as_str().into(),
            kind: protocol::ReasoningKind::Raw,
        });
        live.push(Block::Text {
            content: self.text.as_str().into(),
        });
        for tool in &self.tools {
            live.push_tool_call(
                Block::ToolCall {
                    summary: lua.tool_summary(&tool.name, &tool.args),
                    call_id: tool.call_id.clone(),
                    name: tool.name.clone(),
                    args: tool.args.clone().into(),
                },
                tool.state.clone(),
            );
        }
        if let Some(error) = &self.error {
            live.push(Block::Text {
                content: format!("Agent: {error}").into(),
            });
        }
        live.history
    }
}
