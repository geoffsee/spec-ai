use crate::tools::{Tool, ToolResult};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

/// Maximum output size in bytes to prevent context overflow
const MAX_OUTPUT_BYTES: usize = 100 * 1024; // 100 KiB
/// Maximum single file size read by the built-in fallback search (2 MiB)
const FALLBACK_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Deserialize)]
struct RgArgs {
    /// Pattern to search for (required unless `files` is `true`)
    #[serde(default)]
    pattern: String,
    /// List matching file paths only (`rg --files`) without searching contents
    #[serde(default)]
    files: bool,
    /// File or directory to search in
    path: Option<String>,
    /// Glob pattern to filter files (e.g., "*.rs")
    #[serde(default)]
    glob: Option<String>,
    /// File type to search (e.g., "rust", "py", "js")
    #[serde(rename = "type")]
    #[serde(default)]
    file_type: Option<String>,
    /// Case insensitive search
    #[serde(default)]
    case_insensitive: bool,
    /// Match whole words only
    #[serde(default)]
    word_regexp: bool,
    /// Treat pattern as literal string (not regex)
    #[serde(default)]
    fixed_strings: bool,
    /// Lines of context before and after match
    #[serde(default)]
    context: Option<usize>,
    /// Lines of context before match
    #[serde(default)]
    before_context: Option<usize>,
    /// Lines of context after match
    #[serde(default)]
    after_context: Option<usize>,
    /// Max matches per file
    #[serde(default)]
    max_count: Option<usize>,
    /// Search hidden files
    #[serde(default)]
    hidden: bool,
    /// Don't respect .gitignore
    #[serde(default)]
    no_ignore: bool,
    /// Multiline mode
    #[serde(default)]
    multiline: bool,
}

#[derive(Debug, Serialize)]
struct RgResponse {
    success: bool,
    output: String,
    truncated: bool,
    match_count: usize,
}

/// Tool that wraps the external `rg` (ripgrep) binary, falling back to a
/// built-in regex/walkdir search when `rg` is not installed on `PATH`.
pub struct RgTool {
    root: PathBuf,
    program: String,
}

impl RgTool {
    pub fn new() -> Self {
        let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            root,
            program: "rg".to_string(),
        }
    }

    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = root.into();
        self
    }

    #[cfg(test)]
    fn with_program(mut self, program: impl Into<String>) -> Self {
        self.program = program.into();
        self
    }

    fn resolve_path(&self, override_path: &Option<String>) -> PathBuf {
        override_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.root.clone())
    }

    fn build_command(&self, args: &RgArgs) -> Command {
        let mut cmd = Command::new(&self.program);

        cmd.arg("--color=never"); // No ANSI colors

        if args.files {
            cmd.arg("--files");
            if let Some(ref glob) = args.glob {
                cmd.arg("-g").arg(glob);
            }
            if let Some(ref file_type) = args.file_type {
                cmd.arg("-t").arg(file_type);
            }
            if args.hidden {
                cmd.arg("--hidden");
            }
            if args.no_ignore {
                cmd.arg("--no-ignore");
            }
            let search_path = self.resolve_path(&args.path);
            cmd.arg(&search_path);
            return cmd;
        }

        // Always use these flags for consistent content-search output
        cmd.arg("--line-number"); // Show line numbers
        cmd.arg("--with-filename"); // Always show filename

        // Pattern matching options
        if args.case_insensitive {
            cmd.arg("-i");
        }
        if args.word_regexp {
            cmd.arg("-w");
        }
        if args.fixed_strings {
            cmd.arg("-F");
        }
        if args.multiline {
            cmd.arg("-U");
        }

        // Context options
        if let Some(ctx) = args.context {
            cmd.arg("-C").arg(ctx.to_string());
        } else {
            if let Some(before) = args.before_context {
                cmd.arg("-B").arg(before.to_string());
            }
            if let Some(after) = args.after_context {
                cmd.arg("-A").arg(after.to_string());
            }
        }

        // File filtering
        if let Some(ref glob) = args.glob {
            cmd.arg("-g").arg(glob);
        }
        if let Some(ref file_type) = args.file_type {
            cmd.arg("-t").arg(file_type);
        }

        // Max matches per file
        if let Some(max) = args.max_count {
            cmd.arg("-m").arg(max.to_string());
        }

        // Hidden and ignore options
        if args.hidden {
            cmd.arg("--hidden");
        }
        if args.no_ignore {
            cmd.arg("--no-ignore");
        }

        // The pattern
        cmd.arg(&args.pattern);

        // The search path
        let search_path = self.resolve_path(&args.path);
        cmd.arg(&search_path);

        cmd
    }
}

