//! Differential-test driver for the Go-vs-Rust ls ordering check (`golang:apps/server/evals`). Names come on
//! stdin as one hex-encoded UTF-8 string per line and answers go to stdout one per line:
//!
//! - `key`: the collation key of the name as given, in hex;
//! - `lower`: the lowercased name, hex-encoded;
//! - `lower-key`: the collation key of the lowercased name;
//! - `sort`: the names split into groups of 2,000 (one directory each), each sorted as ls sorts it,
//!   printed as the global index of every name in its sorted place;
//! - `starters`: the code points that can start a contraction (stdin is ignored).

use std::io::{BufRead, Write};

fn unhex(line: &str) -> String {
    let bytes: Vec<u8> = (0..line.len() / 2)
        .map(|i| u8::from_str_radix(&line[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    String::from_utf8(bytes).unwrap()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    if mode == "starters" {
        for r in polymux_collate::contraction_starters() {
            writeln!(out, "{r:X}").unwrap();
        }
        return;
    }
    let names: Vec<String> = std::io::stdin()
        .lock()
        .lines()
        .map(|line| unhex(&line.unwrap()))
        .collect();
    match mode.as_str() {
        "key" => {
            for name in &names {
                writeln!(out, "{}", hex(&polymux_collate::collation_key(name))).unwrap();
            }
        }
        "lower" => {
            for name in &names {
                writeln!(out, "{}", hex(polymux_collate::js_lower(name).as_bytes())).unwrap();
            }
        }
        "lower-key" => {
            for name in &names {
                let key = polymux_collate::collation_key(&polymux_collate::js_lower(name));
                writeln!(out, "{}", hex(&key)).unwrap();
            }
        }
        "sort" => {
            for (g, group) in names.chunks(2000).enumerate() {
                // Sort the names tagged by position so equal names keep their order.
                let mut sorted = group.to_vec();
                polymux_collate::sort_like_locale_compare(&mut sorted);
                let mut taken = vec![false; group.len()];
                for name in &sorted {
                    let i = (0..group.len())
                        .find(|&i| !taken[i] && &group[i] == name)
                        .unwrap();
                    taken[i] = true;
                    writeln!(out, "{}", g * 2000 + i).unwrap();
                }
            }
        }
        _ => panic!("mode: key | lower | lower-key | sort | starters"),
    }
}
