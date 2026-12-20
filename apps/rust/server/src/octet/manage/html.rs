//! Go's `show_html`: stores a self-contained HTML card as an attachment and
//! publishes it onto the reply message, with Go's card markup checks.
use super::{Manage, Result};
use html5ever::{LocalName, ParseOpts, parse_document, tendril::TendrilSink};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use polymux_store::{Attachment, MessageEvent, Part};
use ring::digest;
use serde_json::value::RawValue;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

const HTML_LIMIT: usize = 1 << 20;

/// Go's `cardBanned`: elements that cannot load or navigate inside a card.
const BANNED: [&str; 9] = [
    "link", "base", "iframe", "frame", "frameset", "object", "embed", "applet", "portal",
];

pub(super) fn execute(manage: &mut Manage<'_>, call_id: &str, args: &RawValue) -> Result<String> {
    if call_id.is_empty() {
        return Err("visual card tool call has no identity".into());
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        html: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        width: Option<f64>,
        #[serde(default)]
        height: Option<f64>,
    }
    let input: Input = serde_json::from_str(args.get())?;
    if input.html.trim().is_empty() || input.html.len() > HTML_LIMIT {
        return Err("visual card HTML must be nonempty UTF-8 up to 1 MB".into());
    }
    if input.title.chars().count() > 128 {
        return Err("visual card title must be UTF-8 up to 128 characters".into());
    }
    let issues = card_issues(&input.html);
    if !issues.is_empty() {
        return Err(Box::from(format!(
            "fix the visual card HTML: {}",
            issues.join("; ")
        )));
    }
    let width = dimension(input.width, 550.0, "visual card width")?;
    let height = dimension(input.height, 400.0, "visual card height")?;
    let title: String = input
        .title
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let mut name = file_name(&title);
    if !name.to_lowercase().ends_with(".html") {
        name.push_str(".html");
    }
    let id = short_hash(&format!("{}\x00{call_id}", manage.reply.id));
    let attachments = manage.data.join("attachments");
    let path = attachments.join(&id);
    // One tool call identity always refers to one immutable artifact.
    if let Ok((saved, stored)) = manage.store.attachment(&id) {
        let data = fs::read(&stored).map_err(|_| "read visual card")?;
        if data != input.html.as_bytes()
            || saved.name != name
            || saved.width != width
            || saved.height != height
        {
            return Err("visual card tool identity was reused with different content".into());
        }
        publish(manage, saved.clone(), &stored)?;
        return receipt(&saved);
    }
    private_dir(&attachments)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|_| "create visual card")?;
    let written = file
        .write_all(input.html.as_bytes())
        .and_then(|()| file.sync_all());
    if written.is_err() {
        let _ = fs::remove_file(&path);
        return Err("write visual card".into());
    }
    let attachment = Attachment {
        id: id.clone(),
        kind: "html".into(),
        name,
        mime_type: "text/html".into(),
        size: input.html.len() as i64,
        url: format!("/attachments/{id}/content"),
        indexing_state: "ready".into(),
        extracted_text: Some(html_text(&input.html)),
        width,
        height,
        ..Default::default()
    };
    if let Err(error) = publish(
        manage,
        attachment.clone(),
        path.to_str().ok_or("non-UTF-8 attachment path")?,
    ) {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    receipt(&attachment)
}

/// Go's `htmlDimension`: absent is unset, out of range is refused.
fn dimension(raw: Option<f64>, limit: f64, label: &str) -> Result<Option<f64>> {
    match raw {
        None => Ok(None),
        Some(value) if (44.0..=limit).contains(&value) => Ok(Some(value)),
        Some(_) => Err(Box::from(format!(
            "{label}: must be a number from 44 to {limit:.0} CSS pixels"
        ))),
    }
}

/// Go's card file name: the base of the title after backslashes become slashes.
fn file_name(title: &str) -> String {
    let sanitized = title.trim().replace('\\', "/");
    let name = Path::new(&sanitized)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    match name.as_str() {
        "" | "." | ".." | "/" => "Visual card".to_owned(),
        _ => name,
    }
}

/// Publishes the card onto the reply through the same event Go's stream uses,
/// deduplicating a repeated part.
fn publish(manage: &mut Manage<'_>, attachment: Attachment, path: &str) -> Result<()> {
    let parts = manage.reply.parts.get_or_insert_default();
    if parts.iter().any(|part| {
        part.attachment
            .as_ref()
            .is_some_and(|a| a.id == attachment.id)
    }) {
        return Ok(());
    }
    let mut next = manage.reply.clone();
    next.parts.get_or_insert_default().push(Part {
        kind: "attachment".into(),
        attachment: Some(attachment.clone()),
        ..Default::default()
    });
    let event = MessageEvent {
        conversation_id: manage.reply.thread_id.clone(),
        kind: "message.attachment".into(),
        message_id: Some(manage.reply.id.clone()),
        agent_id: manage.reply.agent_id.clone(),
        run_id: manage.reply.run_id.clone(),
        attachment: Some(attachment.clone()),
        ..Default::default()
    };
    match manage
        .store
        .publish_attachment(&attachment, path, event, Some(next))
    {
        Ok(published) => {
            // Keep the published parts on the live reply, as Go's stream does.
            if let Some(message) = published.message {
                *manage.reply = message;
            }
            Ok(())
        }
        Err(_) => Err("show visual card".into()),
    }
}

