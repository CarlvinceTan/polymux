//! Go's chat tools for a roster turn: `set_status`, `send_to_user`, `ask_user`
//! and `react_to_message`, with their pacing, style and group-budget rules.
use super::{Result, Run, Store, json, text_part};
use polymux_store::{ChoiceOption, Message, Part};
use serde::Deserialize;
use serde_json::value::RawValue;

pub(super) const STATUS: &str = "set_status";
pub(super) const SEND: &str = "send_to_user";
pub(super) const ASK: &str = "ask_user";
pub(super) const REACT: &str = "react_to_message";
const MAX_BUBBLE_WORDS: usize = 45;
const MAX_BUBBLES: usize = 2;
const OPENER_WINDOW: usize = 12;
const GROUP_OUTPUT_BUDGET: usize = 128 << 10;

/// Go's `turnState` bookkeeping these tools share.
#[derive(Default)]
pub(super) struct State {
    /// The group thread when this turn runs inside a group chat.
    pub(super) group: Option<String>,
    /// The message that started this turn, which `react_to_message` defaults to.
    pub(super) trigger: String,
    pub(super) intro: bool,
    /// Text the bot wrote beside its work, which the user saw stream.
    pub(super) kept: String,
    /// Whether the bot spoke through `send_to_user`.
    pub(super) messaged: bool,
    pub(super) posts: usize,
    pub(super) bubbles: usize,
    pub(super) spoke: bool,
    /// Bytes this group turn posted, which Go's `chainState` also counts.
    pub(super) spent: usize,
    pub(super) wall_bounced: bool,
    pub(super) parrot_bounced: bool,
    pub(super) style_bounced: bool,
    /// The message that started this turn, whose sequence bounds history.
    pub(super) trigger_seq: i64,
    /// Work items parked waiting on the user, which make the outcome waiting_input.
    pub(super) waits: std::collections::HashSet<String>,
}

impl State {
    pub(super) fn direct(intro: bool, trigger: &str) -> Self {
        Self {
            intro,
            trigger: trigger.to_owned(),
            ..Default::default()
        }
    }

    pub(super) fn group(thread: &str, trigger: &str) -> Self {
        Self {
            group: Some(thread.to_owned()),
            trigger: trigger.to_owned(),
            ..Default::default()
        }
    }

    pub(super) fn handles(&self, name: &str) -> bool {
        matches!(name, STATUS | SEND | ASK | REACT)
    }

    /// Go's `stream.endStep`: keep text written before a work tool, and note
    /// when that tool was `send_to_user`. `set_status` never ends a step.
    pub(super) fn end_step(&mut self, step: &mut String, tool: &str) {
        if tool == STATUS {
            return;
        }
        self.messaged |= tool == SEND;
        let text = step.trim();
        if !text.is_empty() && text != "NO_RESPONSE" && tool != SEND && tool != ASK {
            self.kept.push_str(text);
            self.kept.push_str("\n\n");
        }
        step.clear();
    }
}

/// Runs one chat tool call, answering the JSON its result carries or the
/// message Go's tool returns as its error.
pub(super) fn execute(
    store: &mut Store,
    run: &mut Run,
    state: &mut State,
    call_id: &str,
    name: &str,
    args: &RawValue,
) -> Result<String> {
    if state.intro && name != ASK {
        return Err("This stage cannot execute tools".into());
    }
    match name {
        STATUS => status(store, run, args),
        SEND => chat(store, run, state, call_id, args, false),
        ASK => chat(store, run, state, call_id, args, true),
        REACT => react(store, run, state, args),
        _ => Err("unsupported chat tool".into()),
    }
}

