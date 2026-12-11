//! Project instructions from `AGENTS.md` files.
//!
//! Instruction files live at `AGENTS.md` and `.agents/AGENTS.md` in the
//! project root and in any directory below it. The root files go into the
//! system prompt of every turn. Files in subdirectories apply only to work in
//! that directory or below it, and are delivered when a tool targets such a
//! directory, once per file version per run. Directories that are not
//! ancestors of the target (siblings) never contribute.

use crate::files::resolve_write_target;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

/// Instruction file names checked in each directory, in load order.
pub const INSTRUCTION_FILES: [&str; 2] = ["AGENTS.md", ".agents/AGENTS.md"];

/// Instructions longer than this are cut so one file cannot exhaust the prompt.
const MAX_INSTRUCTION_BYTES: usize = 32 * 1024;

/// One instruction file and the content that was loaded from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionFile {
    pub path: PathBuf,
    /// Path relative to the project root, used in prompts and listings.
    pub relative: PathBuf,
    /// BLAKE3 hash of the whole file, identifying the version that was loaded.
    pub hash: String,
    pub content: String,
    pub truncated: bool,
}

impl InstructionFile {
    pub fn short_hash(&self) -> &str {
        &self.hash[..self.hash.len().min(12)]
    }
}

/// Directories from `root` down to `dir`, broadest first. Only `root` when
/// `dir` is not inside it.
pub fn applicable_dirs(root: &Path, dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![root.to_path_buf()];
    let Ok(relative) = dir.strip_prefix(root) else {
        return dirs;
    };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        match component {
            Component::Normal(part) => {
                current.push(part);
                dirs.push(current.clone());
            },
            Component::CurDir => {},
            _ => return vec![root.to_path_buf()],
        }
    }
    dirs
}

/// Instruction files that apply to work in `dir`: broader directories first,
/// and within one directory `AGENTS.md` before `.agents/AGENTS.md`.
pub fn discover(root: &Path, dir: &Path) -> Vec<InstructionFile> {
    applicable_dirs(root, dir)
        .iter()
        .flat_map(|d| files_in(root, d))
        .collect()
}

fn files_in(root: &Path, dir: &Path) -> Vec<InstructionFile> {
    INSTRUCTION_FILES
        .iter()
        .filter_map(|name| read_instruction(root, &dir.join(name)))
        .collect()
}

fn read_instruction(root: &Path, path: &Path) -> Option<InstructionFile> {
    if !path.is_file() {
        return None;
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!("Skipping instructions {}: {}", path.display(), err);
            return None;
        },
    };
    let hash = blake3::hash(&bytes).to_hex().to_string();
    let mut content = String::from_utf8_lossy(&bytes).into_owned();
    if content.trim().is_empty() {
        return None;
    }
    let truncated = content.len() > MAX_INSTRUCTION_BYTES;
    if truncated {
        let mut end = MAX_INSTRUCTION_BYTES;
        while !content.is_char_boundary(end) {
            end -= 1;
        }
        content.truncate(end);
    }
    Some(InstructionFile {
        path: path.to_path_buf(),
        relative: path.strip_prefix(root).unwrap_or(path).to_path_buf(),
        hash,
        content,
        truncated,
    })
}

/// Render instruction files as a prompt block that records their provenance.
pub fn render(files: &[InstructionFile], scope: &str) -> String {
    let mut out = format!(
        "<project_instructions scope=\"{scope}\">\nInstructions from AGENTS.md files. Follow them for work in their directories; later (closer) files take precedence over earlier (broader) ones.\n"
    );
    for file in files {
        out.push_str(&format!(
            "<instructions path=\"{}\" blake3=\"{}\">\n{}\n",
            file.relative.display(),
            file.short_hash(),
            file.content.trim_end()
        ));
        if file.truncated {
            out.push_str(&format!(
                "[truncated after {MAX_INSTRUCTION_BYTES} bytes; read the file for the rest]\n"
            ));
        }
        out.push_str("</instructions>\n");
    }
    out.push_str("</project_instructions>");
    out
}

/// The path argument that locates the directory a tool works in.
pub fn tool_target<'a>(tool_name: &str, args: &'a serde_json::Value) -> Option<&'a str> {
    let key = match tool_name {
        "file_read" | "file_write" | "file_edit" | "file_extract" | "grep" | "rg" => "path",
        "search" => "root",
        _ => return None,
    };
    args.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
}

