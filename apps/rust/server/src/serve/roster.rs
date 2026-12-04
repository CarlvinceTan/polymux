//! One Octet actor for every stored agent definition, started and retired as bots come and go.
use super::{Http, Result, multi_bot::file_identity, settings::Settings};
use crate::{model::Model, octet::Runtime};
use polymux_store::Store;
use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{sync::watch, task::JoinSet};

pub(super) struct Roster {
    db: PathBuf,
    worker: PathBuf,
}

impl Roster {
    pub(super) async fn open(db: &Path, worker: OsString, store: &mut Store) -> Result<Self> {
        let data = db.parent().ok_or("missing profile directory")?;
        let worker = fs::canonicalize(worker)?;
        Runtime::check_worker(&worker, data).await?;
        let ids = store.defined_agents()?;
        store
            .check_text_workers(&ids)
            .map_err(|_| "serve Octet requires supported pending work")?;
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
        store.recover()?;
        Ok(Self {
            db: db.into(),
            worker,
        })
    }

    pub(super) async fn run(
        self: Arc<Self>,
        http: Arc<Http>,
        mut stop: watch::Receiver<bool>,
    ) -> Result<()> {
        let mut actors = JoinSet::new();
        let mut running = HashSet::new();
        loop {
            // Subscribe before listing, so a bot created in between still wakes the loop.
            let (changed, ids) = {
                let store = http.state.lock().unwrap();
                (store.sidebar_changed(), store.defined_agents()?)
            };
            for id in ids {
                if !*stop.borrow() && running.insert(id.clone()) {
                    actors.spawn(self.clone().actor(http.clone(), id.into(), stop.clone()));
                }
            }
            tokio::select! {
                biased;
                _ = stop.wait_for(|stopped| *stopped) => break,
                Some(ended) = actors.join_next() => {
                    running.remove(&*ended??);
                }
                _ = changed.notified() => {}
            }
        }
        while let Some(ended) = actors.join_next().await {
            ended??;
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
                let runtime = match self.runtime(&http.settings, &store, &agent) {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        eprintln!("bot {agent} cannot run yet: {error}");
                        return Ok(None);
                    }
                };
                match store.job(&agent) {
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    job => job.map(|job| Some((job, runtime))),
                }
            })?;
            let Some(((job, mut runtime), _permit)) = claim else {
                tokio::select! {
                    biased;
                    _ = stop.changed() => break,
                    _ = changes.changed() => {}
                    _ = wake.notified() => {}
                    _ = changed.notified() => {}
                }
                continue;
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
                if http.state.lock().unwrap().has_definition(&agent)? {
                    return Err(error);
                }
                break;
            }
        }
        Ok(agent)
    }

    fn runtime(&self, settings: &Settings, store: &Store, agent: &str) -> Result<Runtime> {
        let data = self.db.parent().ok_or("missing profile directory")?;
        let model = Model::load(data, || {
            let definition = store.agent_model(agent)?;
            Model::registered_agent(&settings.key_dir, &definition, &settings.store.providers())
        })?;
        Runtime::for_serve(&self.db, self.worker.clone().into_os_string(), model)
    }
}