/// Go's `statusLine`: one trimmed line, no leading "is", capitalised, 60 runes.
pub(super) fn status_line(text: &str) -> String {
    let mut fields: Vec<&str> = text.split_whitespace().collect();
    if fields
        .first()
        .is_some_and(|first| first.eq_ignore_ascii_case("is"))
    {
        fields.remove(0);
    }
    let joined = fields.join(" ");
    let mut runes: Vec<char> = joined.chars().collect();
    if runes.len() > 60 {
        let head: String = runes[..59].iter().collect();
        runes = format!("{}…", head.trim()).chars().collect();
    }
    if runes.is_empty() {
        return String::new();
    }
    // Go's `unicode.ToUpper` maps one rune to one rune.
    let mut out = String::new();
    out.push(runes[0].to_uppercase().next().unwrap_or(runes[0]));
    out.extend(&runes[1..]);
    out
}

/// Go's `splitBeats`: each paragraph its own bubble, code blocks left whole.
pub(super) fn split_beats(parts: Vec<Part>) -> Vec<Part> {
    let mut beats = Vec::new();
    for part in parts {
        let Some(text) = part.text.as_deref() else {
            beats.push(part);
            continue;
        };
        if part.kind != "text" || text.contains("```") {
            beats.push(part);
            continue;
        }
        for beat in text.split("\n\n") {
            let beat = beat.trim();
            if !beat.is_empty() {
                beats.push(text_part(beat.to_owned()));
            }
        }
    }
    beats
}

fn status(store: &mut Store, run: &mut Run, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        status: String,
    }
    let input: Input = serde_json::from_str(args.get())?;
    let text = status_line(&input.status);
    if text.is_empty() {
        return Err("status is empty".into());
    }
    // Go's `stream.setStatus` ignores a repeat, so an unchanged line writes no event.
    if run.status_text.as_deref() != Some(text.as_str()) {
        run.status_text = Some(text.clone());
        run.summary.clone_from(&text);
        store.run_event(run, "run.update")?;
    }
    Ok(json!({ "status": text }).to_string())
}

fn chat(
    store: &mut Store,
    run: &mut Run,
    state: &mut State,
    call_id: &str,
    args: &RawValue,
    question: bool,
) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        text: String,
        question: String,
        options: Vec<ChoiceOption>,
        allow_text: Option<bool>,
    }
    let mut input: Input = serde_json::from_str(args.get())?;
    input.text = polymux_chatstyle::tidy(&input.text);
    let mut part = text_part(input.text.clone());
    let mut asked = String::new();
    if question {
        asked = polymux_chatstyle::tidy(input.question.trim());
        if asked.is_empty()
            || asked.len() > 4096
            || input.options.len() < 2
            || input.options.len() > 8
        {
            return Err("provide a question and two to eight choices".into());
        }
        let mut seen = std::collections::HashSet::new();
        for option in &input.options {
            if option.id.trim().is_empty()
                || option.id.starts_with('_')
                || option.id.len() > 64
                || option.label.trim().is_empty()
                || option.label.len() > 256
                || !seen.insert(option.id.clone())
            {
                return Err("provide unique option ids and nonempty labels".into());
            }
        }
        for option in &mut input.options {
            option.label = polymux_chatstyle::tidy(&option.label);
        }
        part = Part {
            kind: "choice".to_owned(),
            question: Some(asked.clone()),
            options: Some(input.options.clone()),
            allow_text: Some(input.allow_text.unwrap_or(true)),
            ..Default::default()
        };
    } else if input.text.trim().is_empty() || input.text.len() > 8192 {
        return Err("provide a short nonempty message".into());
    }
    let base = format!(
        "{name}:{run_id}:{call_id}",
        name = if question { ASK } else { SEND },
        run_id = run.id
    );
    let beats = split_beats(vec![part]);
    style(store, run, state, question, &base, &beats, &asked)?;
    if state.group.is_none() && !question {
        pace(store, run, state, &beats)?;
    }
    let mut ids = Vec::with_capacity(beats.len());
    let mut posted = 0;
    for (n, beat) in beats.iter().enumerate() {
        let id = if beats.len() > 1 {
            format!("{base}:{n}")
        } else {
            base.clone()
        };
        if state.group.is_some() {
            if let Some(old) = store.saved_message(&run.conversation_id, &id)? {
                let same = old.thread_id == run.conversation_id
                    && old.agent_id.as_deref().unwrap_or_default() == run.agent_id;
                if !same {
                    return Err("message id already used for different content".into());
                }
                ids.push(old.id);
                continue;
            }
            if budget(state, beat)? {
                return Err("group output budget exhausted".into());
            }
        }
        let message = Message {
            id: id.clone(),
            thread_id: run.conversation_id.clone(),
            role: "assistant".to_owned(),
            status: "done".to_owned(),
            parts: Some(vec![beat.clone()]),
            created_at: store.timestamp()?,
            agent_id: Some(run.agent_id.clone()),
            run_id: Some(run.id.clone()),
            // Go only threads a group message to the user's message; a direct
            // chat's bubbles stay unthreaded.
            reply_to_id: state.group.as_ref().and(run.source_message_id.clone()),
            ..Default::default()
        };
        let message = store.post_message(message)?;
        ids.push(message.id);
        posted += 1;
    }
    state.posts += posted;
    if !question {
        state.bubbles += posted;
    }
    state.spoke = true;
    Ok(if ids.len() == 1 {
        json!({ "message_id": ids[0], "posted": true }).to_string()
    } else {
        json!({ "message_ids": ids, "posted": true }).to_string()
    })
}

