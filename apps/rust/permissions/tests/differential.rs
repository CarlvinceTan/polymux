//! Compares the Rust shell classifier with the Go plugin's on generated command lines.
//!
//! Build the Go side with `tests/go_helper/build.sh OUT`, then run
//! `POLYMUX_PERMISSIONS_GO=OUT cargo test --test differential`. Without the variable the test skips.
//! Replay the extended comparison with `PBT_SEED=7 PBT_MAX_RUNS=20000` or the default
//! 3,000 cases with `PBT_SEED=20261220`.

use std::io::Write;
use std::process::{Command, Stdio};

use permissions::shell::commands;
use serde_json::{Value, json};
use tear_pbt::prelude::*;

const WORDS: &[&str] = &[
    "git",
    "rm",
    "x",
    "ls",
    "a b",
    r"gi\t",
    r#""git""#,
    "'git'",
    "r'm'",
    "$X",
    "${X}",
    "${X:-y}",
    "${X:-$(rm z)}",
    "${X//a/b}",
    "${#X}",
    "${!X}",
    "${X[1]}",
    "${X:1:2}",
    "${X@Q}",
    "${X^^}",
    "${!X*}",
    "${X:#a}",
    "$(rm x)",
    "`rm x`",
    r"\`rm\`",
    "$((1+2))",
    "$((a=1,b))",
    "$((1+))",
    "$[1+2]",
    "~",
    "*",
    "{g,}it",
    r"$'a\x41'",
    "$\"a\"",
    "a=1",
    "a+=1",
    "a[1]=2",
    "a=(1 2)",
    "a=([1]=x)",
    "/bin/rm",
    "#c",
    "<(ls)",
    ">(ls)",
    "\\\n",
    "é",
    "\"a b\"",
    "\"$X\"",
    r#""a\"b""#,
    "\"$(rm x)\"",
    "\"`rm x`\"",
    r"'a\'",
    "@(a|b)",
    "+(x)",
    "!(x)",
    "*(y)",
    "[[ -f x ]]",
    "[[ a == b && c =~ d+ ]]",
    "((i++))",
    "(( 1 ))",
    "let a=1",
    "function f { rm x; }",
    "f() { rm; }",
    "coproc rm x",
    "coproc foo { ls; }",
    "declare -a x=(1)",
    "export A=1",
    "local x",
    "time ls",
    "! ls",
    "{ ls; }",
    "( ls )",
    "case x in a) rm;; b|c) ls;& *) x;;& esac",
    "if true; then rm x; elif false; then ls; else cat; fi",
    "while true; do rm; done",
    "until x; do y; done",
    "for ((i=0;i<3;i++)); do rm; done",
    "for i in a b; do ls; done",
    "select x in a b; do rm; done",
    "echo ${X/a/$(rm b)}",
    "git status",
    "git push origin main",
    "npm test",
    "cat /etc/passwd",
];

const OPS: &[&str] = &[
    ";", "&&", "||", "|", "&", "\n", "|&", ";;", "; ", "&& ", "\n\n",
];

const REDIRECTS: &[&str] = &[
    ">",
    "<",
    ">>",
    "<<<",
    "2>&1",
    ">&2",
    "&>",
    "<&0",
    "> /dev/null",
    "2>/dev/null",
    ">|",
    "<>",
    "<<EOF\nbody $(rm x)\nEOF\n",
    "<<'EOF'\nb $(x)\nEOF\n",
    "<<-EOF\n\tb\n\tEOF\n",
    "<<EOF",
    "<<\"E\"OF\nx\nEOF\n",
    "{fd}>f",
    "3<f",
];

const SPECIAL: &[&str] = &[
    "\"", "'", "`", "$", "(", ")", "{", "}", "[", "]", "<", ">", "|", "&", ";", "\\", "\n", " ",
    "#", "=", "!", "*", "?", "~", ":", ",", "/", "%", "^", "@", "+", "-", "\t", ".", "$(", "${",
    "$((", "<<", "<<-", "<<<", "))", "}", "]]", "[[", "\\\n", "<(", ">(", "'\\''", "\0", "\r\n",
];

#[derive(Clone, Debug)]
enum Piece {
    Word(usize),
    Op(usize),
    Redirect(usize),
}

#[derive(Clone, Debug)]
enum Edit {
    Insert(usize, usize),
    Delete(usize),
    Truncate(usize),
    Append(usize),
}

#[derive(Clone, Debug)]
struct Case {
    pieces: Vec<Piece>,
    tight: bool,
    edits: Vec<Edit>,
}

