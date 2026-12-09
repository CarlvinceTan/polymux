//! Go's bundled skills (`apps/server/internal/skills/skills.go`): the markdown
//! files every bot may read, their front matter, and the `read_skill` tool for
//! agents without file access. The files stay in the Go tree so both engines
//! serve the same bytes.
use super::Result;
use serde_json::value::RawValue;
use std::path::Path;

/// Go's `IssueRepo`: the target repo for user bug reports.
const ISSUE_REPO: &str = "CarlvinceTan/polymux";

/// Go's `CardsName`: the card reference ships with `show_html`.
pub(super) const CARDS_NAME: &str = "html-cards";

const CARDS_FILE: &str = "html-cards/REFERENCE.md";

/// Go's `Names`: the bundled skills in prompt order.
const NAMES: [&str; 5] = [
    "polymux",
    "bot-creator",
    "report",
    "skill-creator",
    "plugin-creator",
];

/// The three skills an agent without file access can load.
const LOADABLE: [&str; 3] = ["polymux", "bot-creator", "report"];

fn text(path: &str) -> &'static str {
    let body = match path {
        "polymux/SKILL.md" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../server/internal/skills/polymux/SKILL.md"
        )),
        "bot-creator/SKILL.md" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../server/internal/skills/bot-creator/SKILL.md"
        )),
        "report/SKILL.md" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../server/internal/skills/report/SKILL.md"
        )),
        "skill-creator/SKILL.md" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../server/internal/skills/skill-creator/SKILL.md"
        )),
        "plugin-creator/SKILL.md" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../server/internal/skills/plugin-creator/SKILL.md"
        )),
        "skill-creator/LICENSE.txt" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../server/internal/skills/skill-creator/LICENSE.txt"
        )),
        _ => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../server/internal/skills/html-cards/REFERENCE.md"
        )),
    };
    body
}

/// The bundled text with Go's issue-repo placeholder substituted.
fn body(path: &str) -> String {
    text(path).replace("{{REPO}}", ISSUE_REPO)
}

/// Go's `Cards`: the reference for building `show_html` cards.
pub(super) fn cards() -> String {
    body(CARDS_FILE)
}

/// One skill as a prompt lists it: what it is for and where its text is.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Skill {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) path: String,
}

