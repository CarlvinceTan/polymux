//! Codemode inside a turn: the connections a session keeps between turns and the tool call that runs a script.

use super::codemode::{self, Connect, Connections, Decision, Hooks, mcp};
use super::*;
use std::sync::Mutex;

/// The connections of each open session, by bot and conversation, with the definition they were opened on.
static OPEN: Mutex<Option<HashMap<(String, String), (String, Arc<Connections>)>>> =
    Mutex::new(None);

fn reuse(agent: &str, scope: &str, definition: &str) -> Option<Arc<Connections>> {
    let open = OPEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (opened, connections) = open.as_ref()?.get(&(agent.to_owned(), scope.to_owned()))?;
    (opened == definition && !connections.degraded()).then(|| connections.clone())
}

fn take(agent: &str, scope: &str) -> Option<Arc<Connections>> {
    OPEN.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_mut()?
        .remove(&(agent.to_owned(), scope.to_owned()))
        .map(|(_, connections)| connections)
}

/// Ends every open session's connections, as Go does when the server stops.
pub(crate) async fn close_all() {
    let open = OPEN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
        .unwrap_or_default();
    for (_, (_, connections)) in open {
        connections.close().await;
    }
}

/// Ends the connections of every open session the test selects: a deleted bot's or a deleted group's.
pub(crate) async fn close_where(selected: impl Fn(&str, &str) -> bool) {
    let taken: Vec<Arc<Connections>> = {
        let mut open = OPEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(open) = open.as_mut() else {
            return;
        };
        let keys: Vec<(String, String)> = open
            .keys()
            .filter(|(agent, scope)| selected(agent, scope))
            .cloned()
            .collect();
        keys.iter()
            .filter_map(|key| open.remove(key))
            .map(|(_, connections)| connections)
            .collect()
    };
    for connections in taken {
        connections.close().await;
    }
}

/// Ends the open session unless it is on this definition, as Go closes a session its scope no longer matches.
pub(super) async fn keep_or_close(agent: &str, scope: &str, definition: &str) {
    if reuse(agent, scope, definition).is_none() {
        close_session(agent, scope).await;
    }
}

/// Ends the connections of a conversation's open session.
pub(super) async fn close_session(agent: &str, scope: &str) {
    if let Some(connections) = take(agent, scope) {
        connections.close().await;
    }
}

/// Go's beforeTool and afterInner for a call a script makes: an external tool records its intent before it runs and
/// settles the receipt after.
struct TurnHooks {
    state: State,
    run: String,
    /// What the gate plugins are told of the run, and the folder they are told it works in.
    origin: gate::Origin,
    dir: String,
    /// Whether the stage ended before the script started, so each of its calls is refused.
    ended: bool,
    /// Set when recording a call's intent failed, as Go's hookErr.
    failed: std::sync::atomic::AtomicBool,
    cancel: codemode::Cancel,
    /// Set once a script called a tool: Go's beforeTool then ends the reply burst, as any work tool does.
    called: std::sync::atomic::AtomicBool,
}

impl Hooks for TurnHooks {
    fn before<'a>(
        &'a self,
        id: &'a str,
        name: &'a str,
        args: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Decision> + Send + 'a>> {
        Box::pin(async move {
            if self.cancel.is_cancelled() {
                return Decision {
                    block: Some("Run stopped".to_owned()),
                    terminate: true,
                    args: None,
                };
            }
            // Go asks the gate outside its lock, since a plugin takes a moment to answer.
            let verdict = tokio::select! {
                verdict = gate::decide(&self.state, &self.origin, &self.dir, name, args, id) => verdict,
                _ = self.cancel.cancelled() => {
                    return Decision { block: Some("Run stopped".to_owned()), terminate: true, args: None };
                }
            };
            let rewritten = match verdict {
                gate::Verdict::Allow(rewritten) => rewritten,
                gate::Verdict::Block(reason) => {
                    return Decision {
                        block: Some(reason),
                        terminate: false,
                        args: None,
                    };
                }
            };
            let args = rewritten.as_deref().unwrap_or(args);
            if self.ended || self.failed.load(std::sync::atomic::Ordering::Relaxed) {
                return Decision {
                    block: Some("This stage cannot execute tools".to_owned()),
                    terminate: true,
                    args: None,
                };
            }
            self.called
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let recorded =
                self.state
                    .lock()
                    .unwrap()
                    .begin_effect(&self.run, id, name, args.as_bytes());
            match recorded {
                Ok(()) => Decision {
                    block: None,
                    terminate: false,
                    args: rewritten.clone(),
                },
                Err(_) => {
                    self.failed
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                    Decision {
                        block: Some("Could not record tool intent".to_owned()),
                        terminate: true,
                        args: None,
                    }
                }
            }
        })
    }

    fn after(&self, id: &str, _name: &str, failed: bool) {
        let _ = self.state.lock().unwrap().end_effect(&self.run, id, failed);
    }
}

