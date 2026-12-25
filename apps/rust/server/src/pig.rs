use crate::sys::DirBuilderExt;
use base64::{Engine, engine::general_purpose::STANDARD};
use polymux_store::Store;
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use std::{
    collections::HashSet,
    fs::{self, DirBuilder, OpenOptions},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const MAX_HISTORY: usize = 256 << 10;
const MAX_PNG: usize = 128 << 10;
const MAX_CALLS: usize = 16;
const UNSUPPORTED: &str = "unsupported PiG transcript; expected settled, linear direct history";

#[derive(Serialize)]
enum Message {
    User(Vec<UserPart>),
    StoppedUser(Vec<String>),
    Assistant { model: String, parts: Vec<String> },
    Calls { model: String, calls: Vec<ToolCall> },
    Results(Vec<ToolResult>),
}

#[derive(Serialize)]
struct ToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Serialize)]
struct ToolResult {
    id: String,
    name: String,
    text: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum UserPart {
    Text(String),
    Image { png: String },
}

enum Next {
    User,
    Assistant { user: Option<i64> },
    Results(Vec<PendingResult>),
}

struct PendingResult {
    id: String,
    name: String,
    text: Option<String>,
}

pub(crate) struct Staged {
    source: String,
    path: PathBuf,
    destination: String,
    committed: bool,
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Staged {
    /// The number Go gave the conversation this was staged from, and the session the Rust server will keep it as.
    pub(crate) fn origin(&self) -> Option<(u64, String)> {
        let id = self.source.strip_prefix("durable:")?.parse().ok()?;
        let session = self.path.file_stem()?.to_str()?.to_owned();
        Some((id, session))
    }

    pub(crate) async fn open(
        worker: &Path,
        sessions: &Path,
        source: String,
        agent: &str,
        image_input: bool,
    ) -> Result<Self> {
        let id = source.strip_prefix("durable:").ok_or(UNSUPPORTED)?;
        let conversation = id.parse::<i64>()?;
        if conversation <= 0 || conversation.to_string() != id {
            return Err(UNSUPPORTED.into());
        }
        let data = sessions.parent().ok_or("missing PiG data directory")?;
        let payload = serde_json::to_vec(&history(
            &data.join("durable.db"),
            conversation,
            image_input,
        )?)?;
        if payload.len() > 512 << 10 {
            return Err("PiG transcript exceeds import budget".into());
        }
        match DirBuilder::new().mode(0o700).create(sessions) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
        if crate::sys::canonicalize(&sessions)? != sessions {
            return Err("PiG import refuses a linked transcript directory".into());
        }
        // A previous process may have created octet/ without syncing its parent.
        crate::sys::sync_dir(data)?;
        let mut nonce = [0; 16];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| "PiG import randomness unavailable")?;
        let nonce: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
        let name = format!("pig-{nonce}.jsonl");
        let path = sessions.join(&name);
        let destination = format!(
            "octet:{}",
            path.to_str().ok_or("non-UTF-8 transcript path")?
        );
        let staged = Self {
            source,
            path,
            destination,
            committed: false,
        };
        let mut child = Command::new(worker)
            .current_dir(sessions)
            .arg("--import-pig")
            .arg(name)
            .arg(&staged.source)
            .arg(agent)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        timeout(Duration::from_secs(20), async {
            let mut input = child.stdin.take().ok_or("missing PiG import input")?;
            input.write_all(&payload).await?;
            drop(input);
            if !child.wait().await?.success() {
                return Err("Octet worker could not import PiG history".into());
            }
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        })
        .await??;
        let file = crate::sys::open(
            OpenOptions::new().read(true),
            &staged.path,
            crate::sys::O_NOFOLLOW | crate::sys::O_NONBLOCK,
        )?;
        if !file.metadata()?.is_file() {
            return Err("Octet import did not create a regular file".into());
        }
        file.sync_all()?;
        crate::sys::sync_dir(sessions)?;
        Ok(staged)
    }

