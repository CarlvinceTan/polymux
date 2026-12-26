//! Parity against the Go store: `tests/cases.json` holds settings documents and
//! step scripts, `tests/go-golden.json` the recorded behaviour of
//! `golang:apps/server/internal/settings` for each one. Regenerate the golden from a
//! `golang` worktree with `POLYMUX_SETTINGS_GOLDEN=1 go test -run TestGoGoldenForRust ./apps/server/internal/settings`.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use polymux_settings::{
    to_json, to_json_bytes, Capability, Error, GoMap, Provider, SettingsPatch, Store,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

/// Marks a golden value identical to the previous record's.
const SAME: &str = "=";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    file: Option<String>,
    /// The file's exact bytes, for documents that are not valid UTF-8.
    file_b64: Option<String>,
    steps: Vec<Step>,
}

/// Each step keeps its own JSON text, so a capability choice preserves the key
/// order its document used, exactly as Go's `json.RawMessage` does.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Step {
    update: Option<Box<RawValue>>,
    set_providers: Option<Box<RawValue>>,
    set_capabilities: Option<Box<RawValue>>,
    get_providers: Option<bool>,
    get_capabilities: Option<bool>,
    reopen: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
struct Record {
    err: String,
    snapshot: String,
    bytes: Option<Vec<u8>>,
    mode: u32,
    result: Vec<u8>,
}

impl Record {
    fn field(&self, name: &str) -> Option<Vec<u8>> {
        match name {
            "snapshot" => Some(self.snapshot.clone().into_bytes()),
            "result" => Some(self.result.clone()),
            _ => self.bytes.clone(),
        }
    }
}

fn decode<T: serde::de::DeserializeOwned>(raw: &RawValue) -> T {
    serde_json::from_str(raw.get()).expect("corpus step")
}

struct Runner {
    dir: PathBuf,
    store: Option<Store>,
    records: Vec<Record>,
}

impl Runner {
    fn path(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    fn record(&mut self, err: Option<Error>, result: Vec<u8>) {
        let path = self.path();
        let (bytes, mode) = match fs::metadata(&path) {
            Ok(info) => {
                let mode = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        info.permissions().mode() & 0o777
                    }
                    #[cfg(not(unix))]
                    {
                        0
                    }
                };
                (fs::read(&path).ok(), mode)
            }
            Err(_) => (None, 0),
        };
        let snapshot = match &self.store {
            Some(store) => to_json(&store.snapshot()).unwrap_or_default(),
            None => String::new(),
        };
        self.records.push(Record {
            err: match err {
                None => String::new(),
                Some(Error::Invalid) => "invalid".into(),
                Some(Error::Load) => "load".into(),
                Some(Error::Io) => "io".into(),
            },
            snapshot,
            bytes,
            mode,
            result,
        });
    }

    fn open(&mut self) -> Option<Error> {
        match Store::open(&self.path()) {
            Ok(store) => {
                self.store = Some(store);
                None
            }
            Err(e) => {
                self.store = None;
                Some(e)
            }
        }
    }

    fn run(case: &Case, index: usize) -> Vec<Record> {
        let dir = std::env::temp_dir().join(format!("polymux-settings-parity-{index}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        if let Some(text) = &case.file {
            fs::write(dir.join("settings.json"), text).expect("write corpus file");
        }
        if let Some(encoded) = &case.file_b64 {
            let bytes = STANDARD.decode(encoded).expect("corpus bytes");
            fs::write(dir.join("settings.json"), bytes).expect("write corpus file");
        }
        let mut runner = Runner {
            dir,
            store: None,
            records: Vec::new(),
        };
        let err = runner.open();
        runner.record(err, Vec::new());
        for step in &case.steps {
            if runner.store.is_none() {
                break;
            }
            let store = runner.store.as_ref().unwrap();
            if let Some(patch) = step.update.as_deref() {
                let patch: SettingsPatch = decode(patch);
                let (err, result) = match store.update(&patch) {
                    Ok(settings) => (None, to_json(&settings).unwrap_or_default()),
                    Err(e) => (Some(e), String::new()),
                };
                runner.record(err, result.into_bytes());
            } else if let Some(providers) = step.set_providers.as_deref() {
                let providers: Vec<Provider> = decode(providers);
                let err = store.set_providers(&providers).err();
                runner.record(err, Vec::new());
            } else if let Some(capabilities) = step.set_capabilities.as_deref() {
                let capabilities: GoMap<String, Capability> = decode(capabilities);
                let err = store.set_capabilities(&capabilities).err();
                runner.record(err, Vec::new());
            } else if step.get_providers.is_some() {
                let result = to_json(&store.providers()).unwrap_or_default();
                runner.record(None, result.into_bytes());
            } else if step.get_capabilities.is_some() {
                // A choice may hold bytes that are not UTF-8; they are compared exactly.
                let result = to_json_bytes(&store.capabilities()).unwrap_or_default();
                runner.record(None, result);
            } else if step.reopen.is_some() {
                let err = runner.open();
                runner.record(err, Vec::new());
            } else {
                panic!("unknown step in {}", case.name);
            }
        }
        let _ = fs::remove_dir_all(&runner.dir);
        runner.records
    }
}