/// Go's `chainState.spend`: counts this group's output and reports when it is over.
fn budget(state: &mut State, beat: &Part) -> Result<bool> {
    let encoded = polymux_settings::to_json(beat).ok_or("could not encode group bubble")?;
    state.spent += encoded.len();
    Ok(state.spent > GROUP_OUTPUT_BUDGET)
}

fn react(store: &mut Store, run: &mut Run, state: &mut State, args: &RawValue) -> Result<String> {
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct Input {
        emoji: String,
        message_id: Option<String>,
        remove: bool,
    }
    let input: Option<Input> = serde_json::from_str(args.get())?;
    let input = input.unwrap_or_default();
    // Go defaults to the message that started the turn, not the reply's source.
    let id = input
        .message_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .or(Some(state.trigger.as_str()).filter(|id| !id.is_empty()))
        .ok_or("reaction is unavailable")?;
    if id.len() > 128 {
        return Err("reaction is unavailable".into());
    }
    let message = store
        .react(
            &run.conversation_id,
            id,
            &run.agent_id,
            &input.emoji,
            input.remove,
        )?
        .ok_or("reaction is unavailable")?;
    // Go's reactionTool counts the reaction as a post, so a reaction on its
    // own is a silent turn rather than an empty reply.
    state.posts += 1;
    #[derive(serde::Serialize)]
    struct ReactionResult {
        message_id: String,
        reactions: Option<Vec<polymux_store::Reaction>>,
    }
    polymux_settings::to_json(&ReactionResult {
        message_id: message.id,
        reactions: message.reactions,
    })
    .ok_or_else(|| "could not encode reaction result".into())
}

/// Go's `chatTool.style`: bounces text that reads like an assistant, once per turn.
fn style(
    store: &Store,
    run: &Run,
    state: &mut State,
    question: bool,
    base: &str,
    beats: &[Part],
    asked: &str,
) -> Result<()> {
    if state.style_bounced {
        return Ok(());
    }
    if state.group.is_some() {
        let id = if beats.len() > 1 {
            format!("{base}:0")
        } else {
            base.to_owned()
        };
        if store.saved_message(&run.conversation_id, &id)?.is_some() {
            return Ok(());
        }
    }
    let mut texts = Vec::new();
    if question {
        texts.push(asked.to_owned());
    }
    for beat in beats {
        if let Some(text) = &beat.text {
            texts.push(text.clone());
        }
    }
    for text in texts {
        if let Some((label, fix)) = polymux_chatstyle::tell(&text) {
            state.style_bounced = true;
            return Err(format!(
                "that has {label}, which reads like an assistant rather than a person texting: {fix}, then send it again"
            )
            .into());
        }
    }
    Ok(())
}

