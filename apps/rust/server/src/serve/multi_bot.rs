use super::{Result, settings::Settings};
use crate::{model::Model, octet::Runtime};
use polymux_store::Store;
use std::{
    collections::HashSet,
    ffi::OsString,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) fn parse_ids(input: &str) -> Result<Vec<String>> {
    let ids: Vec<_> = input.split(',').collect();
    if !(2..=16).contains(&ids.len())
        || ids.iter().any(|id| {
            id.is_empty()
                || id.len() > 128
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        })
        || ids.iter().collect::<HashSet<_>>().len() != ids.len()
    {
        return Err("--octet-agents requires 2–16 distinct direct bot IDs".into());
    }
    Ok(ids.into_iter().map(str::to_owned).collect())
}

pub(super) async fn prepare(
    db: &Path,
    store: &mut Store,
    settings: &Settings,
    worker: OsString,
    ids: Vec<String>,
    import_pig: bool,
) -> Result<Vec<(Runtime, Arc<str>)>> {
    store
        .check_text_workers(&ids)
        .map_err(|_| "serve Octet requires registered direct agents and supported pending work")?;
    let data = db.parent().ok_or("missing profile directory")?;
    let sessions = data.join("octet");
    let mut files = HashSet::new();
    for pointer in store.octet_pointers()? {
        if let Some(identity) = file_identity(&sessions, &pointer)?
            && !files.insert(identity)
        {
            return Err("multi-bot mode refuses a shared Octet transcript".into());
        }
    }
    let worker = crate::sys::canonicalize(worker)?;
    Runtime::check_worker(&worker, data).await?;
    let providers = settings.store.providers();
    let mut workers = Vec::with_capacity(ids.len());
    let mut pending = Vec::new();
    for id in &ids {
        let definition = store
            .text_agent(id)
            .map_err(|_| "multi-bot mode requires uncustomized tool-free agent definitions")?;
        let mut model = Model::registered_agent(&settings.key_dir, &definition, &providers)?;
        model.validate_profile()?;
        let stored = store
            .stored_definition(id)?
            .ok_or("missing bot definition")?;
        let mut runtime = Runtime::for_serve(db, worker.clone().into_os_string(), model, &stored)?;
        let pointer = match store.session(id) {
            Ok(pointer) => Some(pointer),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(err) => return Err(err.into()),
        };
        if let Some(source) = pointer
            .as_ref()
            .filter(|p| import_pig && p.starts_with("durable:"))
        {
            let info = data.join("durable.db").symlink_metadata()?;
            if !info.is_file() || crate::sys::path_links(&data.join("durable.db"))? != 1 {
                return Err("multi-bot mode refuses a linked PiG database".into());
            }
            runtime
                .stage_direct_import(store, source.clone(), id)
                .await?;
        } else if let Some(path) = pointer
            .as_deref()
            .and_then(|p| p.strip_prefix("octet-pending:"))
        {
            pending.push((id, path.to_owned()));
        } else {
            runtime.check_session(store, id, false).await?;
        }
        workers.push((runtime, Arc::from(id.as_str())));
    }
    for (id, path) in pending {
        store.forget_pending_octet(id, &path)?;
    }
    for id in &ids {
        store.reset_presence(id)?;
    }
    store.recover()?;
    Ok(workers)
}

pub(super) fn file_identity(sessions: &Path, pointer: &str) -> Result<Option<(u64, u64)>> {
    let (pending, file) = match pointer.split_once(':') {
        Some(("octet", file)) => (false, file),
        Some(("octet-pending", file)) => (true, file),
        _ => return Err("expected an Octet transcript pointer".into()),
    };
    let file = PathBuf::from(file);
    if file
        .file_name()
        .is_none_or(|name| sessions.join(name).as_os_str() != file.as_os_str())
        || file.extension().is_none_or(|ext| ext != "jsonl")
    {
        return Err("multi-bot mode requires a local Octet transcript path".into());
    }
    if crate::sys::canonicalize(sessions)? != sessions {
        return Err("multi-bot mode refuses a linked transcript directory".into());
    }
    match file.symlink_metadata() {
        Ok(info) if info.is_file() && crate::sys::path_links(&file)? == 1 => {
            Ok(Some(crate::sys::path_id(&file)?))
        }
        Err(err) if pending && err.kind() == ErrorKind::NotFound => Ok(None),
        _ => Err("multi-bot mode refuses a missing or linked Octet transcript".into()),
    }
}