#[test]
fn matches_go_store() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let read = |name: &str| {
        fs::read_to_string(Path::new(dir).join("tests").join(name))
            .unwrap_or_else(|e| panic!("read {name}: {e}"))
    };
    let cases: Vec<Case> = serde_json::from_str(&read("cases.json")).unwrap();
    let golden: Value = serde_json::from_str(&read("go-golden.json")).unwrap();
    let order: Vec<String> = golden["order"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(order.len(), cases.len());
    let names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    assert_eq!(
        names.len(),
        names.iter().collect::<std::collections::HashSet<_>>().len(),
        "corpus case names must be unique"
    );
    let mut checked = 0;
    let mut failures: Vec<String> = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        assert_eq!(case.name, order[index], "corpus order changed");
        let want = golden["rows"][&case.name].as_array().unwrap().clone();
        let got = Runner::run(case, index);
        if got.len() != want.len() {
            failures.push(format!(
                "{}: {} records, Go has {}; first got {:?} first want {}",
                case.name,
                got.len(),
                want.len(),
                got.first().map(|r| (&r.err, r.snapshot.len())),
                want[0]["err"]
            ));
            continue;
        }
        let mut previous: Option<Record> = None;
        for (step, (got, want)) in got.iter().zip(want.iter()).enumerate() {
            let field = |name: &str| match &want[name] {
                Value::Null => None,
                Value::String(text) if text == SAME => {
                    previous.as_ref().and_then(|r| r.field(name))
                }
                // A file that is not valid UTF-8 is spelled out in base64.
                Value::String(text) if text.starts_with("b64:") => {
                    Some(STANDARD.decode(&text[4..]).expect("golden bytes"))
                }
                Value::String(text) => Some(text.clone().into_bytes()),
                other => panic!("{}: bad golden field {name}: {other}", case.name),
            };
            let expected = Record {
                err: want["err"].as_str().unwrap().to_owned(),
                snapshot: String::from_utf8(field("snapshot").unwrap_or_default()).unwrap(),
                bytes: field("bytes"),
                // Windows has no Unix modes; `record` reports 0 there.
                mode: if cfg!(unix) {
                    want["mode"].as_u64().unwrap() as u32
                } else {
                    0
                },
                result: field("result").unwrap_or_default(),
            };
            if &expected != got {
                let lossy = |bytes: &Option<Vec<u8>>| {
                    bytes
                        .as_ref()
                        .map(|b| String::from_utf8_lossy(b).into_owned())
                };
                failures.push(format!(
                    "{} step {step}: err {:?}/{:?} mode {}/{} result {}/{} snapshot same {}\n  want bytes {:?}\n  got  bytes {:?}",
                    case.name, expected.err, got.err, expected.mode, got.mode, expected.result.len(), got.result.len(),
                    expected.snapshot == got.snapshot, lossy(&expected.bytes), lossy(&got.bytes)));
                break;
            }
            checked += 1;
            previous = Some(expected);
        }
    }
    assert!(
        failures.is_empty(),
        "{} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert!(checked > cases.len(), "only {checked} records compared");
}