impl Default for RgTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for RgTool {
    fn name(&self) -> &str {
        "rg"
    }

    fn is_read_only(&self, _args: &Value) -> bool {
        true
    }

    fn description(&self) -> &str {
        "Search files with ripgrep or list files (files=true). Returns path:line:match."
    }

    fn parameters(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Regex (or literal with fixed_strings). Required unless files=true."
                },
                "files": {
                    "type": "boolean",
                    "description": "List matching file paths only."
                },
                "path": {
                    "type": "string",
                    "description": "File or dir (default: workspace root)."
                },
                "glob": {
                    "type": "string",
                    "description": "Glob filter (e.g. '*.rs')."
                },
                "type": {
                    "type": "string",
                    "description": "File type (e.g. 'rust', 'py', 'ts')."
                },
                "case_insensitive": {
                    "type": "boolean",
                    "description": "Ignore case (-i)."
                },
                "word_regexp": {
                    "type": "boolean",
                    "description": "Whole words (-w)."
                },
                "fixed_strings": {
                    "type": "boolean",
                    "description": "Literal match (-F)."
                },
                "context": {
                    "type": "integer",
                    "description": "Context lines (-C)."
                },
                "before_context": {
                    "type": "integer",
                    "description": "Lines before (-B)."
                },
                "after_context": {
                    "type": "integer",
                    "description": "Lines after (-A)."
                },
                "max_count": {
                    "type": "integer",
                    "description": "Max matches/file (-m)."
                },
                "hidden": {
                    "type": "boolean",
                    "description": "Include hidden files."
                },
                "no_ignore": {
                    "type": "boolean",
                    "description": "Ignore .gitignore."
                },
                "multiline": {
                    "type": "boolean",
                    "description": "Multiline (-U)."
                }
            }
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        let args: RgArgs = serde_json::from_value(args).context("Failed to parse rg arguments")?;

        if !args.files && args.pattern.trim().is_empty() {
            return Err(anyhow!(
                "rg 'pattern' cannot be empty unless 'files: true' is set to list file paths"
            ));
        }

        let search_path = self.resolve_path(&args.path);
        if !search_path.exists() {
            return Err(anyhow!(
                "Search path {} does not exist",
                search_path.display()
            ));
        }

        let mut cmd = self.build_command(&args);

        let (result_output, match_count) = match cmd.output() {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);

                // rg exits with code 1 when no matches found (not an error)
                // rg exits with code 2 for actual errors
                if !output.status.success() && output.status.code() == Some(2) {
                    return Err(anyhow!("rg error: {}", stderr));
                }

                let raw = stdout.to_string();
                let count = if args.files {
                    raw.lines().filter(|line| !line.trim().is_empty()).count()
                } else {
                    raw.lines()
                        .filter(|line| {
                            // Context lines use file:line-, match lines use file:line:
                            line.contains(':') && !line.starts_with("--")
                        })
                        .count()
                };
                (raw, count)
            },
            Err(err) if err.kind() == ErrorKind::NotFound => {
                tracing::debug!(
                    program = %self.program,
                    "rg binary not found on PATH; falling back to built-in regex search"
                );
                fallback_search(&args, &search_path)?
            },
            Err(err) => {
                return Err(err).context(
                    "Failed to execute 'rg' command. Is ripgrep installed? Install with: brew install ripgrep (macOS), apt install ripgrep (Debian/Ubuntu), or cargo install ripgrep",
                );
            },
        };

        let mut result_output = result_output;
        let mut truncated = false;

        // Truncate if too large
        if result_output.len() > MAX_OUTPUT_BYTES {
            result_output.truncate(MAX_OUTPUT_BYTES);
            // Try to truncate at a line boundary
            if let Some(last_newline) = result_output.rfind('\n') {
                result_output.truncate(last_newline);
            }
            result_output.push_str("\n... [output truncated]");
            truncated = true;
        }

        if result_output.is_empty() {
            result_output = "No matches found.".to_string();
        }

        let response = RgResponse {
            success: true,
            output: result_output,
            truncated,
            match_count,
        };

        Ok(ToolResult::success(
            serde_json::to_string(&response).context("Failed to serialize rg results")?,
        ))
    }
}

