//! Agent Skills (https://agentskills.io) discovery.
//!
//! A skill is a directory with a `SKILL.md` file. The file normally starts
//! with YAML frontmatter that must define `name` and `description`; files
//! without frontmatter fall back to the first `# Heading` and the paragraph
//! after it. Only metadata is read while scanning; the body is read when the
//! skill is activated.

use serde::{Deserialize, Serialize};
use spec_ai_config::config::SkillsConfig;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Project-local skills directory, relative to the project root.
pub const PROJECT_SKILLS_DIR: &str = ".agents/skills";

/// Metadata for an Agent Skill
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub compatibility: Option<String>,
    /// Tools the skill expects to use (`allowed-tools`); informational only.
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// A `SKILL.md` file that was skipped, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillWarning {
    pub path: PathBuf,
    pub message: String,
}

impl std::fmt::Display for SkillWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.path.display(), self.message)
    }
}

/// Skills found by a scan and the files that could not be used.
#[derive(Debug, Clone, Default)]
pub struct SkillScan {
    pub skills: Vec<SkillMetadata>,
    pub warnings: Vec<SkillWarning>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    license: Option<String>,
    compatibility: Option<String>,
    allowed_tools: Option<AllowedTools>,
    #[serde(default)]
    metadata: BTreeMap<String, serde_yaml::Value>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AllowedTools {
    List(Vec<String>),
    Text(String),
}

impl AllowedTools {
    fn into_vec(self) -> Vec<String> {
        match self {
            AllowedTools::List(list) => list,
            AllowedTools::Text(text) => text.split_whitespace().map(str::to_string).collect(),
        }
    }
}

/// Split `---` YAML frontmatter from the Markdown body. `Ok(None)` means the
/// file has no frontmatter.
fn split_frontmatter(content: &str) -> Result<Option<(&str, &str)>, String> {
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next() else {
        return Ok(None);
    };
    if first.trim_end() != "---" {
        return Ok(None);
    }
    let mut offset = first.len();
    for line in lines {
        if line.trim_end() == "---" {
            return Ok(Some((
                &text[first.len()..offset],
                &text[offset + line.len()..],
            )));
        }
        offset += line.len();
    }
    Err("frontmatter starts with '---' but has no closing '---' line".to_string())
}

/// The instructions of a skill file: its content without frontmatter.
pub fn skill_body(content: &str) -> &str {
    match split_frontmatter(content) {
        Ok(Some((_, body))) => body.trim_start_matches(['\r', '\n']),
        _ => content,
    }
}

/// Read the body of a skill for activation.
pub fn read_skill_body(path: &Path) -> std::io::Result<String> {
    let content = std::fs::read_to_string(path)?;
    Ok(skill_body(&content).to_string())
}

fn yaml_to_string(value: serde_yaml::Value) -> String {
    match value {
        serde_yaml::Value::String(s) => s,
        other => serde_yaml::to_string(&other)
            .map(|s| s.trim().to_string())
            .unwrap_or_default(),
    }
}

fn required(value: Option<String>, field: &str) -> Result<String, String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("frontmatter is missing a non-empty '{field}'"))
}

/// Parse the metadata of one `SKILL.md`.
pub fn parse_skill(path: &Path, content: &str) -> Result<SkillMetadata, String> {
    match split_frontmatter(content)? {
        Some((yaml, _)) => {
            let front: Frontmatter =
                serde_yaml::from_str(yaml).map_err(|e| format!("invalid YAML frontmatter: {e}"))?;
            Ok(SkillMetadata {
                name: required(front.name, "name")?,
                description: required(front.description, "description")?,
                path: path.to_path_buf(),
                license: front.license,
                compatibility: front.compatibility,
                allowed_tools: front
                    .allowed_tools
                    .map(AllowedTools::into_vec)
                    .unwrap_or_default(),
                metadata: front
                    .metadata
                    .into_iter()
                    .map(|(k, v)| (k, yaml_to_string(v)))
                    .collect(),
            })
        },
        None => Ok(parse_markdown_skill(path, content)),
    }
}

