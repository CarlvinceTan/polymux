use crate::service::{answer, card_text, mentions, pair_code};

#[test]
fn pairing_codes_and_approval_answers_are_read_loosely_but_exactly() {
    assert_eq!(pair_code("abcd 2345").as_deref(), Some("ABCD2345"));
    assert_eq!(pair_code("ABCD-2345").as_deref(), Some("ABCD2345"));
    assert_eq!(pair_code("ABCD2340"), None, "0 isn't in the alphabet");
    assert_eq!(pair_code("hello there"), None);
    assert_eq!(answer(" y-abc123 "), Some((true, "ABC123".into())));
    assert_eq!(answer("N-XYZ789"), Some((false, "XYZ789".into())));
    assert_eq!(answer("Y-ABC12"), None);
    assert_eq!(answer("yes"), None);
    assert_eq!(answer("Q-ABC123"), None);
}

#[test]
fn a_group_message_is_for_the_bot_only_when_it_names_it() {
    assert!(mentions("@alpha can you check", "Alpha"));
    assert!(mentions("Alpha, what's up", "Alpha"));
    assert!(!mentions("Alphabet soup", "Alpha"));
    assert!(!mentions("nothing here", "Alpha"));
    assert!(!mentions("@", ""));
}

#[test]
fn an_approval_card_offers_only_codes_that_can_be_answered_away_from_the_app() {
    let approval = serde_json::json!({
        "title": "Run this command?", "detail": "echo hi",
        "options": [
            {"id": "once", "label": "Allow once", "outcome": "allow_once", "code": "ABC123"},
            {"id": "deny", "label": "Deny", "outcome": "deny", "code": "XYZ789"}
        ],
        "inApp": ["Always allow"]
    });
    let (text, _) = card_text("Alpha", &approval);
    assert_eq!(
        text,
        "Alpha asks: Run this command?\necho hi\nReply Y-ABC123 to allow once or N-XYZ789 to deny.\nOnly in the app: Always allow."
    );
}