fn build_fallback_regex(args: &RgArgs) -> Result<Regex> {
    let base = if args.fixed_strings {
        regex::escape(&args.pattern)
    } else {
        args.pattern.clone()
    };
    let pattern = if args.word_regexp {
        format!(r"\b(?:{base})\b")
    } else {
        base
    };
    RegexBuilder::new(&pattern)
        .case_insensitive(args.case_insensitive)
        .multi_line(args.multiline)
        .dot_matches_new_line(args.multiline)
        .build()
        .map_err(|err| {
            anyhow!(
                "Invalid regex pattern '{}' for rg: {}. Hint: escape regex metacharacters or set fixed_strings=true for literal search.",
                args.pattern,
                err
            )
        })
}

fn glob_to_regex(glob: &str) -> Result<(bool, Regex)> {
    let (negated, pat) = match glob.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, glob),
    };
    let mut regex = String::with_capacity(pat.len() * 2 + 2);
    regex.push('^');
    let mut chars = pat.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' => {
                if chars.peek() == Some(&'*') {
                    chars.next();
                    if chars.peek() == Some(&'/') {
                        chars.next();
                        regex.push_str("(?:.*/)?");
                    } else {
                        regex.push_str(".*");
                    }
                } else {
                    regex.push_str("[^/]*");
                }
            },
            '?' => regex.push_str("[^/]"),
            '{' => {
                regex.push_str("(?:");
                for inner in chars.by_ref() {
                    match inner {
                        '}' => break,
                        ',' => regex.push('|'),
                        '.' | '+' | '^' | '$' | '(' | ')' | '|' | '\\' => {
                            regex.push('\\');
                            regex.push(inner);
                        },
                        other => regex.push(other),
                    }
                }
                regex.push(')');
            },
            '[' => {
                regex.push('[');
                for inner in chars.by_ref() {
                    regex.push(inner);
                    if inner == ']' {
                        break;
                    }
                }
            },
            '.' | '+' | '^' | '$' | '(' | ')' | '|' | '\\' => {
                regex.push('\\');
                regex.push(c);
            },
            other => regex.push(other),
        }
    }
    regex.push('$');
    let compiled = Regex::new(&regex).context("Failed to compile glob pattern")?;
    Ok((negated, compiled))
}

fn matches_file_type(path: &Path, file_type: &str) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    let ext = ext.to_ascii_lowercase();
    match file_type.to_ascii_lowercase().as_str() {
        "rust" | "rs" => ext == "rs",
        "py" | "python" => matches!(ext.as_str(), "py" | "pyi"),
        "js" | "javascript" => matches!(ext.as_str(), "js" | "jsx" | "mjs" | "cjs"),
        "ts" | "typescript" => matches!(ext.as_str(), "ts" | "tsx" | "mts" | "cts"),
        "go" => ext == "go",
        "java" => ext == "java",
        "c" => matches!(ext.as_str(), "c" | "h"),
        "cpp" | "cxx" => matches!(ext.as_str(), "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx"),
        "json" => ext == "json",
        "toml" => ext == "toml",
        "yaml" | "yml" => matches!(ext.as_str(), "yaml" | "yml"),
        "md" | "markdown" => matches!(ext.as_str(), "md" | "markdown"),
        "sh" | "bash" => matches!(ext.as_str(), "sh" | "bash" | "zsh"),
        "html" => matches!(ext.as_str(), "html" | "htm"),
        "css" => ext == "css",
        "sql" => ext == "sql",
        "xml" => ext == "xml",
        "rb" | "ruby" => ext == "rb",
        other => ext == other,
    }
}

