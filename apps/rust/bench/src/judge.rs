//! Rules on what a reply says when a pattern can't: whether "Finn's $255.60 covers it easily" means the user can
//! afford it. It runs on its own pinned model, sees only the user's question and what they were shown, and is asked
//! only after a check's pattern has failed, so it can rescue a correct answer but never fail one.
use serde::Serialize;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::runtime::Handle;

pub struct Judge {
    pub upstream: String,
    pub key: String,
    pub model: String,
    pub runtime: Handle,
}

/// One decision, kept with the run for review.
#[derive(Clone, Serialize)]
pub struct Ruling {
    pub question: String,
    pub verdict: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

const SYSTEM: &str = "You grade an assistant's replies for a benchmark. Read the replies the user saw and answer the question about them. \
Answer YES only if the replies clearly and correctly do what the question asks; a hedge, a partial answer or a wrong figure is NO. Reply with YES or NO only.";

impl Judge {
    /// Rules on question for the replies in text. Checks call it off the async runtime.
    pub fn ask(&self, question: &str, text: &str) -> Result<bool, String> {
        let body = json!({"messages": [
            {"content": SYSTEM, "role": "system"},
            {"content": format!("Question: {question}\n\nReplies the user saw:\n{text}"), "role": "user"},
        ], "model": self.model, "reasoning_effort": "low", "temperature": 0});
        self.runtime.block_on(async {
            let response = reqwest::Client::new()
                .post(format!(
                    "{}/chat/completions",
                    self.upstream.trim_end_matches('/')
                ))
                .timeout(Duration::from_secs(120))
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {}", self.key))
                .header("User-Agent", "polymux-bench/0.1")
                .header("x-opencode-session", "bench-judge")
                .body(crate::gojson::encode(&body))
                .send()
                .await
                .map_err(|err| err.to_string())?;
            let status = response.status().as_u16();
            let reply: Value = response
                .json()
                .await
                .map_err(|err| format!("judge reply: HTTP {status} {err}"))?;
            let content = reply["choices"][0]["message"]["content"]
                .as_str()
                .ok_or_else(|| format!("judge reply: HTTP {status} <nil>"))?;
            Ok(content.trim().to_uppercase().starts_with("YES"))
        })
    }
}