/// Fallback for files without frontmatter: first H1 and the paragraph after it.
fn parse_markdown_skill(path: &Path, content: &str) -> SkillMetadata {
    let mut name = String::new();
    let mut paragraph: Vec<&str> = Vec::new();
    for line in content.lines().map(str::trim) {
        if name.is_empty() {
            if let Some(heading) = line.strip_prefix("# ") {
                name = heading.trim().to_string();
            }
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            if paragraph.is_empty() {
                continue;
            }
            break;
        }
        paragraph.push(line);
    }
    if name.is_empty() {
        name = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("unknown-skill")
            .to_string();
    }
    SkillMetadata {
        name,
        description: paragraph.join(" "),
        path: path.to_path_buf(),
        license: None,
        compatibility: None,
        allowed_tools: Vec::new(),
        metadata: BTreeMap::new(),
    }
}

/// Configured skills directories, followed by the project's `.agents/skills`
/// when enabled.
pub fn effective_skills_dirs(config: &SkillsConfig, project_root: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = config.skills_dirs.clone();
    if config.project_skills
        && let Some(root) = project_root
    {
        let project = root.join(PROJECT_SKILLS_DIR);
        if !dirs.contains(&project) {
            dirs.push(project);
        }
    }
    dirs
}

/// Scanner for finding Agent Skills in the filesystem
pub struct SkillScanner {
    search_dirs: Vec<PathBuf>,
}

impl SkillScanner {
    pub fn new(search_dirs: Vec<PathBuf>) -> Self {
        Self { search_dirs }
    }

    /// Scan all configured directories for SKILL.md files, logging skipped files.
    pub fn scan(&self) -> Vec<SkillMetadata> {
        let scan = self.scan_with_warnings();
        for warning in &scan.warnings {
            tracing::warn!("Skipping skill {}", warning);
        }
        scan.skills
    }

    /// Scan all directories. When two skills share a name the one found first
    /// (earlier directory) is kept.
    pub fn scan_with_warnings(&self) -> SkillScan {
        let mut scan = SkillScan::default();
        let mut seen: HashMap<String, PathBuf> = HashMap::new();

        for dir in &self.search_dirs {
            let expanded_dir = spec_ai_plugin::expand_tilde(dir);
            if !expanded_dir.exists() {
                continue;
            }

            let mut entries: Vec<PathBuf> = WalkDir::new(expanded_dir)
                .max_depth(3) // Skills should be reasonably shallow
                .into_iter()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name() == "SKILL.md")
                .map(|e| e.into_path())
                .collect();
            entries.sort();

            for path in entries {
                let parsed = std::fs::read_to_string(&path)
                    .map_err(|e| format!("cannot read file: {e}"))
                    .and_then(|content| parse_skill(&path, &content));
                let skill = match parsed {
                    Ok(skill) => skill,
                    Err(message) => {
                        scan.warnings.push(SkillWarning { path, message });
                        continue;
                    },
                };
                if let Some(first) = seen.get(&skill.name) {
                    let message = format!(
                        "duplicate skill name '{}' (already loaded from {})",
                        skill.name,
                        first.display()
                    );
                    scan.warnings.push(SkillWarning { path, message });
                    continue;
                }
                seen.insert(skill.name.clone(), skill.path.clone());
                scan.skills.push(skill);
            }
        }