/// Go's `Describe`: a skill's name and description from its front matter.
pub(super) fn describe(body: &str) -> Skill {
    let mut skill = Skill::default();
    let Some(front) = body.strip_prefix("---\n") else {
        return skill;
    };
    let front = front.split("\n---").next().unwrap_or_default();
    for line in front.split('\n') {
        let (key, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.trim().trim_matches(['"', '\'']);
        match key.trim() {
            "name" => skill.name = value.to_owned(),
            "description" => skill.description = value.to_owned(),
            _ => {}
        }
    }
    skill
}

/// Writes the bundled skills under `dir` and lists them with their paths. A
/// file whose bytes already match is left alone, as Go's `install` does.
pub(super) fn install(dir: &Path) -> Vec<Skill> {
    let mut out = Vec::new();
    for name in NAMES {
        let file = format!("{name}/SKILL.md");
        let Some(path) = write(dir, &file) else {
            continue;
        };
        let body = body(&file);
        let mut skill = describe(&body);
        skill.path = path;
        out.push(skill);
    }
    write(dir, "skill-creator/LICENSE.txt");
    if let Some(path) = write(dir, CARDS_FILE) {
        out.push(Skill {
            name: CARDS_NAME.to_owned(),
            description: String::new(),
            path,
        });
    }
    out
}

fn write(dir: &Path, file: &str) -> Option<String> {
    let path = dir.join(file);
    let body = body(file);
    let current = std::fs::read(&path).ok();
    if current.is_none_or(|bytes| bytes != body.as_bytes()) {
        let parent = path.parent()?;
        if !parent.exists() && std::fs::create_dir_all(parent).is_err() {
            return None;
        }
        use std::os::unix::fs::OpenOptionsExt;
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .and_then(|mut out| std::io::Write::write_all(&mut out, body.as_bytes()));
        if written.is_err() {
            return None;
        }
    }
    Some(path.to_string_lossy().into_owned())
}

/// Go's `configuredName`: a configured skill's front-matter name, else its folder.
pub(super) fn configured_name(path: &str, body: &str) -> String {
    let name = describe(body).name;
    if !name.is_empty() {
        return name;
    }
    Path::new(path)
        .parent()
        .and_then(|dir| dir.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The configured integration skills a definition points at, in path order.
/// Missing files are named in the prompt rather than failing the turn.
pub(super) fn listed(paths: &[String], can_read: bool, out: &mut Vec<Skill>, prompt: &mut String) {
    for path in paths {
        let data = match std::fs::read_to_string(path) {
            Ok(data) => data,
            Err(_) => {
                prompt.push_str("\nConfigured integration skill unavailable: ");
                prompt.push_str(path);
                continue;
            }
        };
        let mut skill = describe(&data);
        skill.name = configured_name(path, &data);
        if can_read {
            skill.path.clone_from(path);
        }
        out.push(skill);
    }
}

/// Go's `skillPrompt`: the skills line and one `<skill>` element per skill,
/// from the installed list when the agent can read, else the bundled three.
pub(super) fn prompt(installed: &[Skill], paths: &[String], can_read: bool, prompt: &mut String) {
    let mut listed_skills = Vec::new();
    let how = if can_read {
        // Go's splitCards: the card reference is announced with show_html, not listed.
        listed_skills.extend(
            installed
                .iter()
                .filter(|skill| skill.name != CARDS_NAME)
                .cloned(),
        );
        "read its file"
    } else {
        for file in LOADABLE {
            let body = body(&format!("{file}/SKILL.md"));
            listed_skills.push(describe(&body));
        }
        "load it with read_skill"
    };
    let mut unavailable = String::new();
    listed(paths, can_read, &mut listed_skills, &mut unavailable);
    prompt.push_str(&unavailable);
    prompt.push_str("\nSkills: when a task matches one's description, ");
    prompt.push_str(how);
    prompt.push_str(" before acting.");
    for skill in &listed_skills {
        prompt.push_str("\n<skill name=\"");
        prompt.push_str(&skill.name);
        prompt.push('"');
        if !skill.path.is_empty() {
            prompt.push_str(" location=\"");
            prompt.push_str(&skill.path);
            prompt.push('"');
        }
        prompt.push('>');
        prompt.push_str(&skill.description);
        prompt.push_str("</skill>");
    }
}

/// Go's `cardPrompt`: by path when the agent can read files, inline when it can't.
pub(super) fn card_prompt(installed: &[Skill], can_read: bool, prompt: &mut String) {
    let path = installed
        .iter()
        .find(|skill| skill.name == CARDS_NAME)
        .map(|skill| skill.path.as_str())
        .unwrap_or_default();
    if can_read && !path.is_empty() {
        prompt.push_str("\nThe card reference is at ");
        prompt.push_str(path);
        prompt.push_str(": read it before building anything beyond plain text.");
        return;
    }
    prompt.push('\n');
    prompt.push_str(&cards());
}

/// Go's `read_skill` schema.
pub(super) const READ_SKILL: &str = "read_skill";

pub(super) fn schema() -> serde_json::Value {
    serde_json::json!({
        "name": READ_SKILL,
        "description": "Load a listed skill's full instructions by name before acting on a task it covers.",
        "parameters": {
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"]
        }
    })
}

/// Go's `skillTool.read`: a bundled skill's text, or a configured file's.
pub(super) fn read(name: &str, configured: &[String]) -> Result<String> {
    let bundled = match name {
        CARDS_NAME => Some(cards()),
        "polymux" => Some(body("polymux/SKILL.md")),
        "bot-creator" => Some(body("bot-creator/SKILL.md")),
        "report" => Some(body("report/SKILL.md")),
        _ => None,
    };
    if let Some(text) = bundled {
        return Ok(text);
    }
    for path in configured {
        if let Ok(data) = std::fs::read_to_string(path) {
            if configured_name(path, &data) == name {
                return Ok(data);
            }
        }
    }
    Err(format!("no skill named {name:?}").into())
}

/// Runs one `read_skill` call, answering Go's tool result text.
pub(super) fn execute(args: &RawValue, configured: &[String]) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct Input {
        name: String,
    }
    let input: Input = serde_json::from_str(args.get())?;
    read(&input.name, configured)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_the_bundled_front_matter() {
        let skill = describe(&body("polymux/SKILL.md"));
        assert_eq!(skill.name, "polymux");
        assert!(
            skill
                .description
                .starts_with("Use this skill for any question")
        );
        assert_eq!(describe("no front matter").name, "");
    }

    #[test]
    fn installs_and_reads_every_bundled_skill() {
        let dir = std::env::temp_dir().join(format!("polymux-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let installed = install(&dir);
        assert_eq!(installed.len(), 6);
        assert_eq!(installed[0].name, "polymux");
        assert!(installed[0].path.ends_with("polymux/SKILL.md"));
        assert_eq!(installed[5].name, CARDS_NAME);
        assert!(installed[5].path.ends_with("html-cards/REFERENCE.md"));
        assert_eq!(read("polymux", &[]).unwrap(), body("polymux/SKILL.md"));
        assert_eq!(read(CARDS_NAME, &[]).unwrap(), cards());
        assert!(read("missing", &[]).is_err());
        assert!(
            std::fs::read_to_string(&installed[0].path)
                .unwrap()
                .contains("name: polymux")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_a_configured_skill_by_front_matter_or_folder() {
        let body = "---\nname: custom\ndescription: A skill.\n---\nBody.\n";
        assert_eq!(
            configured_name("/tmp/skills/folder/SKILL.md", body),
            "custom"
        );
        assert_eq!(
            configured_name("/tmp/skills/folder/SKILL.md", "no front matter"),
            "folder"
        );
    }

    #[test]
    fn prompt_lists_the_bundled_skills_and_an_unreadable_agent_loads_them() {
        let mut text = String::new();
        let installed = install(&std::env::temp_dir().join("polymux-skills-prompt"));
        super::prompt(&installed, &[], true, &mut text);
        let prompt = text;
        assert!(prompt.contains(
            "Skills: when a task matches one's description, read its file before acting."
        ));
        for name in NAMES.iter().filter(|name| **name != CARDS_NAME) {
            assert!(prompt.contains(&format!("<skill name=\"{name}\"")));
        }
        assert!(!prompt.contains(&format!("<skill name=\"{CARDS_NAME}\"")));
        assert!(!prompt.contains("location=\"\""));

        let mut view = String::new();
        super::prompt(&[], &[], false, &mut view);
        let prompt = view;
        assert!(prompt.contains("load it with read_skill before acting."));
        for name in LOADABLE {
            assert!(prompt.contains(&format!("<skill name=\"{name}\">")));
        }
        assert!(!prompt.contains("skill-creator"));
    }
}