fn matches_glob(path: &Path, glob: &(bool, Regex)) -> bool {
    let (negated, regex) = glob;
    let path_str = path.to_string_lossy();
    let filename = path.file_name().map(|s| s.to_string_lossy());
    let matched =
        regex.is_match(&path_str) || filename.as_deref().is_some_and(|f| regex.is_match(f));
    if *negated { !matched } else { matched }
}

fn is_hidden_entry(path: &Path, root: &Path) -> bool {
    if path == root {
        return false;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('.'))
}

fn search_file_fallback(
    path: &Path,
    regex: &Regex,
    args: &RgArgs,
    out: &mut String,
    total_matches: &mut usize,
) {
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    if !meta.is_file() || meta.len() > FALLBACK_MAX_FILE_BYTES {
        return;
    }
    let Ok(bytes) = fs::read(path) else {
        return;
    };
    let Ok(content) = String::from_utf8(bytes) else {
        return; // Skip binary / non-UTF-8 files
    };

    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return;
    }

    let max_per_file = args.max_count.unwrap_or(usize::MAX);
    let mut matched_indices = Vec::new();
    if args.multiline {
        let mut line_starts = Vec::with_capacity(lines.len());
        let mut offset = 0usize;
        for line in content.split_inclusive('\n') {
            line_starts.push(offset);
            offset += line.len();
        }
        for m in regex.find_iter(&content) {
            if matched_indices.len() >= max_per_file {
                break;
            }
            let idx = line_starts
                .partition_point(|&start| start <= m.start())
                .saturating_sub(1);
            if matched_indices.last() != Some(&idx) {
                matched_indices.push(idx);
            }
        }
    } else {
        for (idx, line) in lines.iter().enumerate() {
            if matched_indices.len() >= max_per_file {
                break;
            }
            if regex.is_match(line) {
                matched_indices.push(idx);
            }
        }
    }

    if matched_indices.is_empty() {
        return;
    }

    let (before_ctx, after_ctx) = match args.context {
        Some(c) => (c, c),
        None => (
            args.before_context.unwrap_or(0),
            args.after_context.unwrap_or(0),
        ),
    };

    // Map line index -> true if match line, false if context line.
    let mut emitted: BTreeMap<usize, bool> = BTreeMap::new();
    for &idx in &matched_indices {
        let start = idx.saturating_sub(before_ctx);
        let end = (idx + after_ctx).min(lines.len() - 1);
        for i in start..=end {
            let entry = emitted.entry(i).or_insert(false);
            if i == idx {
                *entry = true;
            }
        }
    }

    let path_display = path.display();
    let has_context = before_ctx > 0 || after_ctx > 0;
    let mut prev_idx: Option<usize> = None;
    for (idx, is_match) in emitted {
        if has_context
            && let Some(prev) = prev_idx
            && idx > prev + 1
        {
            out.push_str("--\n");
        }
        let sep = if is_match { ':' } else { '-' };
        out.push_str(&format!("{path_display}:{}{sep}{}\n", idx + 1, lines[idx]));
        if is_match {
            *total_matches += 1;
        }
        prev_idx = Some(idx);
        if out.len() > MAX_OUTPUT_BYTES + 1024 {
            break;
        }
    }
}

