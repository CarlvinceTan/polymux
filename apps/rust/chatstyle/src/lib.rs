//! How a bot's messages to the user read: autocorrect-style tidying and the
//! habits that mark text as an assistant's.

use regex::Regex;

/// Straighten the quotes autocorrect would fix without changing meaning.
/// Code fences and inline code are left alone.
pub fn tidy(text: &str) -> String {
    prose(text, |part| {
        part.replace(['\u{2018}', '\u{2019}'], "'")
            .replace(['\u{201c}', '\u{201d}'], "\"")
    })
}

struct Tell {
    label: &'static str,
    pattern: Regex,
    fix: &'static str,
}

fn tells() -> &'static [Tell] {
    use std::sync::OnceLock;
    static CELL: OnceLock<Vec<Tell>> = OnceLock::new();
    CELL.get_or_init(|| {
        vec![
            Tell {
                label: "an em dash",
                pattern: Regex::new("\u{2014}|\\s\u{2013}\\s|\\s--\\s").unwrap(),
                fix: "use a period or a comma",
            },
            Tell {
                label: "a stock assistant phrase",
                pattern: Regex::new(r#"(?i)\b(i hope (this|that) helps|hope (this|that) helps|let me know if (you have any|you need anything|there's anything)|feel free to|don't hesitate|happy to help|i'd be (happy|glad) to|great question|good question|you're absolutely right|as an ai)\b|(^|[.!?]\s+)(certainly|absolutely|of course)!"#).unwrap(),
                fix: "drop it and just say the thing",
            },
            Tell {
                label: "an assistant word",
                pattern: Regex::new(r#"(?i)\b(delv(e|es|ed|ing)|tapestry|testament|pivotal|showcas(e|es|ed|ing)|underscor(e|es|ed|ing)|seamless(ly)?|utiliz(e|es|ed|ing)|leverag(e|es|ed|ing)|furthermore|moreover|additionally|vibrant|intricate|foster(s|ed|ing)?|embark(s|ed|ing)?|realm|bustling|meticulous(ly)?)\b"#).unwrap(),
                fix: "use the everyday word",
            },
            Tell {
                label: "a \"not just X, but Y\"",
                pattern: Regex::new(r#"(?i)\bnot (just|only|merely) [^.!?\n]{1,80}?\bbut( also)?\b"#).unwrap(),
                fix: "say the point directly",
            },
        ]
    })
}

/// Names the first assistant habit in prose and how to fix it.
pub fn tell(text: &str) -> Option<(&'static str, &'static str)> {
    let mut found = None;
    prose(text, |part| {
        if found.is_none() {
            found = tells().iter().find(|tell| tell.pattern.is_match(part));
        }
        part.to_owned()
    });
    found.map(|tell| (tell.label, tell.fix))
}

fn prose(text: &str, mut f: impl FnMut(&str) -> String) -> String {
    text.split("```")
        .enumerate()
        .map(|(block, part)| {
            if block % 2 == 1 {
                return part.to_owned();
            }
            part.split('`')
                .enumerate()
                .map(|(span, piece)| {
                    if span % 2 == 0 {
                        f(piece)
                    } else {
                        piece.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("`")
        })
        .collect::<Vec<_>>()
        .join("```")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tell_catches_assistant_habits() {
        for text in [
            "Booked it \u{2014} Friday at 8",
            "Booked it \u{2013} Friday at 8",
            "Booked it -- Friday at 8",
            "Done. I hope this helps!",
            "hope that helps",
            "Let me know if you need anything else.",
            "Let me know if there's anything I can change",
            "Feel free to ask",
            "Don't hesitate to reach out",
            "Happy to help",
            "I'd be happy to look into it",
            "Great question! It's 8 km",
            "Good question, it depends",
            "You're absolutely right, it was Thursday",
            "Certainly! It's booked",
            "Done. Of course! Anything else",
            "Let's delve into the options",
            "It's a testament to the team",
            "The bill underscores the problem",
            "It works seamlessly with your calendar",
            "I'll utilize the spare slot",
            "We can leverage the discount",
            "Additionally, the Pro is heavier",
            "Moreover it's cheaper",
            "It's not just cheaper, but lighter too",
            "Not only is it lighter but also cheaper",
        ] {
            assert!(tell(text).is_some(), "{text:?}");
        }
    }

    #[test]
    fn tell_leaves_human_text_alone() {
        for text in [
            "Done, Thursday 10am",
            "The Air honestly",
            "The Pro's screen is nicer but not $600 nicer for what you do",
            "No, they're full at 8. They have 6:30 or 9:15 if either works?",
            "Halfway, 3 of the 6 invoices are done. The Telstra one won't download so I'm trying it again",
            "haha anytime, go rest",
            "Heads up, your flight moved to 7:40 so you'd miss dinner at 7. Want me to push the booking?",
            "On it, handing it to Claude Code",
            "SQLite if it's just you on one machine, there's way less to run. Postgres once more than one thing writes at the same time, that's where SQLite starts to struggle",
            "Absolutely, it's booked",
            "Not bad, you?",
            "It's not cheap but it's worth it",
            "Let me know if 6:30 works",
            "The run's 2-3 hours",
            "Use `a -- b` in the shell",
            "```\nx := a \u{2014} b // delve\n```",
        ] {
            assert!(tell(text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn tidy_straightens_prose_quotes_only() {
        for (input, want) in [
            (
                "\u{201c}Fine\u{201d} she said, it\u{2019}s \u{2018}ok\u{2019}",
                "\"Fine\" she said, it's 'ok'",
            ),
            ("i think so", "i think so"),
            ("Ho comprato i libri", "Ho comprato i libri"),
            ("for i in xs, i++", "for i in xs, i++"),
            (
                "run `echo \u{201c}x\u{201d}` now",
                "run `echo \u{201c}x\u{201d}` now",
            ),
            (
                "```\ns := \u{201c}x\u{201d}\n``` \u{201c}done\u{201d}",
                "```\ns := \u{201c}x\u{201d}\n``` \"done\"",
            ),
            ("haha anytime, go rest", "haha anytime, go rest"),
        ] {
            assert_eq!(tidy(input), want, "{input:?}");
        }
    }
}