fn receipt(attachment: &Attachment) -> Result<String> {
    let title = attachment.name.trim_end_matches(".html");
    Ok(format!("Displayed {title:?} in the conversation."))
}

fn short_hash(value: &str) -> String {
    let hash = digest::digest(&digest::SHA256, value.as_bytes());
    hash.as_ref()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn private_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("create the attachment folder".into()),
    }
    Ok(())
}

fn parse(source: &str) -> RcDom {
    parse_document(RcDom::default(), ParseOpts::default())
        .from_utf8()
        .read_from(&mut source.as_bytes())
        .unwrap()
}

fn tag_name(node: &Handle) -> Option<String> {
    match &node.data {
        NodeData::Element { name, .. } => Some(name.local.to_string()),
        _ => None,
    }
}

fn attrs(node: &Handle) -> Vec<(String, String)> {
    match &node.data {
        NodeData::Element { attrs, .. } => attrs
            .borrow()
            .iter()
            .map(|attr| (attr.name.local.to_string(), attr.value.to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

fn text(node: &Handle) -> Option<String> {
    match &node.data {
        NodeData::Text { contents } => Some(contents.borrow().to_string()),
        _ => None,
    }
}

fn children(node: &Handle) -> Vec<Handle> {
    node.children.borrow().clone()
}

/// Go's `cardIssues`: markup that would fail silently at render time.
fn card_issues(source: &str) -> Vec<String> {
    let dom = parse(source);
    let mut issues = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut ids = std::collections::HashSet::new();
    walk(&dom.document, &mut issues, &mut seen, &mut ids);
    issues
}

fn report(issues: &mut Vec<String>, seen: &mut std::collections::HashSet<String>, issue: String) {
    if issues.len() < 4 && seen.insert(issue.clone()) {
        issues.push(issue);
    }
}

fn walk(
    node: &Handle,
    issues: &mut Vec<String>,
    seen: &mut std::collections::HashSet<String>,
    ids: &mut std::collections::HashSet<String>,
) {
    if let Some(tag) = tag_name(node) {
        if tag.starts_with("lg-") {
            report(
                issues,
                seen,
                format!("<{tag}> does not exist; use plain HTML controls from the kit"),
            );
        }
        if BANNED.contains(&tag.as_str()) {
            report(issues, seen, format!("<{tag}> is blocked in cards"));
        }
        for (key, value) in attrs(node) {
            match key.as_str() {
                "id" => {
                    if !value.is_empty() {
                        if !ids.insert(value.clone()) {
                            report(issues, seen, format!("duplicate id \"{value}\""));
                        }
                    }
                }
                "src" => {
                    if value.is_empty() {
                    } else if tag == "script" {
                        report(
                            issues,
                            seen,
                            "<script src> is blocked in cards; use an inline script".to_owned(),
                        );
                    } else if !value.starts_with("data:") {
                        report(issues, seen, format!("<{tag} src> must be a data: URL"));
                    }
                }
                "srcset" => {
                    if !value.is_empty() {
                        report(
                            issues,
                            seen,
                            format!("<{tag} srcset> is not allowed; use one src data: URL"),
                        );
                    }
                }
                "poster" => {
                    if !value.is_empty() && !value.starts_with("data:") {
                        report(issues, seen, format!("<{tag} poster> must be a data: URL"));
                    }
                }
                "href" => {
                    if !value.is_empty() && !value.starts_with('#') {
                        report(
                            issues,
                            seen,
                            format!(
                                "<{tag} href> cannot navigate in a card; use a button and inline script"
                            ),
                        );
                    }
                }
                "action" => {
                    if !value.is_empty() {
                        report(
                            issues,
                            seen,
                            "<form action> cannot submit in a card; use a button and inline script"
                                .to_owned(),
                        );
                    }
                }
                "style" => {
                    if css_external(&value) {
                        report(
                            issues,
                            seen,
                            "style has an external url(); inline data: URLs only".to_owned(),
                        );
                    }
                }
                "http-equiv" => {
                    if value.eq_ignore_ascii_case("refresh") {
                        report(
                            issues,
                            seen,
                            "<meta http-equiv=refresh> is blocked in cards".to_owned(),
                        );
                    }
                }
                _ => {}
            }
        }
        match tag.as_str() {
            // Script bodies may contain anything.
            "script" => return,
            "style" => {
                for child in children(node) {
                    let Some(body) = text(&child) else {
                        continue;
                    };
                    if body.to_lowercase().contains("@import") {
                        report(issues, seen, "@import is blocked in cards".to_owned());
                    }
                    if css_external(&body) {
                        report(
                            issues,
                            seen,
                            "style has an external url(); inline data: URLs only".to_owned(),
                        );
                    }
                }
            }
            _ => {}
        }
        let classes = attrs(node)
            .into_iter()
            .find(|(key, _)| key == "class")
            .map(|(_, value)| value)
            .unwrap_or_default();
        if classes.split_whitespace().any(|class| class == "segmented") {
            let mut options = 0;
            for child in children(node) {
                let Some(child_tag) = tag_name(&child) else {
                    continue;
                };
                if child_tag != "button" {
                    report(
                        issues,
                        seen,
                        ".segmented options must be direct <button> children".to_owned(),
                    );
                    continue;
                }
                options += 1;
            }
            if options < 2 {
                report(
                    issues,
                    seen,
                    ".segmented needs two or more <button value> options".to_owned(),
                );
            }
        }
    }
    for child in children(node) {
        walk(&child, issues, seen, ids);
    }
}

/// Go's `cssExternal`: an external resource in CSS, which the sandbox blocks.
fn css_external(css: &str) -> bool {
    let mut source = css.to_lowercase();
    loop {
        let Some(index) = source.find("url(") else {
            return false;
        };
        source = source[index + 4..]
            .trim_start_matches([' ', '\t', '\r', '\n'])
            .to_owned();
        if source.starts_with('"') || source.starts_with('\'') {
            source = source[1..].to_owned();
        }
        if !source.starts_with("data:") && !source.starts_with('#') {
            return true;
        }
    }
}

/// Go's `htmlText`: the card's visible text, bounded to 64 KiB.
pub(crate) fn html_text(source: &str) -> String {
    let dom = parse(source);
    let mut text = String::new();
    collect(&dom.document, &mut text);
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = joined;
    if out.len() > 64 << 10 {
        out.truncate(64 << 10);
        while !out.is_char_boundary(out.len()) && !out.is_empty() {
            out.pop();
        }
    }
    out
}

fn collect(node: &Handle, text: &mut String) {
    if text.len() >= 64 << 10 {
        return;
    }
    if let Some(tag) = tag_name(node)
        && matches!(
            tag.as_str(),
            "head" | "script" | "style" | "template" | "noscript"
        )
    {
        return;
    }
    if let Some(body) = text_node(node) {
        text.push_str(&body);
        text.push(' ');
    }
    for child in children(node) {
        collect(&child, text);
    }
}

fn text_node(node: &Handle) -> Option<String> {
    text(node)
}

/// A `LocalName` helper reserved for future card checks.
const _: Option<LocalName> = None;

#[cfg(test)]
mod tests {
    use super::*;

    /// Go's `TestCardIssues`, without its full-document case.
    #[test]
    fn card_issues_match_go() {
        for (source, want) in [
            (
                r#"<button class="primary">Save</button><input type="checkbox" class="switch"><input type="range">"#,
                "",
            ),
            (
                r#"<div class="segmented"><button value="day">Day</button><button value="week">Week</button></div>"#,
                "",
            ),
            (
                r#"<div class="chart"><canvas id="c"></canvas></div><script>new Chart(c,{type:'line'})</script>"#,
                "",
            ),
            (r#"<img src="data:image/png;base64,AAAA">"#, ""),
            (r##"<a href="#part">Details</a>"##, ""),
            (
                r##"<svg><filter id="f"></filter></svg><div style="filter:url(#f)"></div>"##,
                "",
            ),
            ("<lg-button>Save</lg-button>", "<lg-button> does not exist"),
            (
                r#"<img src="https://example.com/a.png">"#,
                "<img src> must be a data: URL",
            ),
            (
                r#"<script src="https://example.com/a.js"></script>"#,
                "<script src> is blocked",
            ),
            (
                r#"<script src="data:text/javascript,x"></script>"#,
                "<script src> is blocked",
            ),
            (
                r#"<iframe src="data:text/html,x"></iframe>"#,
                "<iframe> is blocked",
            ),
            (
                r#"<a href="https://example.com">Docs</a>"#,
                "<a href> cannot navigate",
            ),
            (
                r#"<form action="/go"><button>Go</button></form>"#,
                "<form action> cannot submit",
            ),
            (
                r#"<div style="background:url(https://example.com/a.png)"></div>"#,
                "external url()",
            ),
            (
                "<style>@import url(data:text/css,x);</style>",
                "@import is blocked",
            ),
            (
                r#"<span id="a"></span><span id="a"></span>"#,
                r#"duplicate id "a""#,
            ),
            (
                r#"<div class="segmented"><span>Day</span></div>"#,
                ".segmented options",
            ),
            (
                r#"<div class="row segmented"><button value="day">Day</button></div>"#,
                "two or more",
            ),
        ] {
            let issues = card_issues(source).join("; ");
            if want.is_empty() {
                assert_eq!(issues, "", "{source}");
            } else {
                assert!(issues.contains(want), "{source}: {issues}");
            }
        }
    }

    #[test]
    fn html_text_skips_hidden_parts() {
        let source = "<html><head><title>T</title></head><body><style>p{}</style>\
            <p>Hello <b>world</b></p><script>x()</script><template>no</template></body></html>";
        assert_eq!(html_text(source), "Hello world");
    }
}