/// Cancels the script when the call is dropped, as Go cancels the tool's context on Stop. The script winds down on
/// its own task, so the server is told and the receipts are settled.
struct StopOnDrop(codemode::Canceller);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel(codemode::PLAIN_ABORT);
    }
}

impl Runtime {
    /// The connections for this turn: the open session's, or a fresh set. An isolated turn's close with it.
    pub(super) async fn prepare_connections(
        &mut self,
        state: &State,
        agent: &str,
        scope: &str,
        chat: &str,
        stop: &str,
        run_id: &str,
        intro: bool,
        isolated: bool,
        review: bool,
    ) -> Result<()> {
        self.connections = Connections::none();
        self.transient = None;
        self.open_dir();
        if intro {
            close_session(agent, scope).await;
            return Ok(());
        }
        let (fingerprint, servers) = self.definition_fingerprint(state, agent);
        // The plugins' tools join the scripts' tools, except in an introduction or a review, and a change to them
        // reopens the session as Go's scope hash does.
        let plugins: Vec<codemode::Plugin> = if review {
            Vec::new()
        } else {
            crate::serve::plugins_api::agent_tools(state, chat)
                .into_iter()
                .map(|tool| codemode::Plugin {
                    tool,
                    chat: chat.to_owned(),
                    agent: agent.to_owned(),
                })
                .collect()
        };
        let fingerprint = format!(
            "{fingerprint}\0{}",
            plugins
                .iter()
                .map(|plugin| format!(
                    "{}\n{}\n{}\n{}",
                    plugin.tool.plugin,
                    plugin.tool.name,
                    plugin.tool.description,
                    plugin.tool.parameters
                ))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let keep = !isolated;
        if keep && let Some(connections) = reuse(agent, scope, &fingerprint) {
            self.connections = connections;
            return Ok(());
        }
        close_session(agent, scope).await;
        if servers.is_empty() && plugins.is_empty() {
            if let Some((agent, scope, fingerprint, checkout)) = self.pending_open.take() {
                worktree::opened(&agent, &scope, &fingerprint, &checkout);
            }
            return Ok(());
        }
        let connects = self.connects(state, agent, &servers);
        let (cancel, _guard) = self.turns.track_run(stop, run_id);
        let connections = tokio::select! {
            connections = Connections::open(&connects, &plugins) => connections,
            () = cancel.wait() => return Err("stopped".into()),
        };
        // Go's session health check: connections that did not answer leave a degraded session that the next turn
        // reopens, so it is not kept.
        if let Some((agent, scope, fingerprint, checkout)) = self.pending_open.take()
            && !connections.degraded()
        {
            worktree::opened(&agent, &scope, &fingerprint, &checkout);
        }
        if keep {
            let mut open = OPEN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            open.get_or_insert_default().insert(
                (agent.to_owned(), scope.to_owned()),
                (fingerprint, connections.clone()),
            );
        } else {
            self.transient = Some(connections.clone());
        }
        self.connections = connections;
        Ok(())
    }

    /// Go's session open makes the working folder (private, with its parents) before anything connects, so a probe or a
    /// local server started from it finds it.
    fn open_dir(&self) {
        let Some(definition) = self.definition.as_ref() else {
            return;
        };
        // A workspace's checkout is made by its own preparation, and only when a session opens.
        if self.worktree.is_some() || !definition.workspace.is_empty() {
            return;
        }
        let dir = self.data.join("agents").join(definition.agent.id());
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            let _ = std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir);
        }
        #[cfg(not(unix))]
        let _ = std::fs::create_dir_all(dir);
    }

    /// Ends the connections an isolated turn opened.
    pub(super) async fn release_transient(&mut self) {
        if let Some(connections) = self.transient.take() {
            connections.close().await;
        }
    }

    /// What each connection of the scope needs: its filled headers, the shell environment under its own, and for a
    /// remote one the filler of secret references in tool arguments.
    fn connects(
        &self,
        state: &State,
        agent: &str,
        servers: &[polymux_store::McpServer],
    ) -> Vec<Connect> {
        let parts = self.tools.parts();
        let cwd = self.workspace_dir().unwrap_or_default();
        let shell = self.shell.values(agent);
        servers
            .iter()
            .map(|server| {
                let headers = match parts {
                    Some((_, secrets, vault)) => crate::serve::agents_api::filled_headers(
                        state, secrets, vault, agent, server,
                    ),
                    None => Default::default(),
                };
                let mut env = shell.clone();
                env.extend(
                    server
                        .env
                        .iter()
                        .flatten()
                        .map(|(k, v)| (k.clone(), v.clone())),
                );
                let fill: Option<codemode::Fill> = match parts {
                    Some((state, secrets, vault)) if !server.url.is_empty() => {
                        let (state, secrets, vault) =
                            (state.clone(), secrets.clone(), vault.clone());
                        let (owner, target) = (agent.to_owned(), server.url.clone());
                        Some(Arc::new(move |args: &str| {
                            let mut filler = tools::Filler::new(
                                owner.clone(),
                                &target,
                                &state,
                                &secrets,
                                &vault,
                            );
                            let filled = filler.fill_lenient(args, tools::Escape::Json);
                            (filled, filler.values())
                        }))
                    }
                    _ => None,
                };
                Connect {
                    config: mcp::Config {
                        name: server.name.clone(),
                        url: server.url.clone(),
                        command: server.command.clone(),
                        args: server.args.clone(),
                        env,
                        headers,
                        cwd: cwd.clone(),
                        native_only: server.native_only,
                    },
                    fill,
                }
            })
            .collect()
    }

    /// Runs one codemode call, with the bookkeeping Go gives a tool row.
    pub(super) async fn codemode_tool(
        &mut self,
        state: &State,
        run: &mut Run,
        buffer: &mut ReplyBuffer,
        chat_state: &mut chat::State,
        coord: &coord::State,
        call: ToolCall<'_>,
    ) -> Result<Value> {
        // Go reports no start for the codemode call (its nested calls carry the effects), so the reply shows no chip
        // and the step's text stays open; only its completion is reported.
        let _ = &buffer;
        let tool = ToolActivity {
            id: call.call_id.clone(),
            run_id: run.id.clone(),
            name: call.name.clone(),
            status: "running".to_owned(),
            summary: None,
            output: None,
        };
        run.tools.push(tool.clone());
        let (canceller, cancel) = codemode::cancel_pair();
        let stop = StopOnDrop(canceller);
        let hooks = Arc::new(TurnHooks {
            state: state.clone(),
            run: run.id.clone(),
            origin: gate::Origin::of(run),
            dir: self.gate_dir(),
            ended: self.stage_ended(run, coord, &call.name),
            failed: Default::default(),
            cancel: cancel.clone(),
            called: Default::default(),
        });
        let task = tokio::spawn(codemode::run(
            self.connections.clone(),
            tool.id.clone(),
            call.args.get().to_owned(),
            hooks.clone(),
            cancel,
            self.image_input,
            Some(codemode::Host {
                state: state.clone(),
                turns: self.turns.clone(),
                run: run.id.clone(),
                thread: run.conversation_id.clone(),
                agent: run.agent_id.clone(),
            }),
        ));
        let joined = task.await;
        drop(stop);
        // A question a script's call asked left its line on the run record.
        gate::keep_waiting_status(state, run);
        self.hook_failed |= hooks.failed.load(std::sync::atomic::Ordering::Relaxed);
        if hooks.called.load(std::sync::atomic::Ordering::Relaxed) {
            chat_state.spoke = false;
            chat_state.bubbles = 0;
            chat_state.wall_bounced = false;
        }
        let (result, images) = match joined {
            Ok(Ok(reply)) => (Ok(reply.text), reply.images),
            // The script's own failure text is what the model reads, as Go returns it, with no harness block.
            Ok(Err(text)) => (
                Err(Box::new(super::tools::output::Rendered(text)) as _),
                Vec::new(),
            ),
            Err(error) => (Err(error.to_string().into()), Vec::new()),
        };
        self.close_tool(state, run, tool, result, images)
    }
}
