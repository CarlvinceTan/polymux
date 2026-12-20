//! An entry's own fields: an address's street, a card's number. Protected ones are listed only by
//! name and come back only from `vault fields`.

use serde_json::{Value, json};
use std::process::Output;
use super::vault;

const PASSWORD: &str = "fields-test-password";
const CARD_NUMBER: &str = "4111111111111111";

fn json_of(output: Output) -> Value {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn entry<'a>(list: &'a Value, title: &str) -> &'a Value {
    list["entries"].as_array().unwrap().iter().find(|e| e["title"] == title).unwrap()
}

#[test]
fn own_fields_list_plainly_and_protected_ones_only_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let database = home.join("fields.kdbx");
    json_of(vault(home, &database, &["create", "--password", PASSWORD]));
    json_of(vault(home, &database, &["put", "Home", "--field", "street=1 Main St", "--field", "city=Springfield"]));
    let card_number = format!("number={CARD_NUMBER}");
    json_of(vault(home, &database, &["put", "Visa", "--field", "cardholder=A Person", "--secret-field", &card_number, "--secret-field", "cvc=123"]));

    let listed = vault(home, &database, &["list"]);
    assert!(!String::from_utf8_lossy(&listed.stdout).contains(CARD_NUMBER), "a protected value was listed");
    let list = json_of(listed);
    // By default only the names; the values come with --include-fields.
    assert_eq!(entry(&list, "Home")["fieldNames"], json!(["city", "street"]));
    assert!(entry(&list, "Home").get("fields").is_none());
    let list = json_of(vault(home, &database, &["list", "--include-fields"]));
    assert_eq!(entry(&list, "Home")["fields"], json!({"city": "Springfield", "street": "1 Main St"}));
    assert_eq!(entry(&list, "Visa")["fields"], json!({"cardholder": "A Person"}));
    assert_eq!(entry(&list, "Visa")["secretFields"], json!(["cvc", "number"]));

    let card = json_of(vault(home, &database, &["fields", "Visa"]));
    assert_eq!(card["fields"], json!({"cardholder": "A Person", "cvc": "123", "number": CARD_NUMBER}));

    json_of(vault(home, &database, &["put", "Home", "--field", "city="]));
    let address = json_of(vault(home, &database, &["fields", "Home"]));
    assert_eq!(address["fields"], json!({"street": "1 Main St"}));
}

#[test]
fn fields_the_vault_manages_cannot_be_set_as_own_fields() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let database = home.join("fields.kdbx");
    json_of(vault(home, &database, &["create", "--password", PASSWORD]));
    for pair in ["Password=x", "otp=x", "KPEX_PASSKEY_USERNAME=x", "no-equals-sign"] {
        let refused = vault(home, &database, &["put", "Home", "--field", pair]);
        assert!(!refused.status.success(), "{pair} was accepted");
    }
}

#[test]
fn notes_are_listed_only_as_present_and_read_back_by_request() {
    const NOTE: &str = "Recovery codes: abcde-12345 fghij-67890";
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let database = home.join("notes.kdbx");
    json_of(vault(home, &database, &["create", "--password", PASSWORD]));
    let put = vault(home, &database, &["put", "GitHub", "--password", "pw", "--notes", NOTE]);
    assert!(!String::from_utf8_lossy(&put.stdout).contains("abcde-12345"), "put reported the notes");
    json_of(put);

    let listed = vault(home, &database, &["list"]);
    assert!(!String::from_utf8_lossy(&listed.stdout).contains("abcde-12345"), "list printed the notes");
    let list = json_of(listed);
    assert_eq!(entry(&list, "GitHub")["hasNotes"], json!(true));
    assert!(entry(&list, "GitHub").get("notes").is_none());

    let notes = json_of(vault(home, &database, &["get", "GitHub", "--field", "notes"]));
    assert_eq!(notes["notes"], json!(NOTE));
}
