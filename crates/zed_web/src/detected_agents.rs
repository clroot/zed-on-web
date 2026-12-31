use std::{any::Any, path::PathBuf};

use anyhow::Result;
use collections::HashMap;
use gpui::{App, AsyncApp, Context, Entity, Task};
use project::{
    AgentId, AgentServerStore, AgentServersUpdated, ExternalAgentSource, Project,
    agent_server_store::{
        AgentServerCommand, ExternalAgentEntry, ExternalAgentServer, ResolvedAgentServerCommand,
    },
};
use serde::Deserialize;

/// An agent that `zed_web_server` found on its search path.
#[derive(Clone, Deserialize)]
pub struct DetectedAgent {
    pub id: String,
    pub name: String,
    pub program: String,
    pub arguments: Vec<String>,
}

/// Offers the agents in addition to those that the server's settings configure. It has to be
/// called before anything else observes the project's agents.
pub fn register(project: &Entity<Project>, agents: Vec<DetectedAgent>, cx: &mut App) {
    let store = project.read(cx).agent_server_store().clone();
    store.update(cx, |store, cx| {
        add_missing(store, &agents);
        cx.emit(AgentServersUpdated);
    });
    // The remote server replaces all agents whenever its settings change. Those who are notified
    // after this don't notice that the detected ones were gone.
    cx.subscribe(&store, move |store, _: &AgentServersUpdated, cx| {
        store.update(cx, |store, _: &mut Context<AgentServerStore>| {
            add_missing(store, &agents)
        });
    })
    .detach();
}

/// Agents that are configured under the same ID take precedence.
fn add_missing(store: &mut AgentServerStore, agents: &[DetectedAgent]) {
    for agent in agents {
        store
            .external_agents
            .entry(AgentId::new(agent.id.clone()))
            .or_insert_with(|| {
                ExternalAgentEntry::new(
                    Box::new(agent.clone()),
                    ExternalAgentSource::Custom,
                    None,
                    Some(agent.name.clone().into()),
                )
            });
    }
}

impl ExternalAgentServer for DetectedAgent {
    fn get_command(
        &mut self,
        extra_arguments: Vec<String>,
        extra_environment: HashMap<String, String>,
        _: &mut AsyncApp,
    ) -> Task<Result<ResolvedAgentServerCommand>> {
        let mut arguments = self.arguments.clone();
        arguments.extend(extra_arguments);
        // Like for other remote projects, because the user may sit at another computer.
        let mut environment = HashMap::from_iter([("NO_BROWSER".to_string(), "1".to_string())]);
        environment.extend(extra_environment);
        Task::ready(Ok(ResolvedAgentServerCommand::without_installation_lease(
            AgentServerCommand {
                path: PathBuf::from(&self.program),
                args: arguments,
                env: Some(environment),
            },
        )))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}
