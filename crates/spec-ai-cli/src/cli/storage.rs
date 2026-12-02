//! `spec-ai storage` subcommands.

use anyhow::Result;
use spec_ai_config::config::AppConfig;
use spec_ai_config::persistence::storage::{
    ResetStatus, StorageLayout, execute_storage_reset, plan_storage_reset,
};
use std::path::PathBuf;

use super::StorageCommands;

pub fn run_storage_command(config_path: Option<PathBuf>, command: StorageCommands) -> Result<i32> {
    match command {
        StorageCommands::Reset { yes, paths } => {
            let config = match &config_path {
                Some(path) => AppConfig::load_from_file(path)?,
                None => AppConfig::load()?,
            };
            let layout = StorageLayout::from_config(&config.database)?;
            let report = storage_reset(&layout, &paths, yes)?;
            print!("{}", report.text);
            Ok(report.exit_code)
        },
    }
}

pub struct ResetReport {
    pub text: String,
    pub exit_code: i32,
}

/// Plan (and with `yes`, perform) the reset of old single-file databases.
pub fn storage_reset(layout: &StorageLayout, extra: &[PathBuf], yes: bool) -> Result<ResetReport> {
    let plan = plan_storage_reset(layout, extra);
    let mut text = String::new();
    if plan.is_empty() {
        text.push_str("No spec-ai database files were found at the known locations.\n");
        return Ok(ResetReport { text, exit_code: 0 });
    }
    let deletable = plan
        .iter()
        .filter(|c| c.status == ResetStatus::Delete)
        .count();
    for candidate in &plan {
        let (label, why) = match &candidate.status {
            ResetStatus::Delete => (if yes { "delete" } else { "would delete" }, String::new()),
            ResetStatus::InUse => ("keep", " (open in another process)".to_string()),
            ResetStatus::Skip(why) => ("keep", format!(" ({why})")),
        };
        text.push_str(&format!("{label}: {}{why}\n", candidate.path.display()));
        if candidate.status == ResetStatus::Delete
            && let Some(wal) = &candidate.wal
        {
            text.push_str(&format!("{label}: {}\n", wal.display()));
        }
    }
    let in_use = plan.iter().any(|c| c.status == ResetStatus::InUse);
    if deletable == 0 {
        text.push_str("Nothing to delete.\n");
        return Ok(ResetReport {
            text,
            exit_code: i32::from(in_use),
        });
    }
    if !yes {
        text.push_str(
            "\nOld conversation history is not migrated. Run `spec-ai storage reset --yes` to delete the files above.\n",
        );
        return Ok(ResetReport { text, exit_code: 0 });
    }
    match execute_storage_reset(layout, &plan) {
        Ok(removed) => {
            text.push_str(&format!("Deleted {} file(s).\n", removed.len()));
            Ok(ResetReport {
                text,
                exit_code: i32::from(in_use),
            })
        },
        Err(e) => {
            text.push_str(&format!("Stopped: {e:#}\n"));
            Ok(ResetReport { text, exit_code: 1 })
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_db(path: &std::path::Path) {
        let p = spec_ai_config::persistence::Persistence::new(path).unwrap();
        p.checkpoint().unwrap();
    }

    #[test]
    fn reset_lists_first_and_deletes_only_with_yes() {
        let dir = tempfile::tempdir().unwrap();
        let layout = StorageLayout::new(dir.path().join("sessions.duckdb")).unwrap();
        let old = dir.path().join("old.db");
        legacy_db(&old);

        let dry = storage_reset(&layout, std::slice::from_ref(&old), false).unwrap();
        assert!(dry.text.contains("would delete"), "{}", dry.text);
        assert!(dry.text.contains("--yes"));
        assert!(old.exists());

        let done = storage_reset(&layout, std::slice::from_ref(&old), true).unwrap();
        assert_eq!(done.exit_code, 0, "{}", done.text);
        assert!(done.text.contains("Deleted"));
        assert!(!old.exists());
    }
}