    pub(crate) fn commit(&mut self, store: &Store, agent: &str) -> rusqlite::Result<()> {
        // Preserve the staged file if the SQLite write outcome is uncertain.
        self.committed = true;
        store.migrate_pig_session(agent, &self.source, &self.destination)?;
        Ok(())
    }
}

fn history(file: &Path, id: i64, image_input: bool) -> Result<Vec<Message>> {
    let db = Connection::open_with_flags(
        file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    read_history(&db, id, image_input)
}

fn read_history(db: &Connection, id: i64, image_input: bool) -> Result<Vec<Message>> {
    let tx = db.unchecked_transaction()?;
    let valid: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM conversations WHERE id=?1 AND owner_conversation_id IS NULL
          AND owner_task_id IS NULL AND record=json_object('id',id))
         AND NOT EXISTS(SELECT 1 FROM tasks WHERE conversation_id=?1 AND status!='terminal')",
        [id],
        |row| row.get(0),
    )?;
    if !valid {
        return Err(UNSUPPORTED.into());
    }
    let mut stopped = stopped_inputs(&tx, id)?;
    let mut query = tx.prepare(
        "SELECT id, head, CASE WHEN length(CAST(record AS BLOB)) <= ?2 THEN record END
         FROM entries WHERE conversation_id=?1 ORDER BY id LIMIT 1025",
    )?;
    let mut rows = query.query((id, MAX_HISTORY as i64))?;
    let mut messages = Vec::new();
    let mut bytes = 0;
    let mut count = 0;
    let mut next = Next::User;
    let mut call_ids = std::collections::HashSet::new();
    let mut seen_image = false;
    while let Some(row) = rows.next()? {
        count += 1;
        let entry_id: i64 = row.get(0)?;
        let head: Option<i64> = row.get(1)?;
        let raw: Option<String> = row.get(2)?;
        let raw = raw.ok_or(UNSUPPORTED)?;
        bytes += raw.len();
        if head.is_some() || count > 1024 || bytes > MAX_HISTORY {
            return Err(UNSUPPORTED.into());
        }
        let entry: Value = serde_json::from_str(&raw)?;
        if !entry["edits"].is_null() || !entry["head"].is_null() {
            return Err(UNSUPPORTED.into());
        }
        let [message] = entry["model"].as_array().ok_or(UNSUPPORTED)?.as_slice() else {
            return Err(UNSUPPORTED.into());
        };
        // Historical policies are not allowed to override the Rust host's system prompt.
        if entry["kind"] == "pi.system" && message["role"] == "system" {
            continue;
        }
        let parts = message["content"]
            .as_array()
            .filter(|parts| !parts.is_empty())
            .ok_or(UNSUPPORTED)?;
        let (imported, following) = match (next, entry["kind"].as_str(), message["role"].as_str()) {
            (Next::User, Some("pi.user"), Some("user")) => (
                Some(Message::User(
                    parts
                        .iter()
                        .map(|part| user_part(part, image_input, &mut seen_image))
                        .collect::<Result<_>>()?,
                )),
                Next::Assistant {
                    user: Some(entry_id),
                },
            ),
            (Next::Assistant { user }, Some("pi.assistant"), Some("assistant"))
                if message["api"] == "openai-completions" =>
            {
                let model = nonempty(&message["model"])?;
                match message["stopReason"].as_str() {
                    Some("stop") => (
                        Some(Message::Assistant {
                            model,
                            parts: parts
                                .iter()
                                .map(replay_text)
                                .collect::<std::result::Result<_, _>>()?,
                        }),
                        Next::User,
                    ),
                    Some("toolUse") => {
                        let calls = tool_calls(&raw, parts, &mut call_ids)?;
                        let pending = calls
                            .iter()
                            .map(|call| PendingResult {
                                id: call.id.clone(),
                                name: call.name.clone(),
                                text: None,
                            })
                            .collect();
                        (
                            Some(Message::Calls { model, calls }),
                            Next::Results(pending),
                        )
                    }
                    Some("aborted")
                        if user.is_some_and(|id| stopped.remove(&id))
                            && parts.iter().all(|part| text_part(part).is_ok()) =>
                    {
                        let Some(Message::User(parts)) = messages.pop() else {
                            return Err(UNSUPPORTED.into());
                        };
                        let text = parts
                            .into_iter()
                            .map(|part| match part {
                                UserPart::Text(text) => Ok(text),
                                _ => Err(UNSUPPORTED),
                            })
                            .collect::<std::result::Result<_, _>>()?;
                        (Some(Message::StoppedUser(text)), Next::User)
                    }
                    _ => return Err(UNSUPPORTED.into()),
                }
            }
            (Next::Results(mut pending), Some("pi.tool-result"), Some("toolResult"))
                if message["isError"] == false =>
            {
                let [part] = parts.as_slice() else {
                    return Err(UNSUPPORTED.into());
                };
                let slot = pending
                    .iter_mut()
                    .find(|slot| {
                        message["toolCallId"] == slot.id
                            && message["toolName"] == slot.name
                            && slot.text.is_none()
                    })
                    .ok_or(UNSUPPORTED)?;
                slot.text = Some(replay_text(part)?);
                // PiG's OrderToolResults replays in call order, not completion order.
                if pending.iter().all(|slot| slot.text.is_some()) {
                    let results = pending
                        .into_iter()
                        .map(|slot| {
                            Ok(ToolResult {
                                id: slot.id,
                                name: slot.name,
                                text: slot.text.ok_or(UNSUPPORTED)?,
                            })
                        })
                        .collect::<Result<_>>()?;
                    (
                        Some(Message::Results(results)),
                        Next::Assistant { user: None },
                    )
                } else {
                    (None, Next::Results(pending))
                }
            }
            _ => return Err(UNSUPPORTED.into()),
        };
        messages.extend(imported);
        next = following;
    }
    if messages.is_empty() || !matches!(next, Next::User) || !stopped.is_empty() {
        return Err(UNSUPPORTED.into());
    }
    Ok(messages)
}

