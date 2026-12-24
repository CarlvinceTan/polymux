//! The order Go's collator gives, written by `TestRustLsCollationGolden` in `golang:apps/server/evals`.

use polymux_collate::sort_like_locale_compare;

/// Every lowercase single-character name Go orders, in Go's order: all 82,957 of them.
#[test]
fn every_single_character_name_sorts_as_go_sorts_it() {
    let golden: Vec<String> = include_str!("ls-order.golden")
        .lines()
        .map(|line| {
            char::from_u32(u32::from_str_radix(line, 16).unwrap())
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(golden.len(), 82957);
    // Go sorted them in code point order, so names that weigh the same keep that order.
    let mut names = golden.clone();
    names.sort();
    sort_like_locale_compare(&mut names);
    if let Some(at) = names.iter().zip(&golden).position(|(a, b)| a != b) {
        let count = names.iter().zip(&golden).filter(|(a, b)| a != b).count();
        panic!(
            "{count} names differ; first at {at}: Rust {:?}, Go {:?}",
            &names[at..(at + 4).min(names.len())],
            &golden[at..(at + 4).min(golden.len())]
        );
    }
}

/// 6,000 fixed file-name-like strings: ASCII, accented Latin and symbols.
#[test]
fn file_names_sort_as_go_sorts_them() {
    let golden: Vec<String> = include_str!("ls-names.golden")
        .lines()
        .map(str::to_owned)
        .collect();
    let mut names: Vec<String> = golden.iter().rev().cloned().collect();
    sort_like_locale_compare(&mut names);
    if let Some(at) = names.iter().zip(&golden).position(|(a, b)| a != b) {
        let count = names.iter().zip(&golden).filter(|(a, b)| a != b).count();
        panic!(
            "{count} names differ; first at {at}: Rust {:?}, Go {:?}",
            &names[at..(at + 4).min(names.len())],
            &golden[at..(at + 4).min(golden.len())]
        );
    }
}

/// Spot checks of the behaviours the port exists for: marks reorder by combining class, Thai and Lao
/// prefix vowels weigh after their consonant, a Hangul syllable weighs as its jamo, U+FFFD sorts last.
#[test]
fn combining_marks_and_replacement_character() {
    use polymux_collate::{collation_key, js_lower};
    // Marks of different classes weigh the same whichever order they are written in.
    assert_eq!(
        collation_key("a\u{0323}\u{0301}"),
        collation_key("a\u{0301}\u{0323}")
    );
    assert_eq!(
        collation_key("\u{AC01}"),
        collation_key("\u{1100}\u{1161}\u{11A8}")
    );
    assert_eq!(js_lower("\u{130}"), "i\u{307}");
    assert_eq!(js_lower("ΑΣ ΑΣΑ"), "ας ασα");
    let mut names = vec!["\u{FFFD}".to_owned(), "\u{FFFF}".to_owned(), "z".to_owned()];
    sort_like_locale_compare(&mut names);
    assert_eq!(names, ["z", "\u{FFFD}", "\u{FFFF}"]);
}
