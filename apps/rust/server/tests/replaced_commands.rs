//! `move-worker` and `handback-fixture` are Go-only helpers. The Rust server moves in-process
//! (see `serve/mover.rs`), so these commands must say so rather than look like a typo.

use std::process::Command;

#[test]
fn go_only_helpers_explain_themselves() {
    for name in ["move-worker", "handback-fixture"] {
        let out = Command::new(env!("CARGO_BIN_EXE_polymux-server-fixture"))
            .arg(name)
            .output()
            .expect("run the binary");
        assert!(!out.status.success(), "{name} must fail");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("runs inside the server process"),
            "{name}: {err}"
        );
        assert!(!err.contains("unknown command"), "{name}: {err}");
    }
}
