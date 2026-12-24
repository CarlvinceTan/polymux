//! Parity against the Go package: `tests/go-golden.json` holds the output of
//! `golang:apps/server/internal/chatstyle` for every string in `tests/corpus.json`.

use serde_json::Value;

#[test]
fn matches_go_output() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let read = |name: &str| {
        std::fs::read_to_string(format!("{dir}/tests/{name}"))
            .unwrap_or_else(|e| panic!("read {name}: {e}"))
    };
    let corpus: Vec<String> = serde_json::from_str(&read("corpus.json")).unwrap();
    let golden: Vec<Value> = serde_json::from_str(&read("go-golden.json")).unwrap();
    assert_eq!(corpus.len(), golden.len());
    for (i, text) in corpus.iter().enumerate() {
        let (label, fix) = polymux_chatstyle::tell(text).unwrap_or(("", ""));
        let got = serde_json::json!({ "tidy": polymux_chatstyle::tidy(text), "label": label, "fix": fix });
        assert_eq!(got, golden[i], "case {i}: {text:?}");
    }
}
