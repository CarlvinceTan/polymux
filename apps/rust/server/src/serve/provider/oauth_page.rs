//! The browser page a sign-in callback answers with: PiG's `oauth-page` template, byte for byte.

const TEMPLATE: &str = r##"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>{title}</title>
  <style>
    :root {
      --text: #fafafa;
      --text-dim: #a1a1aa;
      --page-bg: #09090b;
      --font-sans: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif, "Apple Color Emoji", "Segoe UI Emoji", "Segoe UI Symbol", "Noto Color Emoji";
      --font-mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", "Courier New", monospace;
    }
    * { box-sizing: border-box; }
    html { color-scheme: dark; }
    body {
      margin: 0;
      min-height: 100vh;
      display: flex;
      align-items: center;
      justify-content: center;
      padding: 24px;
      background: var(--page-bg);
      color: var(--text);
      font-family: var(--font-sans);
      text-align: center;
    }
    main {
      width: 100%;
      max-width: 560px;
      display: flex;
      flex-direction: column;
      align-items: center;
      justify-content: center;
    }
    .logo {
      width: 72px;
      height: 72px;
      display: block;
      margin-bottom: 24px;
    }
    h1 {
      margin: 0 0 10px;
      font-size: 28px;
      line-height: 1.15;
      font-weight: 650;
      color: var(--text);
    }
    p {
      margin: 0;
      line-height: 1.7;
      color: var(--text-dim);
      font-size: 15px;
    }
    .details {
      margin-top: 16px;
      font-family: var(--font-mono);
      font-size: 13px;
      color: var(--text-dim);
      white-space: pre-wrap;
      word-break: break-word;
    }
  </style>
</head>
<body>
  <main>
    <div class="logo"><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 800 800" aria-hidden="true"><path fill="#F09082" d="M165.29 165.29H517.36V400H400V282.65H165.29Z"/><path fill="#4D9ABF" d="M165.29 282.65H282.65V400H400V517.36H282.65V634.72H165.29Z"/><path fill="#F1BE58" d="M517.36 400H634.72V634.72H517.36Z"/></svg></div>
    <h1>{heading}</h1>
    <p>{message}</p>
    {details}
  </main>
</body>
</html>"##;

/// PiG's escapeHtml: `& < > " '`.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

fn render(title: &str, heading: &str, message: &str, details: &str) -> String {
    let details = if details.is_empty() {
        String::new()
    } else {
        format!("<div class=\"details\">{}</div>", escape(details))
    };
    // The template's own braces rule out format!, and the values may carry braces: fill the
    // markers in one pass so a value is never scanned for the next marker.
    let mut out = String::with_capacity(TEMPLATE.len() + details.len() + 256);
    let mut rest = TEMPLATE;
    while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let (value, length) = if tail.starts_with("{title}") {
            (escape(title), 7)
        } else if tail.starts_with("{heading}") {
            (escape(heading), 9)
        } else if tail.starts_with("{message}") {
            (escape(message), 9)
        } else if tail.starts_with("{details}") {
            (details.clone(), 9)
        } else {
            ("{".to_owned(), 1)
        };
        out.push_str(&value);
        rest = &tail[length..];
    }
    out.push_str(rest);
    out
}

/// The page shown once a callback completed the sign-in.
pub(super) fn success(message: &str) -> String {
    render(
        "Authentication successful",
        "Authentication successful",
        message,
        "",
    )
}

/// The page shown when a callback failed.
pub(super) fn failure(message: &str, details: &str) -> String {
    render(
        "Authentication failed",
        "Authentication failed",
        message,
        details,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_match_pigs_for_every_recorded_input() {
        let recorded: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../../tests/oauth-pages.json")).unwrap();
        assert!(recorded.len() >= 8);
        for row in recorded {
            let (message, details) = (
                row["message"].as_str().unwrap(),
                row["details"].as_str().unwrap(),
            );
            let got = if row["kind"] == "success" {
                success(message)
            } else {
                failure(message, details)
            };
            assert_eq!(got, row["html"].as_str().unwrap(), "{row}");
        }
    }
}