fn stopped_inputs(db: &Connection, conversation: i64) -> Result<HashSet<i64>> {
    let mut query = db.prepare(
        "SELECT CASE WHEN status='unanswered'
          AND json_extract(record,'$.status')='unanswered'
          AND json_extract(record,'$.type')='input'
          AND json_extract(record,'$.reason')='aborted'
          AND json_extract(record,'$.conversationId')=conversation_id
          AND json_extract(record,'$.id')=id
          AND json_type(record,'$.entry')='integer'
          AND json_extract(record,'$.answer') IS NULL
          THEN json_extract(record,'$.entry') END
         FROM submissions WHERE conversation_id=?1 AND status IS NOT 'done' LIMIT 1025",
    )?;
    let mut rows = query.query([conversation])?;
    let mut ids = HashSet::new();
    while let Some(row) = rows.next()? {
        let entry: Option<i64> = row.get(0)?;
        if ids.len() >= 1024 || !entry.is_some_and(|id| id > 0 && ids.insert(id)) {
            return Err(UNSUPPORTED.into());
        }
    }
    Ok(ids)
}

fn user_part(part: &Value, image_input: bool, seen_image: &mut bool) -> Result<UserPart> {
    if part["type"] != "image" {
        return Ok(UserPart::Text(text_part(part)?));
    }
    if !image_input {
        return Err("PiG image history requires imageInput for the configured model".into());
    }
    if *seen_image || part["mimeType"] != "image/png" {
        return Err(UNSUPPORTED.into());
    }
    let png = nonempty(&part["data"])?;
    if png.len() > MAX_PNG.div_ceil(3) * 4 {
        return Err(UNSUPPORTED.into());
    }
    let bytes = STANDARD.decode(&png).map_err(|_| UNSUPPORTED)?;
    if bytes.len() > MAX_PNG
        || !crate::media::dimensions(&bytes)
            .is_some_and(|(width, height)| width <= 4000 && height <= 4000)
    {
        return Err(UNSUPPORTED.into());
    }
    *seen_image = true;
    Ok(UserPart::Image { png })
}

fn tool_calls(
    record: &str,
    parts: &[Value],
    ids: &mut std::collections::HashSet<String>,
) -> Result<Vec<ToolCall>> {
    #[derive(Deserialize)]
    struct Entry<'a> {
        #[serde(borrow)]
        model: [Model<'a>; 1],
    }
    #[derive(Deserialize)]
    struct Model<'a> {
        #[serde(borrow)]
        content: Vec<Call<'a>>,
    }
    #[derive(Deserialize)]
    struct Call<'a> {
        #[serde(borrow)]
        arguments: &'a RawValue,
    }
    if parts.is_empty() || parts.len() > MAX_CALLS {
        return Err(UNSUPPORTED.into());
    }
    // PiG replays the raw arguments string, including JSON member order.
    let entry: Entry<'_> = serde_json::from_str(record)?;
    let raw = &entry.model[0].content;
    if raw.len() != parts.len() {
        return Err(UNSUPPORTED.into());
    }
    parts
        .iter()
        .zip(raw)
        .map(|(part, raw)| {
            let id = nonempty(&part["id"])?;
            let name = nonempty(&part["name"])?;
            if part["type"] != "toolCall"
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
                || !ids.insert(id.clone())
                || !part["arguments"].is_object()
                || !part["thoughtSignature"].is_null()
                || !part["namespace"].is_null()
                || !part["argumentsError"].is_null()
            {
                return Err(UNSUPPORTED.into());
            }
            Ok(ToolCall {
                id,
                name,
                arguments: raw.arguments.get().to_owned(),
            })
        })
        .collect()
}

