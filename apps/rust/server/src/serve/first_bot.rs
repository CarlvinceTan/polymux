use super::{Http, Result, work};
use crate::{Body, fail, full, model::Model, octet::Runtime, response};
use http_body_util::{BodyExt, Limited};
use hyper::{Request, Response, StatusCode, body::Incoming};
use polymux_store::{Agent, Store};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

pub(super) struct FirstBot {
    db: PathBuf,
    worker: PathBuf,
    slot: Mutex<Slot>,
    ready: watch::Sender<bool>,
    /// The proxy and SSH environment a command runs with, once the server's are running.
    shell: Mutex<crate::octet::tools::workspace::ShellEnv>,
    admission: Mutex<Option<watch::Receiver<crate::maintenance::Phase>>>,
}

type Prepared = (Runtime, Arc<str>);

#[derive(Default)]
struct Slot {
    agent: Option<Arc<str>>,
    pending: Option<Prepared>,
}

pub(super) fn check_data(data: &Path) -> Result<()> {
    let base = data
        .parent()
        .ok_or("missing disposable profile root")?
        .canonicalize()?;
    let temporary = std::env::temp_dir().canonicalize()?;
    if data.file_name().is_none_or(|name| name != "data")
        || base == temporary
        || base == Path::new("/private/tmp")
        || !(base.starts_with(&temporary)
            || cfg!(target_os = "macos") && base.starts_with("/private/tmp"))
    {
        return Err("first-bot mode requires a disposable temporary data directory".into());
    }
    Ok(())
}

impl FirstBot {
    pub(super) async fn open(
        db: &Path,
        worker: OsString,
        store: &mut Store,
        settings: &super::settings::Settings,
    ) -> Result<Self> {
        let worker = std::fs::canonicalize(worker)?;
        Runtime::check_worker(&worker, db.parent().ok_or("missing profile directory")?).await?;
        let mut first = Self {
            db: db.into(),
            worker,
            slot: Mutex::new(Slot::default()),
            ready: watch::Sender::new(false),
            shell: Mutex::new(crate::octet::tools::workspace::ShellEnv::default()),
            admission: Mutex::new(None),
        };
        if let Some(id) = store
            .first_bot()
            .map_err(|_| "first-bot mode requires an empty or owned profile")?
        {
            store.check_text_worker(&id)?;
            let agent = store.agent_model(&id)?;
            let definition = store
                .stored_definition(&id)?
                .ok_or("missing bot definition")?;
            let mut runtime = first.runtime(settings, &agent, &definition)?;
            runtime.check_session(store, &id, false).await?;
            store.reset_presence(&id)?;
            store.recover()?;
            let id: Arc<str> = id.into();
            *first.slot.get_mut().unwrap() = Slot {
                agent: Some(id.clone()),
                pending: Some((runtime, id)),
            };
        }
        Ok(first)
    }

    pub(super) fn agent(&self) -> Option<Arc<str>> {
        self.slot.lock().unwrap().agent.clone()
    }

    /// Supplies the environment a turn's commands run with, once it exists.
    pub(super) fn set_shell(&self, shell: crate::octet::tools::workspace::ShellEnv) {
        *self.shell.lock().unwrap() = shell;
    }

    /// Supplies the maintenance phase a turn's per-request context reads.
    pub(super) fn set_admission(&self, phase: watch::Receiver<crate::maintenance::Phase>) {
        *self.admission.lock().unwrap() = Some(phase);
    }

    pub(super) fn stop(&self, shutdown: &watch::Sender<bool>) {
        let _slot = self.slot.lock().unwrap();
        shutdown.send_replace(true);
    }

    pub(super) async fn run(http: Arc<Http>, mut stop: watch::Receiver<bool>) -> Result<()> {
        let first = http.first.as_ref().expect("missing first-bot slot");
        let mut ready = first.ready.subscribe();
        let (runtime, agent) = loop {
            if *stop.borrow() {
                return Ok(());
            }
            let next = first.slot.lock().unwrap().pending.take();
            if let Some(prepared) = next {
                break prepared;
            }
            tokio::select! {
                _ = stop.changed() => return Ok(()),
                changed = ready.changed() => changed?,
            }
        };
        work(runtime, http, agent, stop).await
    }