/// Go's `chatTool.pace`: bounces a wall of text, a third bubble, or a parroted opener.
fn pace(store: &Store, run: &Run, state: &mut State, beats: &[Part]) -> Result<()> {
    if !state.wall_bounced {
        for beat in beats {
            let Some(text) = &beat.text else { continue };
            if text.contains("```") {
                continue;
            }
            let words = text.split_whitespace().count();
            if words > MAX_BUBBLE_WORDS {
                state.wall_bounced = true;
                return Err(format!(
                    "a {words}-word bubble is a wall of text for chat. Say less, or put a blank line between separate ideas"
                )
                .into());
            }
        }
    }
    if state.bubbles + beats.len() > MAX_BUBBLES {
        return Err("at most two bubbles per reply: keep a result and its caveat together, and give a second bubble only to a genuinely separate idea".into());
    }
    if state.parrot_bounced {
        return Ok(());
    }
    let text = beats
        .iter()
        .find_map(|beat| beat.text.as_deref())
        .unwrap_or_default();
    let opener = opener(text);
    if opener.is_empty() {
        return Ok(());
    }
    let previous = openers(store, run)?;
    let streak = previous.iter().rev().take_while(|p| **p == opener).count();
    let count = previous.iter().filter(|p| **p == opener).count();
    if streak >= 2 || count >= OPENER_WINDOW / 3 {
        state.parrot_bounced = true;
        return Err(format!(
            "your recent messages keep opening with {opener:?}; vary the opener, or react instead if it's just an ack"
        )
        .into());
    }
    Ok(())
}

/// Go's `opener`: a message's first three words, lowercased and stripped.
fn opener(text: &str) -> String {
    if text.contains("```") {
        return String::new();
    }
    let words: Vec<String> = text
        .to_lowercase()
        .split_whitespace()
        .take(3)
        .map(|word| {
            word.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
                .to_owned()
        })
        .filter(|word| !word.is_empty())
        .collect();
    words.join(" ")
}

/// Go's `chatTool.openers`: this bot's recent message openers, oldest first.
fn openers(store: &Store, run: &Run) -> Result<Vec<String>> {
    let messages = store.messages(&run.conversation_id, 0, 4 * OPENER_WINDOW as i64)?;
    let mut out = Vec::new();
    for message in messages {
        if message.role != "assistant"
            || message.agent_id.as_deref().unwrap_or_default() != run.agent_id
        {
            continue;
        }
        let opener = opener(&Store::message_text(&message));
        if !opener.is_empty() {
            out.push(opener);
            if out.len() == OPENER_WINDOW {
                break;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_line_matches_go() {
        assert_eq!(status_line("is reading logs"), "Reading logs");
        assert_eq!(status_line("  "), "");
        assert_eq!(status_line("   "), "");
        let long = "a".repeat(80);
        let line = status_line(&long);
        assert!(line.chars().count() <= 60 && line.ends_with('…'));
        assert_eq!(
            status_line("searching for launch dates"),
            "Searching for launch dates"
        );
    }

    #[test]
    fn openers_take_three_words() {
        assert_eq!(opener("Two plums, ripe!"), "two plums ripe");
        assert_eq!(opener("```\ncode\n```"), "");
        assert_eq!(opener("  ...  "), "");
    }

    #[test]
    fn split_beats_leaves_code_whole() {
        let beats = split_beats(vec![text_part("One.\n\nTwo.".to_owned())]);
        assert_eq!(beats.len(), 2);
        let code = split_beats(vec![text_part("a\n\n```x\n\n```".to_owned())]);
        assert_eq!(code.len(), 1);
    }
}