fn nonempty(value: &Value) -> std::result::Result<String, &'static str> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or(UNSUPPORTED)
}

fn text_part(part: &Value) -> std::result::Result<String, &'static str> {
    if part["type"] != "text" {
        return Err(UNSUPPORTED);
    }
    nonempty(&part["text"])
}

fn replay_text(part: &Value) -> std::result::Result<String, &'static str> {
    let text = text_part(part)?;
    // PiG drops blank assistant parts and substitutes blank tool output using JS trim.
    if text.chars().all(|c| {
        matches!(c, '\t'..='\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
            | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
    }) {
        return Err(UNSUPPORTED);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_keeps_one_inline_png_between_text_parts() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&[31, 103, 197, 255, 244, 117, 11, 99])
                .unwrap();
        }
        let encoded = STANDARD.encode(&bytes);
        let image = serde_json::json!({"type":"image","mimeType":"image/png","data":encoded});
        let source = [
            serde_json::json!({"type":"text","text":"before"}),
            image.clone(),
            serde_json::json!({"type":"text","text":"after"}),
        ];
        let mut seen_image = false;
        let pieces = source
            .iter()
            .map(|part| user_part(part, true, &mut seen_image))
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert!(matches!(pieces.as_slice(),
            [UserPart::Text(before), UserPart::Image { png }, UserPart::Text(after)]
                if before == "before" && png == &encoded && after == "after"));
        assert!(user_part(&image, true, &mut seen_image).is_err());
        assert!(user_part(&image, false, &mut false).is_err());
        for (mime, data) in [
            ("image/jpeg", encoded),
            (
                "image/png",
                "https://example.invalid/history.png".to_owned(),
            ),
            ("image/png", STANDARD.encode(&bytes[..bytes.len() - 12])),
            ("image/png", STANDARD.encode(vec![0; MAX_PNG + 1])),
        ] {
            assert!(
                user_part(
                    &serde_json::json!({"type":"image","mimeType":mime,"data":data}),
                    true,
                    &mut false
                )
                .is_err()
            );
        }
    }

    fn text_fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            r#"
            CREATE TABLE conversations(id, owner_conversation_id, owner_task_id, record);
            CREATE TABLE tasks(conversation_id, status);
            CREATE TABLE submissions(id, conversation_id, status, record);
            CREATE TABLE entries(id, conversation_id, head, record);
            INSERT INTO conversations VALUES (2,NULL,NULL,'{"id":2}');
            INSERT INTO entries VALUES
            (8,2,NULL,'{"kind":"pi.user","model":[{"role":"user","content":[{"type":"text","text":"old question"}]}]}'),
            (12,2,NULL,'{"kind":"pi.assistant","model":[{"role":"assistant","api":"openai-completions","model":"test","stopReason":"stop","content":[{"type":"text","text":"old answer"}]}]}');
            "#,
            ).unwrap();
        db
    }

    #[test]
    fn import_refuses_non_linear_or_unsettled_history() {
        let messages = read_history(&text_fixture(), 2, false).unwrap();
        assert!(matches!(&messages[0], Message::User(parts)
            if matches!(parts.as_slice(), [UserPart::Text(text)] if text == "old question")));
        assert!(
            matches!(&messages[1], Message::Assistant { parts, .. } if parts == &["old answer"])
        );
        for statement in [
            "UPDATE conversations SET owner_conversation_id=1",
            "UPDATE entries SET head=8 WHERE id=12",
            "UPDATE entries SET record=json_set(record,'$.edits',json('[1]')) WHERE id=12",
            "UPDATE entries SET record=json_set(record,'$.kind','pi.compaction') WHERE id=12",
            "UPDATE entries SET record=json_set(record,'$.model[0].content[0].type','toolCall') WHERE id=12",
            "INSERT INTO submissions VALUES(1,2,'placed',NULL)",
            "INSERT INTO tasks VALUES(2,'running')",
            "DELETE FROM entries WHERE id=12",
        ] {
            let db = text_fixture();
            db.execute_batch(statement).unwrap();
            assert!(read_history(&db, 2, false).is_err(), "{statement}");
        }
    }

    #[test]
    fn import_keeps_only_the_input_of_a_settled_stop() {
        const ABORTED: &str = r#"
            UPDATE entries SET record=json_set(record,'$.model[0].stopReason','aborted') WHERE id=12;
            INSERT INTO submissions VALUES
              (1,2,'unanswered','{"id":1,"conversationId":2,"status":"unanswered","type":"input","reason":"aborted","entry":8}');
        "#;
        let db = text_fixture();
        db.execute_batch(ABORTED).unwrap();
        let messages = read_history(&db, 2, false).unwrap();
        assert!(
            matches!(messages.as_slice(), [Message::StoppedUser(parts)] if parts == &["old question"])
        );
        db.execute_batch(
            r#"
            INSERT INTO entries VALUES
            (13,2,NULL,'{"kind":"pi.user","model":[{"role":"user","content":[{"type":"text","text":"new question"}]}]}'),
            (14,2,NULL,'{"kind":"pi.assistant","model":[{"role":"assistant","api":"openai-completions","model":"test","stopReason":"stop","content":[{"type":"text","text":"new answer"}]}]}');
            "#,
        )
        .unwrap();
        let messages = read_history(&db, 2, false).unwrap();
        assert!(matches!(
            messages.as_slice(),
            [
                Message::StoppedUser(_),
                Message::User(_),
                Message::Assistant { .. }
            ]
        ));

        for statement in [
            "DELETE FROM submissions",
            "INSERT INTO submissions SELECT 2, conversation_id, status, json_set(record,'$.id',2) FROM submissions",
            "UPDATE submissions SET record=json_set(record,'$.entry',12)",
            "UPDATE submissions SET record=json_set(record,'$.reason','failed')",
            "UPDATE entries SET record=json_set(record,'$.model[0].stopReason','stop') WHERE id=12",
            "UPDATE entries SET record=json_set(record,'$.model[0].content[0].type','toolCall') WHERE id=12",
        ] {
            let db = text_fixture();
            db.execute_batch(ABORTED).unwrap();
            db.execute_batch(statement).unwrap();
            assert!(read_history(&db, 2, false).is_err(), "{statement}");
        }
        let db = text_fixture();
        db.execute_batch(ABORTED).unwrap();
        db.execute_batch(
            "INSERT INTO entries SELECT 13, conversation_id, head,
               json_set(record,'$.model[0].stopReason','stop') FROM entries WHERE id=12;
             UPDATE submissions SET status='done', record=json_set(record,'$.status','done','$.answer',13);",
        )
        .unwrap();
        assert!(read_history(&db, 2, false).is_err());
        let db = tool_fixture();
        db.execute_batch(ABORTED).unwrap();
        assert!(read_history(&db, 2, false).is_err());
    }

    fn tool_fixture() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
                r#"
                CREATE TABLE conversations(id, owner_conversation_id, owner_task_id, record);
                CREATE TABLE tasks(conversation_id, status);
                CREATE TABLE submissions(id, conversation_id, status, record);
                CREATE TABLE entries(id, conversation_id, head, record);
                INSERT INTO conversations VALUES (2,NULL,NULL,'{"id":2}');
                INSERT INTO entries VALUES
                (8,2,NULL,'{"kind":"pi.user","model":[{"role":"user","content":[{"type":"text","text":"old question"}]}]}'),
                (9,2,NULL,'{"kind":"pi.assistant","model":[{"role":"assistant","api":"openai-completions","model":"test","stopReason":"toolUse","content":[{"type":"toolCall","id":"call-A","name":"lookup","arguments":{"z":1,"a":2}},{"type":"toolCall","id":"call-B","name":"lookup","arguments":{"z":3,"a":4}}]}]}'),
                (10,2,NULL,'{"kind":"pi.tool-result","model":[{"role":"toolResult","toolCallId":"call-B","toolName":"lookup","isError":false,"content":[{"type":"text","text":"second result"}]}]}'),
                (11,2,NULL,'{"kind":"pi.tool-result","model":[{"role":"toolResult","toolCallId":"call-A","toolName":"lookup","isError":false,"content":[{"type":"text","text":"first result"}]}]}'),
                (12,2,NULL,'{"kind":"pi.assistant","model":[{"role":"assistant","api":"openai-completions","model":"test","stopReason":"stop","content":[{"type":"text","text":"old answer"}]}]}');
                "#,
        ).unwrap();
        db
    }

    #[test]
    fn import_requires_a_matched_tool_result_and_final_answer() {
        let messages = read_history(&tool_fixture(), 2, false).unwrap();
        let [
            _,
            Message::Calls { calls, .. },
            Message::Results(results),
            Message::Assistant { .. },
        ] = messages.as_slice()
        else {
            panic!("expected one batch and its two results before the answer");
        };
        assert_eq!(
            calls
                .iter()
                .map(|call| (call.id.as_str(), call.arguments.as_str()))
                .collect::<Vec<_>>(),
            [
                ("call-A", r#"{"z":1,"a":2}"#),
                ("call-B", r#"{"z":3,"a":4}"#)
            ]
        );
        assert_eq!(
            results
                .iter()
                .map(|result| (result.id.as_str(), result.text.as_str()))
                .collect::<Vec<_>>(),
            [("call-A", "first result"), ("call-B", "second result")]
        );
        for statement in [
            "DELETE FROM entries WHERE id=10",
            "DELETE FROM entries WHERE id=11",
            "DELETE FROM entries WHERE id=12",
            "UPDATE entries SET record=replace(record,'call-B','call-A') WHERE id=10",
            "UPDATE entries SET record=replace(record,'call-B','call-A') WHERE id=9",
            "UPDATE entries SET record=json_set(record,'$.model[0].toolCallId','different') WHERE id=10",
            "UPDATE entries SET record=json_set(record,'$.model[0].toolName','different') WHERE id=10",
            "UPDATE entries SET record=json_set(record,'$.model[0].isError',json('true')) WHERE id=10",
            "UPDATE entries SET record=json_set(record,'$.model[0].content[0].text',' ') WHERE id=10",
            "UPDATE entries SET record=json_set(record,'$.model[0].content[0].text',char(65279)) WHERE id=10",
            "UPDATE entries SET record=json_set(record,'$.model[0].content[0].text',' ') WHERE id=12",
            "UPDATE entries SET record=json_set(record,'$.model[0].content[0].type','image') WHERE id=10",
            "UPDATE entries SET record=replace(record,'call-A','invalid.id')",
            "INSERT INTO entries SELECT id+10, conversation_id, head, record FROM entries",
        ] {
            let db = tool_fixture();
            db.execute_batch(statement).unwrap();
            assert!(read_history(&db, 2, false).is_err(), "{statement}");
        }
    }

    #[test]
    fn import_keeps_successive_tool_batches_separate() {
        let fixture = || {
            let db = tool_fixture();
            db.execute_batch(
                "UPDATE entries SET id=20 WHERE id=12;
                 INSERT INTO entries
                 SELECT id+4, conversation_id, head,
                    replace(replace(replace(replace(record,'call-A','call-C'),'call-B','call-D'),
                        'first result','third result'),'second result','fourth result')
                 FROM entries WHERE id BETWEEN 9 AND 11;",
            )
            .unwrap();
            db
        };
        let messages = read_history(&fixture(), 2, false).unwrap();
        let [
            Message::User(_),
            Message::Calls { calls: first, .. },
            Message::Results(first_results),
            Message::Calls { calls: second, .. },
            Message::Results(second_results),
            Message::Assistant { .. },
        ] = messages.as_slice()
        else {
            panic!("expected two consecutive complete batches before the final answer");
        };
        for (calls, results, expected) in [
            (
                first,
                first_results,
                [("call-A", "first result"), ("call-B", "second result")],
            ),
            (
                second,
                second_results,
                [("call-C", "third result"), ("call-D", "fourth result")],
            ),
        ] {
            assert_eq!(calls.len(), expected.len());
            assert_eq!(results.len(), expected.len());
            for ((call, result), (id, text)) in calls.iter().zip(results).zip(expected) {
                assert_eq!(
                    (call.id.as_str(), result.id.as_str(), result.text.as_str()),
                    (id, id, text)
                );
            }
        }
        for statement in [
            "UPDATE entries SET id=16 WHERE id=11", // Second batch starts before the first settles.
            "DELETE FROM entries WHERE id=15",
            "DELETE FROM entries WHERE id=20",
            "UPDATE entries SET record=replace(record,'call-D','call-B') WHERE id=14",
            "UPDATE entries SET record=replace(record,'call-C','call-A') WHERE id=13",
        ] {
            let db = fixture();
            db.execute_batch(statement).unwrap();
            assert!(read_history(&db, 2, false).is_err(), "{statement}");
        }
    }
}
