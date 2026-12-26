//! `polymux host` on Windows: a per-user Task Scheduler task that starts at logon.
//!
//! Task Scheduler can't pass environment variables, restarts only when an action
//! fails to launch, and ends a task by terminating it. So the task runs
//! `polymux host run SETTINGS`, which reads the saved POLYMUX_* settings, leaves its
//! console, and keeps `serve` running in a job object. A named event asks both to
//! stop cleanly; a named mutex shows the launcher is running.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use tokio::time::sleep;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const LABEL: &str = "com.flarehq.polymux.server";
const PASSED: &[&str] = &[
    "POLYMUX_DATA_DIR",
    "POLYMUX_DEFAULT_BOT",
    "POLYMUX_DEV",
    "POLYMUX_HOST_DIR",
    "POLYMUX_HOST_LABEL",
    "POLYMUX_LISTEN",
    "POLYMUX_LOG_DIR",
    "POLYMUX_NO_MDNS",
    "POLYMUX_TUNNEL",
];
/// launchd's default throttle: a server that exits sooner waits out the rest.
const THROTTLE: Duration = Duration::from_secs(10);

/// Whether `host run` started this server and will start it again after it exits.
pub(crate) fn supervised() -> bool {
    env::var_os(crate::sys::STOP_EVENT).is_some_and(|value| !value.is_empty())
}

/// A retired profile must not come back: remove the task and stop the launcher
/// once this server exits.
pub(crate) fn retire() -> Result<()> {
    if !supervised() {
        return Ok(());
    }
    let task = Task::open()?;
    task.delete()?;
    crate::sys::set_event(&task.stop_event())?;
    Ok(())
}

pub(crate) async fn run(mut args: impl Iterator<Item = OsString>) -> Result<()> {
    const USAGE: &str = "usage: polymux host install|remove|status";
    let action = args.next().ok_or(USAGE)?;
    if action == "run" {
        let settings = args.next().ok_or("usage: polymux host run SETTINGS")?;
        return launch(Path::new(&settings)).await;
    }
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let task = Task::open()?;
    match action.to_str() {
        Some("install") => {
            let data = crate::cli::data_dir()?;
            let retired = crate::serve::retirement(&data)?;
            if retired.try_exists()? {
                task.stop()?;
                if data.try_exists()? {
                    return Err("retired profile still present; refusing to replace it".into());
                }
                fs::remove_file(&retired)?;
            }
            task.install(&crate::sys::canonicalize(env::current_exe()?)?)?;
            wait_for_server(&crate::cli::host_address(), Duration::from_secs(30)).await
        }
        Some("remove") => task.remove(),
        Some("status") => {
            let state = match (task.installed(), task.running()) {
                (false, _) => "not installed",
                (true, true) => "running",
                (true, false) => "installed, not running",
            };
            println!("{}: {state}", task.label);
            Ok(())
        }
        Some("update" | "forget" | "delete") => {
            Err("this host command is not available on Windows yet".into())
        }
        _ => Err(format!("unknown host command {:?}", action.to_string_lossy()).into()),
    }
}

fn nonempty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

struct Task {
    label: String,
    /// The saved settings `host run` reads.
    settings: PathBuf,
    logs: PathBuf,
}

impl Task {
    fn open() -> Result<Self> {
        let base = crate::sys::polymux_dir()?;
        let label = nonempty("POLYMUX_HOST_LABEL").unwrap_or_else(|| LABEL.to_owned());
        if label.is_empty()
            || !label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        {
            return Err(
                "POLYMUX_HOST_LABEL may hold only letters, digits, '.', '-' and '_'".into(),
            );
        }
        let dir = nonempty("POLYMUX_HOST_DIR").map_or_else(|| base.join("host"), PathBuf::from);
        let logs = nonempty("POLYMUX_LOG_DIR").map_or_else(|| base.join("logs"), PathBuf::from);
        Ok(Self {
            settings: dir.join(format!("{label}.json")),
            label,
            logs,
        })
    }

    fn mutex(&self) -> String {
        format!(r"Local\polymux-host-{}", self.label)
    }

    fn stop_event(&self) -> String {
        format!(r"Local\polymux-stop-{}", self.label)
    }

    fn installed(&self) -> bool {
        schtasks(&["/Query", "/TN", &self.label]).is_ok()
    }

    fn running(&self) -> bool {
        crate::sys::mutex_exists(&self.mutex())
    }

    fn install(&self, binary: &Path) -> Result<()> {
        let dir = self.settings.parent().ok_or("missing host folder")?;
        fs::create_dir_all(dir)?;
        fs::create_dir_all(&self.logs)?;
        self.stop()?;
        let settings: BTreeMap<String, String> = PASSED
            .iter()
            .filter_map(|name| nonempty(name).map(|value| ((*name).to_owned(), value)))
            .collect();
        fs::write(&self.settings, serde_json::to_vec_pretty(&settings)?)?;
        let definition = self.settings.with_extension("xml");
        let xml = unit(&crate::sys::user_sid()?, binary, &self.settings)?;
        // schtasks reads a task definition as UTF-16 with a byte order mark.
        let bytes: Vec<u8> = std::iter::once(0xFEFF)
            .chain(xml.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        fs::write(&definition, bytes)?;
        let created = schtasks(&[
            "/Create",
            "/F",
            "/TN",
            &self.label,
            "/XML",
            text(&definition)?,
        ]);
        let _ = fs::remove_file(&definition);
        created?;
        schtasks(&["/Run", "/TN", &self.label])?;
        Ok(())
    }

    fn remove(&self) -> Result<()> {
        self.stop()?;
        if self.installed() {
            self.delete()?;
        }
        match fs::remove_file(&self.settings) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }

    fn delete(&self) -> Result<()> {
        schtasks(&["/Delete", "/F", "/TN", &self.label])
    }

    /// Asks the launcher and its server to stop, ending the task only if they don't.
    fn stop(&self) -> Result<()> {
        if !self.running() {
            return Ok(());
        }
        crate::sys::set_event(&self.stop_event())?;
        if self.gone(Duration::from_secs(40)) {
            return Ok(());
        }
        let _ = schtasks(&["/End", "/TN", &self.label]);
        if self.gone(Duration::from_secs(10)) {
            return Ok(());
        }
        Err("the server didn't stop".into())
    }

    fn gone(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            if !self.running() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        !self.running()
    }
}

fn text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| "service paths must be UTF-8".into())
}

