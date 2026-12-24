//! Runs the opencode server in a throwaway home, with its own shell and file tools denied so it works through the
//! same world tools as every other system.
use crate::{gojson, scenario::Message, system::Env, world::write_private};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::oneshot,
};

#[derive(Default)]
pub struct OpenCode {
    start: Option<Instant>,
    root: PathBuf,
    url: String,
    password: String,
    session: String,
    child: Option<Child>,
    first: HashMap<String, f64>,
    client: reqwest::Client,
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|file| file.is_file())
}

fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

/// Lets a harness reach only loopback and write only inside its run folder and the temp folder.
fn sandbox_profile(root: &Path) -> String {
    format!(
        "(version 1)(allow default)\n(deny network-outbound (remote ip \"*:*\"))\n(allow network-outbound (remote ip \"localhost:*\"))\n(deny file-write* (subpath \"/Users\"))\n(allow file-write* (subpath {:?}) (subpath {:?}))",
        root.to_string_lossy(),
        std::env::temp_dir().to_string_lossy()
    )
}

impl OpenCode {
    pub async fn start(&mut self, env: Env) -> Result<(), String> {
        let fault = |err: std::io::Error| err.to_string();
        self.start = Some(env.start);
        self.root = env.dir.join("opencode");
        let (home, work) = (self.root.join("home"), self.root.join("work"));
        for dir in [&home, &work] {
            fs::create_dir_all(dir).map_err(fault)?;
        }
        let deny: Vec<Value> = [
            "bash",
            "edit",
            "write",
            "patch",
            "read",
            "glob",
            "grep",
            "list",
            "webfetch",
            "websearch",
            "codesearch",
            "task",
            "skill",
        ]
        .iter()
        .map(|action| json!({"action": action, "effect": "deny", "resource": "*"}))
        .collect();
        let config = json!({
            "$schema": "https://opencode.ai/config.json",
            "autoupdate": false,
            "mcp": {"world": {"enabled": true, "type": "remote", "url": env.world.url()}},
            "model": format!("bench/{}", env.model),
            "permissions": deny,
            "provider": {"bench": {"models": {env.model.clone(): {"name": env.model}}, "name": "Bench", "npm": "@ai-sdk/openai-compatible",
                "options": {"apiKey": "bench", "baseURL": env.model_url}}},
            "share": "disabled",
        });
        write_private(&work.join("opencode.json"), &gojson::indent(&config)).map_err(fault)?;
        let port = free_port().map_err(fault)?;
        self.url = format!("http://127.0.0.1:{port}");
        let binary = which("opencode").ok_or("opencode isn't on the PATH")?;
        let mut command = Command::new("sandbox-exec");
        command
            .arg("-p")
            .arg(sandbox_profile(&self.root))
            .arg(binary)
            .args([
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .current_dir(&work)
            // Ana is in New York, so opencode's notion of today matches hers, as Polymux's does through its client report.
            .env("TZ", "America/New_York")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local").join("share"))
            .env("XDG_STATE_HOME", home.join(".local").join("state"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = command
            .spawn()
            .map_err(|err| format!("start opencode: {err}"))?;
        let (stdout, stderr) = (
            child.stdout.take().expect("piped stdout"),
            child.stderr.take().expect("piped stderr"),
        );
        self.child = Some(child);
        let (ready, started) = oneshot::channel();
        let log = self.root.join("serve.log");
        tokio::spawn(async move {
            let mut ready = Some(ready);
            let (mut out, mut err) = (
                BufReader::new(stdout).lines(),
                BufReader::new(stderr).lines(),
            );
            let mut kept = String::new();
            let (mut out_open, mut err_open) = (true, true);
            while out_open || err_open {
                let line = tokio::select! {
                    line = out.next_line(), if out_open => { out_open = matches!(line, Ok(Some(_))); line }
                    line = err.next_line(), if err_open => { err_open = matches!(line, Ok(Some(_))); line }
                };
                let Ok(Some(line)) = line else { continue };
                if let Some(password) = line.strip_prefix("server password ") {
                    // The password never reaches the log.
                    if let Some(ready) = ready.take() {
                        let _ = ready.send(password.trim().to_owned());
                    }
                    continue;
                }
                kept.push_str(&line);
                kept.push('\n');
                let _ = fs::write(&log, &kept);
            }
        });
        self.password = tokio::time::timeout(Duration::from_secs(60), started)
            .await
            .map_err(|_| "opencode did not start within a minute")?
            .map_err(|_| "opencode exited before it started")?;
        let mut last = String::new();
        for _ in 0..20 {
            match self
                .call(
                    "POST",
                    "/api/session",
                    Some(json!({"model": {"id": env.model, "providerID": "bench"}})),
                )
                .await
            {
                Ok(created)
                    if created["data"]["id"]
                        .as_str()
                        .is_some_and(|id| !id.is_empty()) =>
                {
                    self.session = created["data"]["id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    return Ok(());
                }
                Ok(_) => {}
                Err(err) => last = err,
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Err(format!("create opencode session: {last}"))
    }

    pub async fn send(&mut self, text: &str) -> Result<(), String> {
        // A question opencode asked through its own form is answered there.
        if let Some(form) = self.forms().await.first()
            && self.answer(form, text).await.is_ok()
        {
            return Ok(());
        }
        self.call(
            "POST",
            &format!("/api/session/{}/prompt", self.session),
            Some(json!({"delivery": "steer", "text": text})),
        )
        .await
        .map(drop)
    }

    async fn forms(&self) -> Vec<Value> {
        let listed = self
            .call("GET", &format!("/api/session/{}/form", self.session), None)
            .await
            .unwrap_or_default();
        listed["data"].as_array().cloned().unwrap_or_default()
    }

    /// Fills a form from a free-text reply: options by best word overlap, text fields with the reply itself.
    async fn answer(&self, form: &Value, text: &str) -> Result<(), String> {
        let low = text.to_lowercase();
        let words: Vec<&str> = low.split_whitespace().collect();
        let mut values = Map::new();
        for field in form["fields"].as_array().into_iter().flatten() {
            let value = match field["type"].as_str().unwrap_or_default() {
                "multiselect" => {
                    let (mut best, mut score) = ("", -1);
                    for option in field["options"].as_array().into_iter().flatten() {
                        let (label, value) = (
                            option["label"].as_str().unwrap_or_default(),
                            option["value"].as_str().unwrap_or_default(),
                        );
                        let named = format!("{label} {value}").to_lowercase();
                        let n = named
                            .split_whitespace()
                            .map(|w| {
                                words
                                    .iter()
                                    .filter(|x| {
                                        x.trim_matches(['.', ',', '!', '?'])
                                            == w.trim_matches(['.', ',', '!', '?', '(', ')'])
                                    })
                                    .count() as i64
                            })
                            .sum();
                        if n > score {
                            (best, score) = (value, n);
                        }
                    }
                    json!([best])
                }
                "boolean" => json!(true),
                "number" | "integer" => {
                    let n = words
                        .iter()
                        .find_map(|w| {
                            w.trim_matches(['.', ',', '!', '?', '$'])
                                .parse::<f64>()
                                .ok()
                        })
                        .unwrap_or(0.0);
                    serde_json::to_value(gojson::Float(n)).unwrap_or_default()
                }
                _ => json!(text),
            };
            values.insert(field["key"].as_str().unwrap_or_default().to_owned(), value);
        }
        self.call(
            "POST",
            &format!(
                "/api/session/{}/form/{}/reply",
                self.session,
                form["id"].as_str().unwrap_or_default()
            ),
            Some(json!({"answer": values})),
        )
        .await
        .map(drop)
    }

    pub async fn seen(&mut self) -> Result<Vec<Message>, String> {
        let listed = self
            .call(
                "GET",
                &format!("/api/session/{}/message", self.session),
                None,
            )
            .await?;
        let pending = self.forms().await;
        let now = self
            .start
            .map_or(0.0, |start| start.elapsed().as_secs_f64());
        let mut out = Vec::new();
        for m in listed["data"].as_array().into_iter().flatten() {
            // A message waiting on a form is as far as it goes until the user answers.
            if m["type"] != "assistant"
                || m["time"]["completed"].as_f64().unwrap_or(0.0) == 0.0 && pending.is_empty()
            {
                continue;
            }
            let texts: Vec<&str> = m["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| part["text"].as_str())
                .filter(|text| !text.trim().is_empty())
                .collect();
            if texts.is_empty() {
                continue;
            }
            let at = *self
                .first
                .entry(m["id"].as_str().unwrap_or_default().to_owned())
                .or_insert(now);
            out.push(Message {
                at,
                channel: "main".into(),
                text: texts.join("\n"),
                ..Message::default()
            });
        }
        for form in &pending {
            let mut lines = vec![form["title"].as_str().unwrap_or_default().to_owned()];
            for field in form["fields"].as_array().into_iter().flatten() {
                let mut line = field["title"].as_str().unwrap_or_default().to_owned();
                for option in field["options"].as_array().into_iter().flatten() {
                    line.push_str(&format!(
                        " [{}]",
                        option["label"].as_str().unwrap_or_default()
                    ));
                }
                lines.push(line);
            }
            let at = *self
                .first
                .entry(format!("form:{}", form["id"].as_str().unwrap_or_default()))
                .or_insert(now);
            out.push(Message {
                at,
                channel: "main".into(),
                text: lines.join("\n"),
                question: true,
                ..Message::default()
            });
        }
        Ok(out)
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
        let mut request = self
            .client
            .request(
                method.parse().expect("method"),
                format!("{}{path}", self.url),
            )
            .basic_auth("opencode", Some(&self.password))
            .header("Content-Type", "application/json")
            .timeout(Duration::from_secs(30));
        if let Some(body) = body {
            request = request.body(gojson::encode(&body));
        }
        let response = request.send().await.map_err(|err| err.to_string())?;
        let status = response.status().as_u16();
        let data = response.text().await.map_err(|err| err.to_string())?;
        if status >= 300 {
            return Err(format!("{method} {path}: HTTP {status}: {}", data.trim()));
        }
        serde_json::from_str(&data).map_err(|err| err.to_string())
    }

    pub async fn close(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // Keep the session's messages for diagnosis.
        if !self.session.is_empty()
            && let Ok(messages) = self
                .call(
                    "GET",
                    &format!("/api/session/{}/message", self.session),
                    None,
                )
                .await
        {
            let _ = write_private(&self.root.join("messages.json"), &messages.to_string());
        }
        if let Some(pid) = child.id() {
            // The server runs in its own process group, so its children stop with it.
            unsafe { libc::kill(-(pid as i32), libc::SIGTERM) };
            if tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .is_err()
            {
                unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
                let _ = child.wait().await;
            }
        }
    }
}
