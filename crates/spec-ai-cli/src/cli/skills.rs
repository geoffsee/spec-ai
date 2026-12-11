use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};

pub struct BundledSkill {
    pub name: &'static str,
    pub content: &'static str,
}

pub const BUNDLED_SKILLS: &[BundledSkill] = &[
    BundledSkill {
        name: "spec-ai",
        content: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../utilities/skills/spec-ai/SKILL.md"
        )),
    },
    BundledSkill {
        name: "spec-ai-a2a",
        content: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../utilities/skills/spec-ai-a2a/SKILL.md"
        )),
    },
    BundledSkill {
        name: "spec-ai-a2a-coding",
        content: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../utilities/skills/spec-ai-a2a-coding/SKILL.md"
        )),
    },
    BundledSkill {
        name: "spec-ai-config",
        content: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../utilities/skills/spec-ai-config/SKILL.md"
        )),
    },
    BundledSkill {
        name: "spec-ai-monitor",
        content: include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../utilities/skills/spec-ai-monitor/SKILL.md"
        )),
    },
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct InstallReport {
    pub target_dir: PathBuf,
    pub installed: Vec<&'static str>,
    pub updated: Vec<&'static str>,
    pub unchanged: Vec<&'static str>,
    pub skipped: Vec<&'static str>,
}

fn home_dir() -> Result<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return Ok(PathBuf::from(home));
    }
    #[cfg(windows)]
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|h| !h.is_empty()) {
        return Ok(PathBuf::from(profile));
    }
    bail!("could not determine home directory (HOME is not set)")
}

pub fn resolve_skills_dir(global: bool, project: Option<PathBuf>) -> Result<PathBuf> {
    let base = if global {
        home_dir()?
    } else if let Some(dir) = project {
        dir
    } else {
        std::env::current_dir().context("failed to determine current working directory")?
    };
    Ok(base.join(".agents").join("skills"))
}

pub fn install_skills_to(target_dir: &Path, force: bool) -> Result<InstallReport> {
    fs::create_dir_all(target_dir)
        .with_context(|| format!("failed to create skills directory {}", target_dir.display()))?;

    let mut report = InstallReport {
        target_dir: target_dir.to_path_buf(),
        ..Default::default()
    };

    for skill in BUNDLED_SKILLS {
        let skill_dir = target_dir.join(skill.name);
        let skill_path = skill_dir.join("SKILL.md");

        if skill_path.exists() {
            let existing = fs::read_to_string(&skill_path)
                .with_context(|| format!("failed to read {}", skill_path.display()))?;
            if existing == skill.content {
                report.unchanged.push(skill.name);
                continue;
            }
            if !force {
                report.skipped.push(skill.name);
                continue;
            }
            fs::write(&skill_path, skill.content)
                .with_context(|| format!("failed to overwrite {}", skill_path.display()))?;
            report.updated.push(skill.name);
        } else {
            fs::create_dir_all(&skill_dir)
                .with_context(|| format!("failed to create {}", skill_dir.display()))?;
            fs::write(&skill_path, skill.content)
                .with_context(|| format!("failed to write {}", skill_path.display()))?;
            report.installed.push(skill.name);
        }
    }

    Ok(report)
}

pub fn run_install_skills(global: bool, project: Option<PathBuf>, force: bool) -> Result<()> {
    let target_dir = resolve_skills_dir(global, project)?;
    let report = install_skills_to(&target_dir, force)?;

    println!("Skills directory: {}", report.target_dir.display());
    for name in &report.installed {
        println!("  installed  {name}");
    }
    for name in &report.updated {
        println!("  updated    {name}");
    }
    for name in &report.unchanged {
        println!("  up-to-date {name}");
    }
    for name in &report.skipped {
        println!("  skipped    {name} (modified; pass --force to overwrite)");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_all_bundled_skills_into_project_dir() {
        let dir = tempfile::tempdir().unwrap();
        let target = resolve_skills_dir(false, Some(dir.path().to_path_buf())).unwrap();
        assert_eq!(target, dir.path().join(".agents").join("skills"));

        let report = install_skills_to(&target, false).unwrap();
        assert_eq!(report.installed.len(), BUNDLED_SKILLS.len());
        assert!(report.updated.is_empty());
        assert!(report.unchanged.is_empty());
        assert!(report.skipped.is_empty());

        for skill in BUNDLED_SKILLS {
            let path = target.join(skill.name).join("SKILL.md");
            assert_eq!(fs::read_to_string(&path).unwrap(), skill.content);
        }

        // Second run without edits reports all unchanged.
        let second = install_skills_to(&target, false).unwrap();
        assert!(second.installed.is_empty());
        assert_eq!(second.unchanged.len(), BUNDLED_SKILLS.len());
    }

    #[test]
    fn preserves_modified_skills_unless_force_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join(".agents").join("skills");
        install_skills_to(&target, false).unwrap();

        let edited = target.join("spec-ai").join("SKILL.md");
        fs::write(&edited, "custom local edits").unwrap();

        let skipped = install_skills_to(&target, false).unwrap();
        assert_eq!(skipped.skipped, vec!["spec-ai"]);
        assert_eq!(fs::read_to_string(&edited).unwrap(), "custom local edits");

        let forced = install_skills_to(&target, true).unwrap();
        assert_eq!(forced.updated, vec!["spec-ai"]);
        assert_eq!(
            fs::read_to_string(&edited).unwrap(),
            BUNDLED_SKILLS[0].content
        );
    }

    #[test]
    fn resolve_global_uses_home_agents_skills() {
        let target = resolve_skills_dir(true, None).unwrap();
        assert!(target.ends_with(Path::new(".agents").join("skills")));
    }
}
