use crate::fixtures::{self, Message, VERSIONS};
use crate::reader::{Caps, OpenError, Reader, normalise, unix_seconds};

struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Scratch {
    let dir = std::env::temp_dir().join(format!("polymux-imessage-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

const OWNER: &str = "+15550001111";
const GUEST: &str = "friend@example.com";
const CONTACT: &str = "+15559998888";
const SECRET: &str = "contact-secret";

fn everything(db: &rusqlite::Connection, version: &str) {
    let add = |message: Message<'_>| fixtures::insert(db, version, &message);
    add(Message { handle: OWNER, text: "hello from the owner", ..Default::default() });
    // A contact's messages, one-to-one and in a group with the owner.
    add(Message { handle: CONTACT, text: SECRET, ..Default::default() });
    add(Message { handle: CONTACT, text: SECRET, group: Some(("iMessage;+;chat1", &[OWNER, CONTACT])), ..Default::default() });
    // What this Mac sent to the owner and to a contact.
    add(Message { handle: OWNER, text: SECRET, from_me: true, ..Default::default() });
    add(Message { handle: CONTACT, text: SECRET, from_me: true, ..Default::default() });
    // The owner over SMS, and a reaction.
    add(Message { handle: OWNER, text: SECRET, service: "SMS", ..Default::default() });
    add(Message { handle: OWNER, text: SECRET, reaction: true, ..Default::default() });
    add(Message { handle: "Friend@Example.com", text: "guest says hi", ..Default::default() });
    add(Message {
        handle: GUEST,
        text: "Alpha, a question for the group",
        group: Some(("iMessage;+;chat2", &[OWNER, GUEST, CONTACT])),
        ..Default::default()
    });
    add(Message { handle: GUEST, text: "a group without the owner", group: Some(("iMessage;+;chat3", &[GUEST, CONTACT])), ..Default::default() });
    add(Message { handle: OWNER, text: "\u{fffc}", files: &[("~/Library/Messages/Attachments/ab/photo.jpg", "image/jpeg")], ..Default::default() });
}

#[test]
fn every_schema_generation_reads_only_allowed_handles() {
    for version in VERSIONS {
        let dir = scratch(&format!("read-{version}"));
        let path = dir.0.join("chat.db");
        let db = fixtures::create(&path, version);
        everything(&db, version);
        let reader = Reader::open(&path).unwrap();
        let modern = *version != "10.10";
        assert_eq!(
            reader.caps,
            Caps { attributed_body: modern, associated: modern, chat_style: modern, service: true, attachments: true },
            "{version}"
        );
        let top = reader.newest().unwrap();
        let rows = reader.read(0, top, &[OWNER.into(), GUEST.into()], &[OWNER.into()]).unwrap();
        let texts: Vec<_> = rows.iter().map(|row| row.text.as_str()).collect();
        let mut expected = vec!["hello from the owner", "guest says hi", "Alpha, a question for the group", "a group without the owner", ""];
        if !modern {
            // Before reactions had their own column, the one generated here reads as a message.
            expected.insert(1, SECRET);
        }
        assert_eq!(texts, expected, "{version}");
        for row in &rows {
            assert!([OWNER, GUEST].contains(&normalise(&row.handle).as_str()), "{version}: {}", row.handle);
            assert!(!format!("{row:?}").contains(CONTACT), "{version}: no contact's data in {row:?}");
        }
        let group = rows.iter().find(|row| row.text.starts_with("Alpha")).unwrap().chat.clone().unwrap();
        assert!(group.group && group.owner_present, "{version}");
        let lonely = rows.iter().find(|row| row.text.starts_with("a group without")).unwrap().chat.clone().unwrap();
        assert!(lonely.group && !lonely.owner_present, "{version}");
        let photo = &rows.last().unwrap().files[0];
        assert_eq!(photo.path, dir.0.join("Attachments/ab/photo.jpg"), "{version}");
        assert_eq!((photo.name.as_str(), photo.mime.as_str()), ("photo.jpg", "image/jpeg"));
        assert!(rows.iter().all(|row| row.sent == unix_seconds(if modern { 700_000_000_000_000_000 } else { 700_000_000 })));
    }
}

#[test]
fn a_message_to_or_from_a_contact_is_never_selected() {
    let dir = scratch("contact");
    let path = dir.0.join("chat.db");
    let db = fixtures::create(&path, "26");
    for n in 0..300 {
        let from_me = n % 3 == 0;
        let group: Option<(&str, &[&str])> = (n % 5 == 0).then_some(("iMessage;+;chat9", &[OWNER, CONTACT][..]));
        fixtures::insert(&db, "26", &Message { handle: CONTACT, text: SECRET, from_me, group, ..Default::default() });
    }
    fixtures::insert(&db, "26", &Message { handle: OWNER, text: SECRET, from_me: true, ..Default::default() });
    let reader = Reader::open(&path).unwrap();
    let top = reader.newest().unwrap();
    assert!(reader.read(0, top, &[OWNER.into(), GUEST.into()], &[OWNER.into()]).unwrap().is_empty());
    assert!(reader.read(0, top, &[], &[OWNER.into()]).unwrap().is_empty(), "no handles, no rows");
    // A page ends at its last row and the window's top bounds it.
    for n in 0..250 {
        fixtures::insert(&db, "26", &Message { handle: OWNER, text: &format!("m{n}"), ..Default::default() });
    }
    let top = reader.newest().unwrap();
    let first = reader.read(0, top, &[OWNER.into()], &[]).unwrap();
    assert_eq!(first.len() as i64, crate::reader::PAGE);
    let rest = reader.read(first.last().unwrap().rowid, top, &[OWNER.into()], &[]).unwrap();
    assert_eq!(rest.len(), 50);
    assert!(reader.read(0, 0, &[OWNER.into()], &[]).unwrap().is_empty());
}

#[test]
fn the_database_is_opened_read_only_in_place() {
    let dir = scratch("readonly");
    let path = dir.0.join("chat.db");
    let db = fixtures::create(&path, "15");
    fixtures::insert(&db, "15", &Message { handle: OWNER, text: "hi", ..Default::default() });
    let reader = Reader::open(&path).unwrap();
    assert_eq!(reader.newest().unwrap(), 1);
    let files: Vec<_> = std::fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert!(files.iter().all(|name| name.starts_with("chat.db")), "nothing copied: {files:?}");
    assert_eq!(Reader::open(&dir.0.join("missing.db")).err(), Some(OpenError::Missing));
    let empty = dir.0.join("empty.db");
    rusqlite::Connection::open(&empty).unwrap().execute_batch("CREATE TABLE t(x)").unwrap();
    assert!(matches!(Reader::open(&empty).err(), Some(OpenError::Unreadable(_))), "a database without Messages' tables");
}

#[test]
fn handles_and_dates_are_read_as_messages_writes_them() {
    assert_eq!(normalise(" +1 (555) 000-1111 "), "+15550001111");
    assert_eq!(normalise("Friend@Example.COM"), "friend@example.com");
    assert_eq!(unix_seconds(0), 978_307_200);
    assert_eq!(unix_seconds(700_000_000), 1_678_307_200);
    assert_eq!(unix_seconds(700_000_000_123_456_789), 1_678_307_200);
}
