//! User-requested exports, redacted and atomically published.
use crate::persistence::Persistence;
use anyhow::{Context, Result};
use serde_json::Value;
use std::io::Write;
use std::path::Path;

fn sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "secret",
        "password",
        "token",
        "api_key",
        "apikey",
        "authorization",
        "credential",
        "private_key",
    ]
    .iter()
    .any(|s| key.contains(s))
}

fn clean_text(text: &str, secrets: &[String]) -> String {
    let (_, mut text) = crate::agent::model::parse_thinking_tokens(text);
    for secret in secrets.iter().filter(|s| s.len() >= 4) {
        text = text.replace(secret, "[REDACTED]");
    }
    let patterns = [
        r"(?i)\b(?:sk-|ghp_|github_pat_|xox[baprs]-)[a-z0-9_-]{8,}",
        r"(?i)\b(?:api[_-]?key|password|secret|authorization|access[_-]?token)\s*[:=]\s*[^\s,;]+",
        r"(?i)Bearer\s+[a-z0-9._-]+",
        r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
        r"<think>[\s\S]*",
    ];
    for pattern in patterns {
        text = regex::Regex::new(pattern)
            .expect("valid redaction regex")
            .replace_all(&text, "[REDACTED]")
            .into_owned();
    }
    text
}

fn redact(value: &mut Value, secrets: &[String]) {
    match value {
        Value::Object(object) => {
            object.retain(|key, _| !matches!(key.as_str(), "reasoning" | "reasoning_summary"));
            for (key, value) in object {
                // Numeric token usage is metadata, not a credential.
                if sensitive_key(key) && !value.is_number() && !value.is_null() {
                    *value = Value::String("[REDACTED]".into());
                } else {
                    redact(value, secrets);
                }
            }
        },
        Value::Array(values) => values.iter_mut().for_each(|v| redact(v, secrets)),
        Value::String(text) => {
            // Tool results often contain a JSON string rather than a JSON object.
            if let Ok(mut nested) = serde_json::from_str::<Value>(text) {
                if nested.is_object() || nested.is_array() {
                    redact(&mut nested, secrets);
                    *text = nested.to_string();
                    return;
                }
            }
            *text = clean_text(text, secrets);
        },
        _ => {},
    }
}

pub fn render(mut snapshot: Value, format: &str, secrets: &[String]) -> Result<String> {
    redact(&mut snapshot, secrets);
    match format {
        "json" => Ok(serde_json::to_string_pretty(&snapshot)?),
        "markdown" => {
            let mut out = format!(
                "# Session export\n\n## Metadata\n\n```json\n{}\n```\n",
                serde_json::to_string_pretty(&snapshot["session"])?
            );
            for message in snapshot["messages"].as_array().into_iter().flatten() {
                out.push_str(&format!(
                    "\n## {} (message {})\n\n{}\n",
                    message["role"].as_str().unwrap_or("message"),
                    message["id"],
                    message["content"].as_str().unwrap_or("")
                ));
            }
            for c in snapshot["compactions"].as_array().into_iter().flatten() {
                out.push_str(&format!(
                    "\n## Compaction summary (boundary {})\n\n{}\n\nMetadata:\n```json\n{}\n```\n",
                    c["last_summarized_message_id"],
                    c["summary"].as_str().unwrap_or(""),
                    serde_json::to_string_pretty(c)?
                ));
            }
            for (title, key) in [
                ("Tool calls and results", "tools"),
                ("Usage records", "usage"),
                ("Usage totals", "usage_totals"),
            ] {
                out.push_str(&format!(
                    "\n## {title}\n\n```json\n{}\n```\n",
                    serde_json::to_string_pretty(&snapshot[key])?
                ));
            }
            Ok(out)
        },
        _ => anyhow::bail!("format must be markdown or json"),
    }
}

pub fn write(p: &Persistence, session: &str, path: &Path, format: &str, force: bool) -> Result<()> {
    anyhow::ensure!(
        force || !path.exists(),
        "{} already exists; use --force to overwrite",
        path.display()
    );
    let secrets = std::env::vars()
        .filter(|(key, _)| sensitive_key(key))
        .map(|(_, value)| value)
        .collect::<Vec<_>>();
    let content = render(p.session_snapshot(session)?, format, &secrets)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent).context("creating atomic export")?;
    temp.write_all(content.as_bytes())?;
    temp.as_file().sync_all()?;
    if force {
        temp.persist(path).map_err(|e| e.error)?;
    } else {
        temp.persist_noclobber(path).map_err(|e| e.error)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persistence::MessageRole;
    #[test]
    fn complete_atomic_export_refuses_overwrite_and_redacts() {
        let p = Persistence::new(":memory:").unwrap();
        p.ensure_session("s", None).unwrap();
        p.insert_message("s", MessageRole::User, "hi password=hunter2")
            .unwrap();
        p.log_tool(
            "s",
            "a",
            "r",
            "read",
            &serde_json::json!({"api_key":"secret"}),
            &serde_json::json!({"reasoning":"private", "result":"ok"}),
            true,
            None,
        )
        .unwrap();
        let snapshot = p.session_snapshot("s").unwrap();
        let text = render(snapshot.clone(), "json", &[]).unwrap();
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("private"));
        assert!(text.contains("ok"));
        assert!(text.contains("usage_totals"));
        assert!(
            render(snapshot, "markdown", &[])
                .unwrap()
                .contains("Tool calls and results")
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.json");
        write(&p, "s", &path, "json", false).unwrap();
        let original = std::fs::read(&path).unwrap();
        assert!(write(&p, "s", &path, "markdown", false).is_err());
        assert_eq!(original, std::fs::read(&path).unwrap());
        write(&p, "s", &path, "markdown", true).unwrap();
    }
}
