//! One Octet actor for every stored agent definition, started and retired as bots come and go.
use super::{Http, Result, multi_bot::file_identity, settings::Settings};
use crate::{model::Model, octet::Runtime};
use polymux_store::{ChatError, Store};
use std::{
    collections::HashSet,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{sync::watch, task::JoinSet};

pub(super) struct Roster {
    db: PathBuf,
    worker: PathBuf,
    tools: std::sync::Mutex<crate::octet::tools::Access>,
    admission: std::sync::Mutex<Option<watch::Receiver<crate::maintenance::Phase>>>,
}

impl Roster {
    pub(super) async fn open(db: &Path, worker: OsString, store: &mut Store) -> Result<Self> {
        let data = db.parent().ok_or("missing profile directory")?;
        let worker = crate::sys::canonicalize(worker)?;
        Runtime::check_worker(&worker, data).await?;
        let ids = store.defined_agents()?;
        let sessions = data.join("octet");
        let mut files = HashSet::new();
        for pointer in store.octet_pointers()? {
            if let Some(identity) = file_identity(&sessions, &pointer)?
                && !files.insert(identity)
            {
                return Err("serve Octet refuses a shared Octet transcript".into());
            }
        }
        for id in &ids {
            match store.session(id) {
                Ok(pointer) => {
                    if let Some(path) = pointer.strip_prefix("octet-pending:") {
                        store.forget_pending_octet(id, path)?;
                    }
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => {}
                Err(err) => return Err(err.into()),
            }
            store.reset_presence(id)?;
        }
        store.forget_all_pending_octet_groups()?;
        store.recover()?;
        Ok(Self {
            db: db.into(),
            worker,
            tools: std::sync::Mutex::new(crate::octet::tools::Access::default()),
            admission: std::sync::Mutex::new(None),
        })
    }

    pub(super) async fn run(
        self: Arc<Self>,
        http: Arc<Http>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<()> {
        let mut actors = JoinSet::new();
        let mut children = JoinSet::new();
        let mut running_agents = HashSet::new();
        let mut running_groups = HashSet::new();
        loop {
            // Subscribe before listing, so a bot or group created in between still wakes the loop.
            let (changed, ids, groups) = {
                let store = http.state.lock().unwrap();
                (
                    store.sidebar_changed(),
                    store.defined_agents()?,
                    // Go runs group and task threads on the same worker loop.
                    {
                        let mut shared = store.group_threads()?;
                        shared.extend(store.task_threads()?);
                        shared
                    },
                )
            };
            for id in ids {
                if !*stop.borrow() && running_agents.insert(id.clone()) {
                    let me = self.clone();
                    let actor_http = http.clone();
                    let actor_stop = stop.clone();
                    let actor_id = id.clone();
                    actors.spawn(async move {
                        let id = me.actor(actor_http, actor_id.into(), actor_stop).await?;
                        Ok::<(bool, Arc<str>), Box<dyn std::error::Error + Send + Sync>>((
                            false, id,
                        ))
                    });
                    // Go's workChildren: a sibling loop runs child tasks as they are
                    // queued, so a parent that waits for one never blocks its own turn.
                    let me = self.clone();
                    let child_http = http.clone();
                    let child_stop = stop.clone();
                    let child_id = id.clone();
                    children.spawn(async move {
                        let _ = me.children(child_http, child_id.into(), child_stop).await;
                        Ok::<(), ()>(())
                    });
                }
            }
            for id in groups {
                if !*stop.borrow() && running_groups.insert(id.clone()) {
                    let me = self.clone();
                    let http = http.clone();
                    let stop = stop.clone();
                    actors.spawn(async move {
                        let id = super::group::actor(me, http, id.into(), stop).await?;
                        Ok::<(bool, Arc<str>), Box<dyn std::error::Error + Send + Sync>>((true, id))
                    });
                }
            }
            tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => break,
                Some(ended) = actors.join_next() => {
                    let (is_group, id) = ended??;
                    if is_group {
                        running_groups.remove(&*id);
                    } else {
                        running_agents.remove(&*id);
                    }
                }
                _ = changed.notified() => {}
            }
            // A child worker exits when its bot is deleted or has nothing queued.
            while let Some(ended) = children.try_join_next() {
                if let Err(error) = ended {
                    log!("child worker ended: {error}");
                }
            }
        }
        while let Some(ended) = actors.join_next().await {
            ended??;
        }
        while let Some(ended) = children.join_next().await {
            if let Err(error) = ended {
                log!("child worker ended: {error}");
            }
        }
        Ok(())
    }

    /// Runs one bot's queued child tasks, each on its own worker loop.
    async fn children(
        self: Arc<Self>,
        http: Arc<Http>,
        agent: Arc<str>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<()> {
        let Some(maintenance) = http.maintenance.as_ref() else {
            return Ok(());
        };
        let mut changes = maintenance.changes();
        let mut submissions = 0;
        while !*stop.borrow() {
            let (wake, changed) = {
                let store = http.state.lock().unwrap();
                let changed = store.sidebar_changed();
                if !store.has_definition(&agent).unwrap_or(false) {
                    break;
                }
                (store.job_queued(&agent), changed)
            };
            let claim = maintenance.claim(|| {
                let store = http.state.lock().unwrap();
                if !store.has_queued_child(&agent)? {
                    return Ok(None);
                }
                let runtime = self
                    .runtime(&http.settings, &store, &agent, &http.shell_env())
                    .map_err(|error| unbuilt(&http.settings, &store, &agent, error));
                match store.child_job(&agent) {
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    job => job.map(|job| Some((job, runtime))),
                }
            });
            let claim = match claim {
                Ok(claim) => claim,
                Err(error) => {
                    log!("child worker for {agent} could not claim: {error}");
                    break;
                }
            };
            let Some(((job, runtime), _permit)) = claim else {
                tokio::select! {
                    biased;
                    _ = stop.changed() => break,
                    _ = changes.changed() => {}
                    _ = wake.notified() => {}
                    _ = changed.notified() => {}
                }
                continue;
            };
            let mut runtime = match runtime {
                Ok(runtime) => runtime,
                Err((error, summary)) => {
                    log!("child task {job} on {agent} cannot run: {}", error.detail);
                    refuse(&http, &agent, &job, error, summary)?;
                    continue;
                }
            };
            runtime.turns = http.turns.clone();
            runtime.ids = submissions;
            let result = runtime
                .execute(
                    http.state.clone(),
                    &agent,
                    &job,
                    &http.clients,
                    Some(&http.auth),
                )
                .await;
            submissions = runtime.ids;
            if let Err(error) = result {
                if !http
                    .state
                    .lock()
                    .unwrap()
                    .has_definition(&agent)
                    .unwrap_or(false)
                {
                    break;
                }
                log!("child task {job} on {agent} failed: {error}");
                let failed = failed(error.to_string());
                refuse(&http, &agent, &job, failed, "Reply failed")?;
            }
        }
        Ok(())
    }

    /// Runs one bot's queued turns until it is deleted or the server stops.
    async fn actor(
        self: Arc<Self>,
        http: Arc<Http>,
        agent: Arc<str>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<Arc<str>> {
        let maintenance = http
            .maintenance
            .as_ref()
            .expect("foreground worker needs admission");
        let mut changes = maintenance.changes();
        // The worker's submission counter outlives the per-turn runtime.
        let mut submissions = 0;
        while !*stop.borrow() {
            let (wake, changed) = {
                let store = http.state.lock().unwrap();
                let changed = store.sidebar_changed();
                if !store.has_definition(&agent)? {
                    break;
                }
                (store.job_queued(&agent), changed)
            };
            let claim = maintenance.claim(|| {
                let store = http.state.lock().unwrap();
                if !store.has_queued_job(&agent)? {
                    return Ok(None);
                }
                // Built for each turn, so a model or provider edit applies to the next one.
                let runtime = self
                    .runtime(&http.settings, &store, &agent, &http.shell_env())
                    .map_err(|error| unbuilt(&http.settings, &store, &agent, error));
                match store.job(&agent) {
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    job => job.map(|job| Some((job, runtime))),
                }
            })?;
            let Some(((job, runtime), _permit)) = claim else {
                tokio::select! {
                    biased;
                    _ = stop.changed() => break,
                    _ = changes.changed() => {}
                    _ = wake.notified() => {}
                    _ = changed.notified() => {}
                }
                continue;
            };
            let mut runtime = match runtime {
                Ok(runtime) => runtime,
                Err((error, summary)) => {
                    log!("bot {agent} cannot run: {}", error.detail);
                    refuse(&http, &agent, &job, error, summary)?;
                    continue;
                }
            };
            runtime.turns = http.turns.clone();
            runtime.ids = submissions;
            let result = runtime
                .execute(
                    http.state.clone(),
                    &agent,
                    &job,
                    &http.clients,
                    Some(&http.auth),
                )
                .await;
            submissions = runtime.ids;
            if let Err(error) = result {
                // A bot deleted mid-turn takes its rows with it.
                if !http.state.lock().unwrap().has_definition(&agent)? {
                    break;
                }
                // One job the runtime cannot run must not take the server down.
                log!("bot {agent} could not run job {job}: {error}");
                let failed = failed(error.to_string());
                refuse(&http, &agent, &job, failed, "Reply failed")?;
            }
        }
        Ok(agent)
    }

    pub(super) fn set_tools(&self, tools: crate::octet::tools::Access) {
        *self.tools.lock().unwrap() = tools;
    }

    pub(super) fn set_admission(&self, phase: watch::Receiver<crate::maintenance::Phase>) {
        *self.admission.lock().unwrap() = Some(phase);
    }

    pub(super) fn runtime(
        &self,
        settings: &Settings,
        store: &Store,
        agent: &str,
        shell: &crate::octet::tools::workspace::ShellEnv,
    ) -> Result<Runtime> {
        let data = self.db.parent().ok_or("missing profile directory")?;
        let snapshot = settings.store.snapshot();
        let model = Model::or_server(
            data,
            Model::for_turn(
                &settings.key_dir,
                &store.agent_model(agent)?,
                &settings.store.providers(),
                (&snapshot.default_provider, &snapshot.default_model),
            ),
        )?;
        let definition = store
            .stored_definition(agent)?
            .ok_or("missing bot definition")?;
        let mut runtime = Runtime::for_serve(
            &self.db,
            self.worker.clone().into_os_string(),
            model,
            &definition,
        )?;
        runtime.tools = self.tools.lock().unwrap().clone();
        runtime.shell = shell.clone();
        runtime.admission = self.admission.lock().unwrap().clone();
        Ok(runtime)
    }
}

pub(super) fn failed(detail: String) -> ChatError {
    ChatError {
        code: "provider".to_owned(),
        message: "The agent could not complete this reply.".to_owned(),
        detail,
    }
}

/// Go's failure codes for a turn whose model cannot be built.
pub(super) fn unbuilt(
    _settings: &Settings,
    _store: &Store,
    _agent: &str,
    error: Box<dyn std::error::Error + Send + Sync>,
) -> (ChatError, &'static str) {
    match error.downcast_ref::<crate::model::Unconfigured>() {
        Some(crate::model::Unconfigured::None) => return (ChatError {
            code: "no_provider".to_owned(),
            message: "No provider is set up. Add one in Settings.".to_owned(),
            detail: error.to_string(),
        }, "No provider"),
        Some(crate::model::Unconfigured::Unsuitable) => return (ChatError {
            code: "no_suitable_model".to_owned(),
            message: "No suitable model is turned on. Choose a model for this bot, or turn one on in Settings."
                .to_owned(),
            detail: error.to_string(),
        }, "No suitable model"),
        Some(crate::model::Unconfigured::Missing) => {}
        None => return (failed(error.to_string()), "Reply failed"),
    }
    let error = ChatError {
        code: "provider_missing".to_owned(),
        message: "This bot’s provider is no longer configured. Choose a model in its profile."
            .to_owned(),
        detail: error.to_string(),
    };
    (error, "Provider unavailable")
}

fn refuse(http: &Http, agent: &str, job: &str, error: ChatError, summary: &str) -> Result<()> {
    let mut store = http.state.lock().unwrap();
    store.refuse_job(agent, agent, job, error, summary)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Unconfigured;

    #[test]
    fn no_provider_and_no_suitable_model_say_different_things() {
        let dir = std::env::temp_dir().join(format!("polymux-unbuilt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings::open(&dir, dir.join("keys")).unwrap();
        let store = Store::open(&dir.join("polymux.db")).unwrap();
        let shown = |error: Unconfigured| {
            let (error, summary) = unbuilt(&settings, &store, "bot", error.into());
            (error.code, error.message, summary)
        };
        assert_eq!(
            shown(Unconfigured::None),
            (
                "no_provider".into(),
                "No provider is set up. Add one in Settings.".into(),
                "No provider"
            )
        );
        assert_eq!(
            shown(Unconfigured::Unsuitable),
            (
                "no_suitable_model".into(),
                "No suitable model is turned on. Choose a model for this bot, or turn one on in Settings."
                    .into(),
                "No suitable model"
            )
        );
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