fn fallback_search(args: &RgArgs, search_path: &Path) -> Result<(String, usize)> {
    let regex = if args.files {
        None
    } else {
        Some(build_fallback_regex(args)?)
    };
    let glob_filter = args.glob.as_deref().map(glob_to_regex).transpose()?;

    let mut out = String::new();
    let mut total_matches = 0usize;

    if search_path.is_file() {
        if let Some(ref re) = regex {
            search_file_fallback(search_path, re, args, &mut out, &mut total_matches);
        } else {
            let type_ok = args
                .file_type
                .as_deref()
                .is_none_or(|ft| matches_file_type(search_path, ft));
            let glob_ok = glob_filter
                .as_ref()
                .is_none_or(|g| matches_glob(search_path, g));
            if type_ok && glob_ok {
                out.push_str(&format!("{}\n", search_path.display()));
                total_matches = 1;
            }
        }
        return Ok((out, total_matches));
    }

    let walker = WalkDir::new(search_path).into_iter().filter_entry(|entry| {
        let path = entry.path();
        if path == search_path {
            return true;
        }
        let is_git_dir = entry.file_type().is_dir() && entry.file_name().to_str() == Some(".git");
        if is_git_dir && !(args.hidden && args.no_ignore) {
            return false;
        }
        if !args.hidden && is_hidden_entry(path, search_path) {
            return false;
        }
        true
    });

    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if let Some(ref file_type) = args.file_type
            && !matches_file_type(path, file_type)
        {
            continue;
        }
        if let Some(ref glob) = glob_filter
            && !matches_glob(path, glob)
        {
            continue;
        }
        if let Some(ref re) = regex {
            search_file_fallback(path, re, args, &mut out, &mut total_matches);
        } else {
            out.push_str(&format!("{}\n", path.display()));
            total_matches += 1;
        }
        if out.len() > MAX_OUTPUT_BYTES + 1024 {
            break;
        }
    }

    Ok((out, total_matches))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_command_basic() {
        let tool = RgTool::new();
        let args = RgArgs {
            pattern: "test".to_string(),
            files: false,
            path: Some("/tmp".to_string()),
            glob: None,
            file_type: None,
            case_insensitive: false,
            word_regexp: false,
            fixed_strings: false,
            context: None,
            before_context: None,
            after_context: None,
            max_count: None,
            hidden: false,
            no_ignore: false,
            multiline: false,
        };

        let cmd = tool.build_command(&args);
        let program = cmd.get_program().to_string_lossy();
        assert_eq!(program, "rg");

        let args_vec: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();
        assert!(args_vec.contains(&"--line-number".into()));
        assert!(args_vec.contains(&"--with-filename".into()));
        assert!(args_vec.contains(&"--color=never".into()));
        assert!(args_vec.contains(&"test".into()));
        assert!(args_vec.contains(&"/tmp".into()));
    }

    #[test]
    fn test_build_command_with_options() {
        let tool = RgTool::new();
        let args = RgArgs {
            pattern: "TODO".to_string(),
            files: false,
            path: None,
            glob: Some("*.rs".to_string()),
            file_type: Some("rust".to_string()),
            case_insensitive: true,
            word_regexp: true,
            fixed_strings: true,
            context: Some(3),
            before_context: None,
            after_context: None,
            max_count: Some(10),
            hidden: true,
            no_ignore: true,
            multiline: true,
        };

        let cmd = tool.build_command(&args);
        let args_vec: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();

        assert!(args_vec.contains(&"-i".into()));
        assert!(args_vec.contains(&"-w".into()));
        assert!(args_vec.contains(&"-F".into()));
        assert!(args_vec.contains(&"-U".into()));
        assert!(args_vec.contains(&"-C".into()));
        assert!(args_vec.contains(&"3".into()));
        assert!(args_vec.contains(&"-g".into()));
        assert!(args_vec.contains(&"*.rs".into()));
        assert!(args_vec.contains(&"-t".into()));
        assert!(args_vec.contains(&"rust".into()));
        assert!(args_vec.contains(&"-m".into()));
        assert!(args_vec.contains(&"10".into()));
        assert!(args_vec.contains(&"--hidden".into()));
        assert!(args_vec.contains(&"--no-ignore".into()));
    }

    #[test]
    fn test_build_command_before_after_context() {
        let tool = RgTool::new();
        let args = RgArgs {
            pattern: "test".to_string(),
            files: false,
            path: None,
            glob: None,
            file_type: None,
            case_insensitive: false,
            word_regexp: false,
            fixed_strings: false,
            context: None,
            before_context: Some(2),
            after_context: Some(5),
            max_count: None,
            hidden: false,
            no_ignore: false,
            multiline: false,
        };

        let cmd = tool.build_command(&args);
        let args_vec: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();

        assert!(args_vec.contains(&"-B".into()));
        assert!(args_vec.contains(&"2".into()));
        assert!(args_vec.contains(&"-A".into()));
        assert!(args_vec.contains(&"5".into()));
    }

    #[tokio::test]
    async fn test_fallback_when_rg_binary_missing() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(
            src_dir.join("main.rs"),
            "fn alpha() {}\nfn beta_target() {\n    let x = 1;\n}\nfn gamma() {}\n",
        )
        .unwrap();
        fs::write(src_dir.join("notes.txt"), "beta_target in text file\n").unwrap();
        fs::write(dir.path().join(".hidden.rs"), "beta_target hidden\n").unwrap();

        let tool = RgTool::new()
            .with_root(dir.path())
            .with_program("__nonexistent_rg_binary_for_test__");

        // Basic search with file_type filter and context
        let result = tool
            .execute(serde_json::json!({
                "pattern": "beta_target",
                "type": "rust",
                "context": 1
            }))
            .await
            .unwrap();
        assert!(result.success);
        let parsed: Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(parsed["success"], true);
        assert_eq!(parsed["match_count"], 1);
        let out = parsed["output"].as_str().unwrap();
        assert!(out.contains("main.rs:2:fn beta_target() {"), "{out}");
        assert!(out.contains("main.rs:1-fn alpha() {}"), "{out}");
        assert!(out.contains("main.rs:3-    let x = 1;"), "{out}");
        assert!(!out.contains("notes.txt"), "{out}");
        assert!(!out.contains(".hidden.rs"), "{out}");

        // Hidden search enabled + case insensitive + glob
        let hidden_res = tool
            .execute(serde_json::json!({
                "pattern": "BETA_TARGET",
                "case_insensitive": true,
                "glob": "*.rs",
                "hidden": true
            }))
            .await
            .unwrap();
        let parsed_hidden: Value = serde_json::from_str(&hidden_res.output).unwrap();
        assert_eq!(parsed_hidden["match_count"], 2);
        let hidden_out = parsed_hidden["output"].as_str().unwrap();
        assert!(
            hidden_out.contains(".hidden.rs:1:beta_target hidden"),
            "{hidden_out}"
        );

        // No matches returns success with "No matches found."
        let empty_res = tool
            .execute(serde_json::json!({
                "pattern": "does_not_exist_anywhere"
            }))
            .await
            .unwrap();
        let parsed_empty: Value = serde_json::from_str(&empty_res.output).unwrap();
        assert_eq!(parsed_empty["match_count"], 0);
        assert_eq!(parsed_empty["output"], "No matches found.");

        // Invalid regex in fallback reports syntax error and fixed_strings hint.
        let invalid_err = tool
            .execute(serde_json::json!({
                "pattern": "mod tests {"
            }))
            .await
            .unwrap_err();
        let msg = invalid_err.to_string();
        assert!(
            msg.contains("fixed_strings=true"),
            "expected fixed_strings hint in error: {msg}"
        );

        // `files: true` lists matching file paths without requiring a pattern.
        let files_res = tool
            .execute(serde_json::json!({
                "files": true,
                "type": "rust"
            }))
            .await
            .unwrap();
        assert!(files_res.success);
        let parsed_files: Value = serde_json::from_str(&files_res.output).unwrap();
        assert_eq!(parsed_files["match_count"], 1);
        let files_out = parsed_files["output"].as_str().unwrap();
        assert!(files_out.contains("main.rs"), "{files_out}");
        assert!(!files_out.contains("notes.txt"), "{files_out}");
        assert!(!files_out.contains(".hidden.rs"), "{files_out}");
    }

    #[test]
    fn test_build_command_files_mode() {
        let tool = RgTool::new();
        let args = RgArgs {
            pattern: String::new(),
            files: true,
            path: Some("/tmp".to_string()),
            glob: Some("*.rs".to_string()),
            file_type: Some("rust".to_string()),
            case_insensitive: false,
            word_regexp: false,
            fixed_strings: false,
            context: None,
            before_context: None,
            after_context: None,
            max_count: None,
            hidden: true,
            no_ignore: false,
            multiline: false,
        };

        let cmd = tool.build_command(&args);
        let args_vec: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();
        assert!(args_vec.contains(&"--files".into()));
        assert!(args_vec.contains(&"--color=never".into()));
        assert!(args_vec.contains(&"-g".into()));
        assert!(args_vec.contains(&"*.rs".into()));
        assert!(args_vec.contains(&"-t".into()));
        assert!(args_vec.contains(&"rust".into()));
        assert!(args_vec.contains(&"--hidden".into()));
        assert!(!args_vec.contains(&"--line-number".into()));
    }

    #[tokio::test]
    async fn test_execute_files_mode_end_to_end_and_rejects_empty_pattern_without_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/lib.rs"), "pub fn demo() {}\n").unwrap();
        fs::write(dir.path().join("README.md"), "# demo\n").unwrap();

        let tool = RgTool::new().with_root(dir.path());
        let res = tool
            .execute(serde_json::json!({
                "files": true,
                "type": "rust"
            }))
            .await
            .unwrap();
        assert!(res.success);
        let parsed: Value = serde_json::from_str(&res.output).unwrap();
        assert_eq!(parsed["match_count"], 1);
        let out = parsed["output"].as_str().unwrap();
        assert!(out.contains("lib.rs"), "{out}");
        assert!(!out.contains("README.md"), "{out}");

        let err = tool
            .execute(serde_json::json!({
                "pattern": "   ",
                "type": "rust"
            }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("files: true"), "{err}");
    }

    #[tokio::test]
    async fn test_empty_and_whitespace_path_defaults_to_workspace_root() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("sample.rs"), "pub fn needle() {}\n").unwrap();

        let tool = RgTool::new().with_root(dir.path());
        assert_eq!(tool.resolve_path(&None), dir.path());
        assert_eq!(tool.resolve_path(&Some(String::new())), dir.path());
        assert_eq!(tool.resolve_path(&Some("   ".to_string())), dir.path());
        assert_eq!(tool.resolve_path(&Some("\t\n ".to_string())), dir.path());
        assert_eq!(
            tool.resolve_path(&Some("src/lib.rs".to_string())),
            PathBuf::from("src/lib.rs")
        );

        for blank_path in ["", "   "] {
            let res = tool
                .execute(serde_json::json!({
                    "pattern": "needle",
                    "path": blank_path
                }))
                .await
                .unwrap();
            assert!(res.success, "expected success for path={blank_path:?}");
            let parsed: Value = serde_json::from_str(&res.output).unwrap();
            assert_eq!(parsed["match_count"], 1);
            assert!(
                parsed["output"]
                    .as_str()
                    .unwrap()
                    .contains("sample.rs:1:pub fn needle() {}")
            );
        }
    }

    #[test]
    fn test_schema_is_compact_flat_and_preserves_all_parameters() {
        let tool = RgTool::default();
        let schema = tool.parameters();
        assert_eq!(schema["type"], "object");
        assert!(schema.get("oneOf").is_none());
        assert!(schema.get("anyOf").is_none());
        assert!(schema.get("$defs").is_none());

        let props = schema["properties"].as_object().unwrap();
        for expected in [
            "pattern",
            "files",
            "path",
            "glob",
            "type",
            "case_insensitive",
            "word_regexp",
            "fixed_strings",
            "context",
            "before_context",
            "after_context",
            "max_count",
            "hidden",
            "no_ignore",
            "multiline",
        ] {
            assert!(
                props.contains_key(expected),
                "missing rg parameter {expected}"
            );
        }

        let tool_def = serde_json::json!({
            "type": "function",
            "function": {
                "name": tool.name(),
                "description": tool.description(),
                "parameters": schema
            }
        });
        let serialized = serde_json::to_string(&tool_def).unwrap();
        assert!(
            serialized.len() <= 1400,
            "rg tool definition grew too large: {} bytes",
            serialized.len()
        );
    }
}