fn pieces() -> Gen<Piece> {
    gens::frequency([
        (62, gens::usize_range(0..=WORDS.len() - 1).map(Piece::Word)),
        (16, gens::usize_range(0..=OPS.len() - 1).map(Piece::Op)),
        (
            22,
            gens::usize_range(0..=REDIRECTS.len() - 1).map(Piece::Redirect),
        ),
    ])
}

fn edits() -> Gen<Edit> {
    let at = || gens::usize_range(0..=400);
    let mark = || gens::usize_range(0..=SPECIAL.len() - 1);
    gens::frequency([
        (
            40,
            gens::tuple((at(), mark())).map(|(a, m)| Edit::Insert(a, m)),
        ),
        (30, at().map(Edit::Delete)),
        (15, at().map(Edit::Truncate)),
        (15, mark().map(Edit::Append)),
    ])
}

fn cases() -> Gen<Case> {
    let plain = gens::vec(pieces(), 1..=8);
    // Half the cases are mutated with stray quoting and operators.
    let edits = gens::frequency([
        (1, gens::constant(Vec::new())),
        (1, gens::vec(edits(), 1..=4)),
    ]);
    gens::tuple((plain, gens::bool_with_prob(0.15), edits)).map(|(pieces, tight, edits)| Case {
        pieces,
        tight,
        edits,
    })
}

fn build(case: &Case) -> String {
    let parts: Vec<&str> = case
        .pieces
        .iter()
        .map(|piece| match piece {
            Piece::Word(i) => WORDS[*i],
            Piece::Op(i) => OPS[*i],
            Piece::Redirect(i) => REDIRECTS[*i],
        })
        .collect();
    let mut line = parts.join(if case.tight { "" } else { " " });
    for edit in &case.edits {
        let chars: Vec<char> = line.chars().collect();
        line = match edit {
            Edit::Insert(at, mark) => {
                let at = if chars.is_empty() {
                    0
                } else {
                    at % (chars.len() + 1)
                };
                let head: String = chars[..at].iter().collect();
                let tail: String = chars[at..].iter().collect();
                format!("{head}{}{tail}", SPECIAL[*mark])
            }
            Edit::Delete(at) if !chars.is_empty() => {
                let at = at % chars.len();
                chars
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != at)
                    .map(|(_, c)| c)
                    .collect()
            }
            Edit::Truncate(at) => chars[..at % (chars.len() + 1)].iter().collect(),
            Edit::Append(mark) => format!("{line}{}", SPECIAL[*mark]),
            Edit::Delete(_) => line,
        };
    }
    line
}

fn go_side(helper: &str, line: &str) -> Value {
    let mut child = Command::new(helper)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("the Go helper starts");
    let input = serde_json::to_vec(&json!([line])).unwrap();
    child.stdin.take().unwrap().write_all(&input).unwrap();
    let output = child.wait_with_output().unwrap();
    let mut answers: Vec<Value> =
        serde_json::from_slice(&output.stdout).expect("the Go helper answers");
    let answer = answers.remove(0);
    json!({
        "texts": answer["texts"].as_array().cloned().unwrap_or_default(),
        "aliases": answer["aliases"].as_array().cloned().unwrap_or_default(),
        "opaque": answer["opaque"],
    })
}

fn rust_side(line: &str) -> Value {
    let found = commands(line);
    json!({"texts": found.texts, "aliases": found.aliases, "opaque": found.opaque})
}

// Lines that split the first parser candidate (brush-parser) from mvdan, pinned as examples.
const PINNED: &[&str] = &[
    "git log $(rm x) | `ls` && FOO=1 true",
    "cat <<EOF\nhi $(rm y)\nEOF\nls",
    "for i in 1 2; do rm $i; done",
    "a=(1 $(x)) b",
    "echo ${a:-$(rm q)} $((1+$(w)))",
    "else >&2",
    "<(ls)",
    "x[1]=2 ~/f",
];

#[tear_pbt::test]
fn classification_matches_go() {
    let Ok(helper) = std::env::var("POLYMUX_PERMISSIONS_GO") else {
        eprintln!(
            "skipped: set POLYMUX_PERMISSIONS_GO to a helper built by tests/go_helper/build.sh"
        );
        return;
    };
    let compare = helper.clone();
    for line in PINNED {
        assert_eq!(rust_side(line), go_side(&helper, line), "pinned {line:?}");
    }
    property(cases(), move |cx, case| {
        let line = build(&case);
        cx.collect(if rust_side(&line)["opaque"] == json!(true) {
            "opaque"
        } else {
            "plain"
        });
        prop_assert_eq!(
            rust_side(&line),
            go_side(&compare, &line),
            "line {:?}",
            line
        );
    })
    .failure_dir("none")
    .runs(3000)
    .check();
}