fn schtasks(args: &[&str]) -> Result<()> {
    let root = env::var_os("SystemRoot").ok_or("%SystemRoot% is not defined")?;
    let output = Command::new(PathBuf::from(root).join("System32").join("schtasks.exe"))
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let mut message = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if message.is_empty() {
        message = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    }
    Err(format!("schtasks {}: {message}", args[0]).into())
}

fn escape_xml(value: &str) -> String {
    let mut escaped = String::new();
    for c in value.chars() {
        match c {
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// The task: this user only, at logon, with their own token so Credential Manager
/// and DPAPI work, never stopped for time, battery or idle, at normal priority.
fn unit(user: &str, binary: &Path, settings: &Path) -> Result<String> {
    let user = escape_xml(user);
    let command = escape_xml(text(binary)?);
    let arguments = escape_xml(&format!("host run \"{}\"", text(settings)?));
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Polymux server</Description></RegistrationInfo>
  <Triggers>
    <LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <IdleSettings><StopOnIdleEnd>false</StopOnIdleEnd><RestartOnIdle>false</RestartOnIdle></IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
    <RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec><Command>{command}</Command><Arguments>{arguments}</Arguments></Exec>
  </Actions>
</Task>
"#
    ))
}

async fn wait_for_server(address: &str, limit: Duration) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()?;
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if client.get(format!("{address}/health")).send().await.is_ok() {
            return Ok(());
        }
        sleep(Duration::from_millis(200)).await;
    }
    Err("the server didn't start; see host.log in its log folder".into())
}

/// `host run`: keeps `serve` running with the saved settings until asked to stop.
async fn launch(settings: &Path) -> Result<()> {
    let saved: BTreeMap<String, String> = serde_json::from_slice(&fs::read(settings)?)?;
    let label = saved
        .get("POLYMUX_HOST_LABEL")
        .cloned()
        .unwrap_or_else(|| LABEL.to_owned());
    let task = Task {
        label,
        settings: settings.to_path_buf(),
        logs: saved.get("POLYMUX_LOG_DIR").map_or_else(
            || crate::sys::polymux_dir().map(|dir| dir.join("logs")),
            |dir| Ok(PathBuf::from(dir)),
        )?,
    };
    let Some(_running) = crate::sys::hold_mutex(&task.mutex())? else {
        return Ok(());
    };
    let event = crate::sys::create_event(&task.stop_event())?;
    let mut stopped = crate::sys::signalled(event);
    crate::sys::detach_console();
    fs::create_dir_all(&task.logs)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(task.logs.join("host.log"))?;
    let binary = env::current_exe()?;
    loop {
        let started = Instant::now();
        let mut command = tokio::process::Command::new(&binary);
        command
            .arg("serve")
            .env_remove("POLYMUX_HOST_LABEL")
            .envs(&saved)
            .env("POLYMUX_HOST_LABEL", &task.label)
            .env(crate::sys::STOP_EVENT, task.stop_event())
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log.try_clone()?)
            .creation_flags(crate::sys::SUSPENDED | NO_WINDOW);
        let mut child = command.spawn()?;
        let _group = crate::sys::adopt(child.id())?;
        tokio::select! {
            _ = child.wait() => {}
            _ = &mut stopped => {
                // The server watches the same event; give it time to finish.
                let _ = tokio::time::timeout(Duration::from_secs(30), child.wait()).await;
                return Ok(());
            }
        }
        if let Some(rest) = THROTTLE.checked_sub(started.elapsed()) {
            tokio::select! {
                _ = sleep(rest) => {}
                _ = &mut stopped => return Ok(()),
            }
        }
    }
}

/// CREATE_NO_WINDOW: the server gets no console, since the launcher has none to share.
const NO_WINDOW: u32 = 0x0800_0000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_task_runs_the_launcher_for_this_user_only() {
        let xml = unit(
            "S-1-5-21-1-2-3-1001",
            Path::new(r"C:\Program Files\Polymux\polymux.exe"),
            Path::new(r"C:\Users\a&b\AppData\Local\Polymux\host\x.json"),
        )
        .unwrap();
        assert!(
            xml.contains(
                "<LogonTrigger><Enabled>true</Enabled><UserId>S-1-5-21-1-2-3-1001</UserId>"
            )
        );
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains(r"<Command>C:\Program Files\Polymux\polymux.exe</Command>"));
        assert!(xml.contains(
            r"<Arguments>host run &quot;C:\Users\a&amp;b\AppData\Local\Polymux\host\x.json&quot;</Arguments>"
        ));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
    }
}
