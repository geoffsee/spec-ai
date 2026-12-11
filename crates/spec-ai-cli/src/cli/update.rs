use anyhow::{Context, Result};
use self_update::VersionStatus;
use self_update::backends::github::{AsyncUpdate, Update};
use self_update::update::AsyncReleaseUpdate;

const REPO_OWNER: &str = "geoffsee";
const REPO_NAME: &str = "spec-ai";
const BIN_NAME: &str = "spec-ai";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn normalize_tag(version: &str) -> String {
    let trimmed = version.trim();
    if trimmed.starts_with('v') {
        trimmed.to_string()
    } else {
        format!("v{trimmed}")
    }
}

fn github_token() -> Option<String> {
    std::env::var("GITHUB_TOKEN")
        .ok()
        .or_else(|| std::env::var("GH_TOKEN").ok())
        .filter(|t| !t.trim().is_empty())
}

fn configure_updater(
    version: Option<&str>,
    yes: bool,
) -> self_update::backends::github::UpdateBuilder {
    let mut builder = Update::configure();
    builder
        .repo_owner(REPO_OWNER)
        .repo_name(REPO_NAME)
        .bin_name(BIN_NAME)
        .bin_path_in_archive(BIN_NAME)
        .current_version(CURRENT_VERSION)
        .show_download_progress(true)
        .no_confirm(yes);

    if let Some(token) = github_token() {
        builder.auth_token(&token);
    }
    if let Some(ver) = version {
        builder.release_tag(normalize_tag(ver));
    }

    builder
}

fn build_updater(version: Option<&str>, yes: bool) -> Result<AsyncUpdate> {
    configure_updater(version, yes)
        .build_async()
        .context("failed to configure self-updater")
}

pub async fn run_update(check: bool, version: Option<String>, yes: bool) -> Result<()> {
    let updater = build_updater(version.as_deref(), yes)?;

    if check {
        let releases = updater
            .get_latest_release_async()
            .await
            .context("failed to fetch latest release from GitHub")?;
        if let Some(latest) = releases.into_iter().next() {
            if self_update::version::bump_is_greater(CURRENT_VERSION, latest.version())? {
                println!(
                    "Update available: v{} -> v{} (run `spec-ai update` to install)",
                    CURRENT_VERSION,
                    latest.version()
                );
            } else {
                println!("spec-ai v{CURRENT_VERSION} is already up to date.");
            }
        } else {
            println!("No releases found for {REPO_OWNER}/{REPO_NAME}.");
        }
        return Ok(());
    }

    let status = updater
        .update_async()
        .await
        .context("failed to update spec-ai")?;
    match status {
        VersionStatus::UpToDate(v) => println!("spec-ai v{v} is already up to date."),
        VersionStatus::Updated(v) => println!("Updated spec-ai to v{v}."),
        other => println!("spec-ai update status: {other:?}"),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_version_tags() {
        assert_eq!(normalize_tag("0.8.5"), "v0.8.5");
        assert_eq!(normalize_tag("v0.8.5"), "v0.8.5");
        assert_eq!(normalize_tag(" 0.9.0-rc.1 "), "v0.9.0-rc.1");
    }

    #[test]
    fn updater_configures_cleanly() {
        use self_update::update::UpdateConfig;

        let updater = configure_updater(None, true).build().unwrap();
        assert_eq!(updater.current_version(), CURRENT_VERSION);
        assert_eq!(updater.bin_name(), BIN_NAME);

        let pinned = configure_updater(Some("0.8.5"), true).build().unwrap();
        assert_eq!(pinned.release_tag(), Some("v0.8.5"));

        // Async variant also builds cleanly.
        assert!(build_updater(Some("0.8.5"), true).is_ok());
    }
}