        scan
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_skill(root: &Path, dir: &str, content: &str) -> PathBuf {
        let path = root.join(dir).join("SKILL.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn frontmatter_with_multiline_description_and_metadata() {
        let content = "---\nname: pdf-tools\ndescription: >\n  Extract text from PDFs.\n  Use when the user mentions PDF files.\nlicense: MIT\nallowed-tools: file_read grep\nmetadata:\n  author: example\n  version: 1.2\n---\n# PDF tools\n\nBody text.\n";
        let skill = parse_skill(Path::new("/s/pdf/SKILL.md"), content).unwrap();
        assert_eq!(skill.name, "pdf-tools");
        assert_eq!(
            skill.description,
            "Extract text from PDFs. Use when the user mentions PDF files."
        );
        assert_eq!(skill.license.as_deref(), Some("MIT"));
        assert_eq!(skill.allowed_tools, vec!["file_read", "grep"]);
        assert_eq!(skill.metadata["author"], "example");
        assert_eq!(skill.metadata["version"], "1.2");
        assert_eq!(skill_body(content), "# PDF tools\n\nBody text.\n");

        let literal = "---\nname: x\ndescription: |\n  line one\n  line two\nallowed-tools: [a, b]\n---\nbody";
        let skill = parse_skill(Path::new("/s/x/SKILL.md"), literal).unwrap();
        assert_eq!(skill.description, "line one\nline two");
        assert_eq!(skill.allowed_tools, vec!["a", "b"]);
        assert_eq!(skill_body(literal), "body");
    }

    #[test]
    fn malformed_frontmatter_is_rejected_with_a_reason() {
        let path = Path::new("/s/bad/SKILL.md");
        let bad_yaml =
            parse_skill(path, "---\nname: [unclosed\ndescription: x\n---\n").unwrap_err();
        assert!(bad_yaml.contains("invalid YAML"), "{bad_yaml}");
        let no_name = parse_skill(path, "---\ndescription: does things\n---\n").unwrap_err();
        assert!(no_name.contains("'name'"), "{no_name}");
        let blank = parse_skill(path, "---\nname: x\ndescription: '  '\n---\n").unwrap_err();
        assert!(blank.contains("'description'"), "{blank}");
        let unclosed = parse_skill(path, "---\nname: x\ndescription: y\n").unwrap_err();
        assert!(unclosed.contains("closing"), "{unclosed}");
        let wrong_type = parse_skill(path, "---\nname: x\ndescription: [1, 2]\n---\n").unwrap_err();
        assert!(wrong_type.contains("invalid YAML"), "{wrong_type}");
    }

    #[test]
    fn markdown_without_frontmatter_uses_heading_and_paragraph() {
        let skill = parse_skill(
            Path::new("/s/legacy/SKILL.md"),
            "# Legacy Skill\n\nFirst line of the summary\ncontinues here.\n\nMore detail.\n",
        )
        .unwrap();
        assert_eq!(skill.name, "Legacy Skill");
        assert_eq!(
            skill.description,
            "First line of the summary continues here."
        );
        let unnamed = parse_skill(Path::new("/s/folder-name/SKILL.md"), "Just text\n").unwrap();
        assert_eq!(unnamed.name, "folder-name");
        assert_eq!(skill_body("# Legacy\n\nbody"), "# Legacy\n\nbody");
    }

    #[test]
    fn scan_skips_invalid_files_and_duplicates_with_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        write_skill(
            &first,
            "good",
            "---\nname: good\ndescription: works\n---\nbody",
        );
        let bad = write_skill(&first, "bad", "---\nname: bad\n---\nbody");
        write_skill(
            &second,
            "dupe",
            "---\nname: good\ndescription: shadowed\n---\n",
        );
        write_skill(&second, "legacy", "# Legacy\n\nOld style.\n");

        let scan = SkillScanner::new(vec![first, second]).scan_with_warnings();
        let names: Vec<_> = scan.skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["good", "Legacy"]);
        assert_eq!(scan.skills[0].description, "works");
        assert_eq!(scan.warnings.len(), 2);
        assert!(scan.warnings.iter().any(|w| w.path == bad));
        assert!(
            scan.warnings
                .iter()
                .any(|w| w.message.contains("duplicate skill name 'good'"))
        );
    }

    #[test]
    fn project_skills_dir_is_added_when_enabled() {
        let mut config = SkillsConfig::default();
        let root = Path::new("/repo");
        let dirs = effective_skills_dirs(&config, Some(root));
        assert_eq!(dirs.last().unwrap(), &root.join(".agents/skills"));
        assert_eq!(dirs.len(), config.skills_dirs.len() + 1);
        config.project_skills = false;
        assert_eq!(
            effective_skills_dirs(&config, Some(root)),
            config.skills_dirs
        );
        assert_eq!(
            effective_skills_dirs(&SkillsConfig::default(), None).len(),
            1
        );
    }
}
