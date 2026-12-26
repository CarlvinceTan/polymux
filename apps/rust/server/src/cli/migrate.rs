// Ports apps/server/cmd/polymux/migrate.go: `export FILE` and `import FILE [--force]`.
use super::{Result, archive, data_dir, fail, path_error};
use crate::sys::OpenOptionsExt;
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    path::Path,
};

pub(crate) fn command(name: &str, args: impl Iterator<Item = OsString>) -> Result<()> {
    let mut args = args;
    let file = args
        .next()
        .ok_or_else(|| fail(format!("usage: polymux {name} FILE [--force]")))?;
    let force = args.next().is_some_and(|arg| arg == "--force");
    let path = Path::new(&file);
    if name == "export" {
        export(path)
    } else {
        import(path, force)
    }
}

fn export(path: &Path) -> Result<()> {
    let root = data_dir()?;
    crate::sys::canonicalize(&root).map_err(|err| {
        fail(format!(
            "data directory is unavailable: {}",
            path_error("lstat", &archive::resolved_prefix(&root), &err)
        ))
    })?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| fail(path_error("open", path, &err)))?;
    archive::write(&mut file, &root)
}

fn import(path: &Path, force: bool) -> Result<()> {
    let root = data_dir()?;
    if !force && fs::read_dir(&root).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(fail(
            "data directory is not empty; stop the server and pass --force to replace it",
        ));
    }
    let mut file = File::open(path).map_err(|err| fail(path_error("open", path, &err)))?;
    archive::read(&mut file, &root)
}