    pub(super) async fn create(&self, http: &Http, request: Request<Incoming>) -> Response<Body> {
        if ["origin", "sec-fetch-site"].into_iter().any(|name| {
            request
                .headers()
                .get(name)
                .is_some_and(|value| !value.is_empty())
        }) {
            return fail(
                StatusCode::FORBIDDEN,
                "native_only",
                "Use the Polymux app to create a bot.",
            );
        }
        let input = Limited::new(request.into_body(), 1 << 20)
            .collect()
            .await
            .ok()
            .and_then(|body| serde_json::from_slice::<Input>(&body.to_bytes()).ok());
        let Some(input) = input else {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid JSON request.",
            );
        };
        let name = input.name.trim();
        if name.is_empty() || name.len() > 128 {
            return fail(
                StatusCode::BAD_REQUEST,
                "invalid_profile",
                "Enter a valid bot name.",
            );
        }
        if !input.supported() {
            return fail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported_profile",
                "First-bot mode supports the default avatar and a plain text bot with no initial task.",
            );
        }
        tokio::task::block_in_place(|| self.publish(http, name))
    }

    fn publish(&self, http: &Http, name: &str) -> Response<Body> {
        let maintenance = http
            .maintenance
            .as_ref()
            .expect("first-bot mode requires admission");
        if self.agent().is_some() {
            return occupied();
        }
        if maintenance.while_running(|| ()).is_none() {
            return super::updating();
        }
        let _settings = http.settings.writes.lock().unwrap();
        let snapshot = http.settings.store.snapshot();
        let Ok(id) = bot_id() else {
            return server_error();
        };
        let value = json!({
            "id": &id,
            "name": name,
            "role": "",
            "provider": snapshot.default_provider,
            "model": snapshot.default_model,
            "reasoning": snapshot.default_reasoning,
            "fallback": {"mode":"off"},
            "active": false,
            "avatar": default_avatar(),
        });
        let Ok(agent) = serde_json::from_value::<Agent>(value.clone()) else {
            return server_error();
        };
        // The stored definition lands with the introduction below, so the runtime
        // that answers it starts from the model's own agent and this slice's tools.
        let definition = polymux_store::StoredDefinition::for_agent(agent.clone(), &[]);
        let Ok(runtime) = self.runtime(&http.settings, &agent, &definition) else {
            return fail(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported_model",
                "Choose a supported configured text model and provide its scoped API key.",
            );
        };
        let Some(body) = polymux_settings::to_json(&agent) else {
            return server_error();
        };
        let definition =
            json!({"agent":value,"prompt":"","tools":["read","write","edit","bash","find","ls"]})
                .to_string();
        maintenance
            .while_running(|| {
                let mut slot = self.slot.lock().unwrap();
                if *http.admission.borrow() {
                    return fail(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "closing",
                        "The server is restarting. Try again shortly.",
                    );
                }
                if slot.agent.is_some() {
                    return occupied();
                }
                match http
                    .state
                    .lock()
                    .unwrap()
                    .create_first_bot(agent, &definition)
                {
                    Ok(true) => {
                        let id: Arc<str> = id.into();
                        slot.agent = Some(id.clone());
                        slot.pending = Some((runtime, id));
                        self.ready.send_replace(true);
                        response(
                            StatusCode::CREATED,
                            "application/json",
                            full(format!("{body}\n")),
                        )
                    }
                    Ok(false) => occupied(),
                    Err(_) => server_error(),
                }
            })
            .unwrap_or_else(super::updating)
    }

    fn runtime(
        &self,
        settings: &super::settings::Settings,
        agent: &Agent,
        definition: &polymux_store::StoredDefinition,
    ) -> Result<Runtime> {
        let mut model =
            Model::registered_agent(&settings.key_dir, agent, &settings.store.providers())?;
        model.validate_profile()?;
        let mut runtime = Runtime::for_serve(
            &self.db,
            self.worker.clone().into_os_string(),
            model,
            definition,
        )?;
        runtime.shell = self.shell.lock().unwrap().clone();
        runtime.admission = self.admission.lock().unwrap().clone();
        Ok(runtime)
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Input {
    name: String,
    role: String,
    prompt: String,
    model: Option<String>,
    provider: Option<String>,
    avatar: Option<Value>,
    #[serde(rename = "sectionID")]
    section: Option<String>,
    initial_task: Option<String>,
}

impl Input {
    fn supported(&self) -> bool {
        self.role.trim().is_empty()
            && self.prompt.trim().is_empty()
            && self.model.is_none()
            && self.provider.is_none()
            && self.section.is_none()
            && self
                .initial_task
                .as_deref()
                .is_none_or(|task| task.trim().is_empty())
            && self
                .avatar
                .as_ref()
                .is_none_or(|avatar| *avatar == default_avatar())
    }
}

/// A production profile that never held a bot starts with the default bot,
/// unless `POLYMUX_DEFAULT_BOT=0` turns it off. Fixture modes never get one.
pub(super) fn seed_default(store: &mut Store, production: bool) -> Result<()> {
    if production && wanted(std::env::var_os("POLYMUX_DEFAULT_BOT")) {
        store.seed_default()?;
    }
    Ok(())
}

fn wanted(toggle: Option<OsString>) -> bool {
    toggle.is_none_or(|value| value != "0")
}

pub(super) fn bot_id() -> Result<String> {
    let mut id = [0; 16];
    SystemRandom::new()
        .fill(&mut id)
        .map_err(|_| "bot randomness unavailable")?;
    Ok(id.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn default_avatar() -> Value {
    let blocks: Vec<_> = [
        ("idle", 2.4), ("thinking", 2.6), ("wink", 1.6), ("wide", 1.8),
        ("alert", 2.4), ("notify", 2.2), ("exclaim", 2.0), ("sleep", 2.4),
        ("egg", 1.8), ("hexagon", 1.6), ("play", 2.0), ("orbit", 3.4),
        ("burst", 2.6), ("comet", 2.4),
    ].into_iter().enumerate().map(|(i, (state, duration))| {
        json!({"id": format!("00000000-0000-4000-8000-{:012}", i+1), "state": state, "duration": duration})
    }).collect();
    json!({"shape":"cercle","color":"encre","expression":"neutre","followCursor":true,
        "animates":true,"playSequence":false,"blocks":blocks})
}

fn occupied() -> Response<Body> {
    fail(
        StatusCode::CONFLICT,
        "first_bot_exists",
        "This server already has its first bot.",
    )
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not create the first bot.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_bot_opt_out() {
        assert!(wanted(None));
        assert!(wanted(Some("1".into())));
        assert!(!wanted(Some("0".into())));
    }
}