/// Tools that change files and therefore must see new instructions before running.
pub fn is_mutating(tool_name: &str) -> bool {
    matches!(tool_name, "file_write" | "file_edit")
}

/// Instruction tracking for one agent and project.
pub struct ProjectInstructions {
    root: PathBuf,
    /// Nested files delivered during the current run, with the hash delivered.
    delivered: Mutex<HashMap<PathBuf, String>>,
    /// Rendered nested instructions waiting to be added to the prompt.
    pending: Mutex<Vec<String>>,
}

impl ProjectInstructions {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let root = root.canonicalize().unwrap_or(root);
        Self {
            root,
            delivered: Mutex::new(HashMap::new()),
            pending: Mutex::new(Vec::new()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Root instruction files, read fresh so edits apply on the next turn.
    pub fn root_files(&self) -> Vec<InstructionFile> {
        files_in(&self.root, &self.root)
    }

    /// Provenance of scoped files delivered during the most recent run.
    pub fn delivered_provenance(&self) -> std::collections::BTreeMap<PathBuf, String> {
        self.delivered
            .lock()
            .unwrap()
            .iter()
            .map(|(path, hash)| {
                (
                    path.strip_prefix(&self.root).unwrap_or(path).to_path_buf(),
                    hash.clone(),
                )
            })
            .collect()
    }

    /// System prompt section for the root instructions, if any exist.
    pub fn system_prompt_section(&self) -> Option<String> {
        let files = self.root_files();
        (!files.is_empty()).then(|| render(&files, "project root"))
    }

    /// Start a run: nested instructions are delivered again in each run, since
    /// earlier tool results are not part of the next prompt.
    pub fn begin_run(&self) {
        self.delivered.lock().unwrap().clear();
        self.pending.lock().unwrap().clear();
    }

    /// Directory a path argument refers to, when it is inside the project.
    pub fn target_dir(&self, raw: &str) -> Option<PathBuf> {
        let resolved = resolve_write_target(raw, &self.root).ok()?;
        let dir = if resolved.is_dir() {
            resolved
        } else {
            resolved.parent()?.to_path_buf()
        };
        dir.starts_with(&self.root).then_some(dir)
    }

    /// Nested instructions for `dir` that were not yet delivered in this run
    /// at their current version. They are marked delivered.
    pub fn take_new_for_dir(&self, dir: &Path) -> Vec<InstructionFile> {
        let mut delivered = self.delivered.lock().unwrap();
        applicable_dirs(&self.root, dir)
            .iter()
            .skip(1)
            .flat_map(|d| files_in(&self.root, d))
            .filter(|file| {
                if delivered.get(&file.path) == Some(&file.hash) {
                    return false;
                }
                delivered.insert(file.path.clone(), file.hash.clone());
                true
            })
            .collect()
    }

    /// New nested instructions for the directory a tool call targets.
    pub fn take_new_for_tool(
        &self,
        tool_name: &str,
        args: &serde_json::Value,
    ) -> Option<(PathBuf, Vec<InstructionFile>)> {
        let dir = self.target_dir(tool_target(tool_name, args)?)?;
        let files = self.take_new_for_dir(&dir);
        (!files.is_empty()).then_some((dir, files))
    }

    pub fn queue(&self, rendered: String) {
        self.pending.lock().unwrap().push(rendered);
    }

    /// Queued nested instructions, joined for the prompt.
    pub fn take_pending(&self) -> Option<String> {
        let pending = std::mem::take(&mut *self.pending.lock().unwrap());
        (!pending.is_empty()).then(|| pending.join("\n\n"))
    }

    /// Scope label for nested instructions targeting `dir`.
    pub fn scope_label(&self, dir: &Path) -> String {
        dir.strip_prefix(&self.root)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| dir.display().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn project() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join(".agents")).unwrap();
        fs::create_dir_all(root.join("app/api/.agents")).unwrap();
        fs::create_dir_all(root.join("web")).unwrap();
        fs::write(root.join("AGENTS.md"), "root rules").unwrap();
        fs::write(root.join(".agents/AGENTS.md"), "root agents dir rules").unwrap();
        fs::write(root.join("app/AGENTS.md"), "app rules").unwrap();
        fs::write(root.join("app/api/AGENTS.md"), "api rules").unwrap();
        fs::write(
            root.join("app/api/.agents/AGENTS.md"),
            "api agents dir rules",
        )
        .unwrap();
        fs::write(root.join("web/AGENTS.md"), "web rules").unwrap();
        fs::write(root.join("app/api/handler.rs"), "fn main() {}").unwrap();
        (dir, root)
    }

    fn contents(files: &[InstructionFile]) -> Vec<&str> {
        files.iter().map(|f| f.content.as_str()).collect()
    }

    #[test]
    fn nested_precedence_orders_broader_first_and_closer_last() {
        let (_dir, root) = project();
        let files = discover(&root, &root.join("app/api"));
        assert_eq!(
            contents(&files),
            vec![
                "root rules",
                "root agents dir rules",
                "app rules",
                "api rules",
                "api agents dir rules"
            ]
        );
        assert_eq!(
            files[4].relative,
            PathBuf::from("app/api/.agents/AGENTS.md")
        );
        assert_eq!(
            files[0].hash,
            blake3::hash(b"root rules").to_hex().to_string()
        );
    }

    #[test]
    fn both_locations_in_the_same_directory_load_in_order() {
        let (_dir, root) = project();
        let tracker = ProjectInstructions::new(&root);
        assert_eq!(
            contents(&tracker.root_files()),
            vec!["root rules", "root agents dir rules"]
        );
        let section = tracker.system_prompt_section().unwrap();
        let first = section.find("path=\"AGENTS.md\"").unwrap();
        let second = section.find("path=\".agents/AGENTS.md\"").unwrap();
        assert!(first < second);
    }

    #[test]
    fn sibling_directories_do_not_leak() {
        let (_dir, root) = project();
        let tracker = ProjectInstructions::new(&root);
        let (_, files) = tracker
            .take_new_for_tool(
                "file_read",
                &json!({"path": root.join("app/api/handler.rs").to_string_lossy()}),
            )
            .unwrap();
        let loaded = contents(&files);
        assert_eq!(
            loaded,
            vec!["app rules", "api rules", "api agents dir rules"]
        );
        assert!(!loaded.contains(&"web rules"));
        assert!(
            !loaded.contains(&"root rules"),
            "root files are in the system prompt"
        );

        let (_, web) = tracker
            .take_new_for_tool("grep", &json!({"path": root.join("web").to_string_lossy()}))
            .unwrap();
        assert_eq!(contents(&web), vec!["web rules"]);
    }

    #[test]
    fn delivered_once_per_version_and_reloaded_after_change() {
        let (_dir, root) = project();
        let tracker = ProjectInstructions::new(&root);
        let args = json!({"path": root.join("app/api/handler.rs").to_string_lossy()});
        assert!(tracker.take_new_for_tool("file_read", &args).is_some());
        assert!(tracker.take_new_for_tool("file_read", &args).is_none());

        fs::write(root.join("app/api/AGENTS.md"), "api rules v2").unwrap();
        let (_, changed) = tracker.take_new_for_tool("file_edit", &args).unwrap();
        assert_eq!(contents(&changed), vec!["api rules v2"]);

        fs::write(root.join("AGENTS.md"), "root rules v2").unwrap();
        assert!(
            tracker
                .system_prompt_section()
                .unwrap()
                .contains("root rules v2")
        );

        tracker.begin_run();
        let (_, again) = tracker.take_new_for_tool("file_read", &args).unwrap();
        assert_eq!(again.len(), 3);
    }

    #[test]
    fn paths_outside_the_project_and_unrelated_tools_load_nothing() {
        let (_dir, root) = project();
        let tracker = ProjectInstructions::new(&root);
        let outside = tempfile::tempdir().unwrap();
        assert!(
            tracker
                .take_new_for_tool(
                    "file_read",
                    &json!({"path": outside.path().to_string_lossy()})
                )
                .is_none()
        );
        assert!(
            tracker
                .take_new_for_tool("bash", &json!({"path": root.join("app").to_string_lossy()}))
                .is_none()
        );
        assert!(
            tracker
                .take_new_for_tool("file_read", &json!({"path": root.to_string_lossy()}))
                .is_none()
        );
    }

    #[test]
    fn new_files_below_a_new_directory_are_found() {
        let (_dir, root) = project();
        let tracker = ProjectInstructions::new(&root);
        let dir = tracker
            .target_dir(&root.join("app/new/mod.rs").to_string_lossy())
            .unwrap();
        assert_eq!(dir, root.join("app/new"));
        assert_eq!(contents(&tracker.take_new_for_dir(&dir)), vec!["app rules"]);
    }
}
