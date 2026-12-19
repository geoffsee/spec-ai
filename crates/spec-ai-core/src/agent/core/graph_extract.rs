//! Deterministic, zero-LLM code and workspace entity extraction for the Knowledge Graph.
//!
//! Replaces the legacy URL/Email/Quote stub and 9-word hardcoded concept list
//! with canonical `File`, `Symbol`, `Command`, and `Error` extraction so turns
//! and sessions connect through shared repo hubs in `project.db`.

use super::{ExtractedConcept, ExtractedEntity};
use regex::Regex;
use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

/// Extract canonical code & workspace entities from message or reasoning text.
pub(super) fn extract_entities(text: &str, working_dir: Option<&Path>) -> Vec<ExtractedEntity> {
    static FILE_RE: OnceLock<Regex> = OnceLock::new();
    static SYMBOL_RE: OnceLock<Regex> = OnceLock::new();
    static ERR_CODE_RE: OnceLock<Regex> = OnceLock::new();
    static CMD_RE: OnceLock<Regex> = OnceLock::new();
    static URL_RE: OnceLock<Regex> = OnceLock::new();

    let file_re = FILE_RE.get_or_init(|| {
        Regex::new(
            r#"(?:^|[\s`'"\(\[,])((?:[A-Za-z0-9_.-]+/)+[A-Za-z0-9_.-]+\.(?:rs|toml|md|json|ya?ml|py|tsx|ts|jsx|js|kt|java|go|sql|sh|cpp|cc|c|hpp|h|rb|php)|(?:Cargo\.toml|Cargo\.lock|README\.md|Dockerfile|Makefile))"#,
        )
        .expect("valid file regex")
    });
    let symbol_re = SYMBOL_RE.get_or_init(|| {
        Regex::new(r"`([A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*)`")
            .expect("valid symbol regex")
    });
    let err_code_re =
        ERR_CODE_RE.get_or_init(|| Regex::new(r"\b(E\d{4})\b").expect("valid error code regex"));
    let cmd_re = CMD_RE.get_or_init(|| {
        Regex::new(
            r"\b(cargo\s+(?:test|clippy|build|check|fmt|run)|git\s+(?:status|diff|commit|push))\b",
        )
        .expect("valid command regex")
    });
    let url_re = URL_RE.get_or_init(|| Regex::new(r"https?://[^\s\)\]>]+").expect("valid url re"));

    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut out = Vec::new();

    // 1. Canonical File paths
    for cap in file_re.captures_iter(text) {
        let Some(m) = cap.get(1) else { continue };
        let canonical = normalize_file_path(m.as_str(), working_dir);
        if !canonical.is_empty() && seen.insert(("File".to_string(), canonical.clone())) {
            out.push(ExtractedEntity {
                name: canonical,
                entity_type: "File".to_string(),
                confidence: 0.95,
            });
        }
    }

    // 2. Backticked code symbols (CamelCase types, snake_case functions, module::Item paths)
    for cap in symbol_re.captures_iter(text) {
        let Some(m) = cap.get(1) else { continue };
        let raw = m.as_str().trim();
        if raw.len() < 3 || is_stop_symbol(raw) {
            continue;
        }
        // Only keep identifiers that look like real code symbols (has `::`, `_`, or mixed case).
        let looks_like_symbol = raw.contains("::")
            || raw.contains('_')
            || (raw.chars().any(|c| c.is_uppercase()) && raw.chars().any(|c| c.is_lowercase()));
        if looks_like_symbol && seen.insert(("Symbol".to_string(), raw.to_string())) {
            out.push(ExtractedEntity {
                name: raw.to_string(),
                entity_type: "Symbol".to_string(),
                confidence: 0.85,
            });
        }
    }

    // 3. Compiler error codes (e.g. E0382)
    for cap in err_code_re.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            let code = m.as_str().to_string();
            if seen.insert(("ErrorCode".to_string(), code.clone())) {
                out.push(ExtractedEntity {
                    name: code,
                    entity_type: "ErrorCode".to_string(),
                    confidence: 0.9,
                });
            }
        }
    }

    // 4. Build/test commands
    for cap in cmd_re.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            let cmd = m.as_str().split_whitespace().collect::<Vec<_>>().join(" ");
            if seen.insert(("Command".to_string(), cmd.clone())) {
                out.push(ExtractedEntity {
                    name: cmd,
                    entity_type: "Command".to_string(),
                    confidence: 0.8,
                });
            }
        }
    }

    // 5. URLs
    for m in url_re.find_iter(text) {
        let url = m.as_str().trim_end_matches(['.', ',', ';']).to_string();
        if seen.insert(("URL".to_string(), url.clone())) {
            out.push(ExtractedEntity {
                name: url,
                entity_type: "URL".to_string(),
                confidence: 0.9,
            });
        }
    }

    // Bound per-message extraction to keep graph clean on large prompts.
    out.truncate(24);
    out
}

/// Extract domain concepts from file directory / module structure instead of
/// the legacy hardcoded 9-word `spec-ai` meta-list.
pub(super) fn extract_concepts(entities: &[ExtractedEntity]) -> Vec<ExtractedConcept> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entity in entities {
        if entity.entity_type == "File" {
            // Module stem (e.g. `src/policy.rs` -> `module:policy`, `tests/integration.rs` -> `module:integration`)
            if let Some(stem) = Path::new(&entity.name)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| *s != "mod" && *s != "lib" && *s != "main" && s.len() >= 3)
            {
                let name = format!("module:{stem}");
                if seen.insert(name.clone()) {
                    out.push(ExtractedConcept {
                        name,
                        relevance: 0.75,
                    });
                }
            }
        }
    }
    out.truncate(12);
    out
}

/// Normalize a file path to a workspace-relative canonical key (e.g. `src/policy.rs`).
pub(super) fn normalize_file_path(raw: &str, working_dir: Option<&Path>) -> String {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';'));
    let normalized_path = if let Some(wd) = working_dir {
        let p = Path::new(trimmed);
        p.strip_prefix(wd).unwrap_or(p)
    } else {
        Path::new(trimmed)
    };
    let clean: std::path::PathBuf = normalized_path
        .components()
        .filter(|c| !matches!(c, std::path::Component::CurDir))
        .collect();
    clean.to_string_lossy().replace('\\', "/")
}

/// Extract a canonical target file path from a tool's JSON arguments (`file_read`,
/// `file_edit`, `file_write`, `rg`, etc.).
pub(super) fn extract_tool_target_file(
    tool_name: &str,
    arguments: &str,
    working_dir: Option<&Path>,
) -> Option<String> {
    if !matches!(
        tool_name,
        "file_read" | "file_edit" | "file_write" | "rg" | "search"
    ) {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let raw = val
        .get("path")
        .or_else(|| val.get("file_path"))
        .or_else(|| val.get("file"))
        .and_then(|v| v.as_str())?;
    let norm = normalize_file_path(raw, working_dir);
    if norm.is_empty() || norm == "." || norm == "/" {
        None
    } else {
        Some(norm)
    }
}

/// Canonical key for deduplicating entities across sessions in `project.db`.
pub(super) fn canonical_entity_key(entity_type: &str, name: &str) -> String {
    format!("{}:{}", entity_type.to_ascii_lowercase(), name.trim())
}

/// Compact structural summary of a workspace source file for `[Repo Graph]` recall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileSymbolSummary {
    pub line_count: Option<usize>,
    pub symbols: Vec<String>,
}

/// Deterministically scan up to 64 KB of a workspace source file and extract
/// up to 24 concise public/top-level declarations (e.g. `struct PolicyEngine`,
/// `fn from_dsl`) so cross-session graph recall carries actionable repo structure.
pub(super) fn extract_file_summary(path: &Path) -> Option<FileSymbolSummary> {
    use std::io::Read;

    let file = std::fs::File::open(path).ok()?;
    let full_file_fits = file.metadata().map(|m| m.len() <= 65_536).unwrap_or(false);
    let mut buf = String::new();
    file.take(65_536).read_to_string(&mut buf).ok()?;
    let line_count = full_file_fits.then(|| buf.lines().count());
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let symbols = extract_declarations_from_source(&buf, &ext);
    Some(FileSymbolSummary {
        line_count,
        symbols,
    })
}

const MAX_FILE_DECLARATIONS: usize = 24;

pub(super) fn extract_declarations_from_source(source: &str, ext: &str) -> Vec<String> {
    static RUST_DECL_RE: OnceLock<Regex> = OnceLock::new();
    static GENERIC_DECL_RE: OnceLock<Regex> = OnceLock::new();
    static RUBY_DECL_RE: OnceLock<Regex> = OnceLock::new();
    static PHP_DECL_RE: OnceLock<Regex> = OnceLock::new();

    if matches!(ext, "c" | "cc" | "cpp" | "h" | "hpp") {
        return extract_c_cpp_declarations(source);
    }

    let mut seen = HashSet::new();
    let mut out = Vec::new();

    let re = if ext == "rs" {
        RUST_DECL_RE.get_or_init(|| {
            Regex::new(
                r"(?m)^\s*pub(?:\([^)]*\))?\s+(?:async\s+)?(?:unsafe\s+)?(struct|enum|trait|fn|type|const)\s+([A-Za-z_][A-Za-z0-9_]*)",
            )
            .expect("valid rust decl regex")
        })
    } else if matches!(
        ext,
        "py" | "ts" | "tsx" | "js" | "jsx" | "go" | "kt" | "java"
    ) {
        GENERIC_DECL_RE.get_or_init(|| {
            Regex::new(
                r"(?m)^\s*(?:export\s+)?(?:async\s+)?(?:public\s+|data\s+|sealed\s+)?(class|interface|type|struct|enum|def|func|function|fun)\s+([A-Za-z_][A-Za-z0-9_]*)",
            )
            .expect("valid generic decl regex")
        })
    } else if ext == "rb" {
        RUBY_DECL_RE.get_or_init(|| {
            Regex::new(
                r"(?m)^\s*(class|module|def)\s+(?:self\.)?([A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*[?!]?)",
            )
            .expect("valid ruby decl regex")
        })
    } else if ext == "php" {
        PHP_DECL_RE.get_or_init(|| {
            Regex::new(
                r"(?m)^\s*(?:(?:public|protected|private|static|abstract|final|readonly)\s+)*(class|interface|trait|function)\s+&?([A-Za-z_][A-Za-z0-9_]*)",
            )
            .expect("valid php decl regex")
        })
    } else {
        return out;
    };

    for cap in re.captures_iter(source) {
        let (Some(kind), Some(name)) = (cap.get(1), cap.get(2)) else {
            continue;
        };
        let entry = format!("{} {}", kind.as_str(), name.as_str());
        if seen.insert(entry.clone()) {
            out.push(entry);
            if out.len() >= MAX_FILE_DECLARATIONS {
                break;
            }
        }
    }
    out
}

fn extract_c_cpp_declarations(source: &str) -> Vec<String> {
    static C_TYPE_RE: OnceLock<Regex> = OnceLock::new();
    static C_TYPEDEF_SIMPLE_RE: OnceLock<Regex> = OnceLock::new();
    static C_TYPEDEF_FNPTR_RE: OnceLock<Regex> = OnceLock::new();
    static C_FN_RE: OnceLock<Regex> = OnceLock::new();

    let type_re = C_TYPE_RE.get_or_init(|| {
        Regex::new(
            r"(?m)^\s*(?:template\s*<[^>]*>\s*)?(?:typedef\s+)?(struct|class|enum)(?:\s+class)?\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?:\{|;|:|final\b|$)",
        )
        .expect("valid c/cpp type regex")
    });
    let typedef_simple_re = C_TYPEDEF_SIMPLE_RE.get_or_init(|| {
        Regex::new(r"(?m)^\s*typedef\s+(?:[^;{}()]+?)\b([A-Za-z_][A-Za-z0-9_]*)\s*;")
            .expect("valid c/cpp typedef regex")
    });
    let typedef_fnptr_re = C_TYPEDEF_FNPTR_RE.get_or_init(|| {
        Regex::new(
            r"(?m)^\s*typedef\s+[^;{}]+\(\s*\*\s*([A-Za-z_][A-Za-z0-9_]*)\s*\)\s*\([^;]*\)\s*;",
        )
        .expect("valid c/cpp fnptr typedef regex")
    });
    let fn_re = C_FN_RE.get_or_init(|| {
        Regex::new(
            r"(?m)^\s*(?:(?:static|inline|extern|virtual|constexpr|consteval|explicit|friend|unsigned|signed|const|volatile|struct|enum|class)\s+)*([A-Za-z_][A-Za-z0-9_:<>]*)[\s*&]+([A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_~][A-Za-z0-9_]*)?)\s*\([^;{}]*\)\s*(?:const\s*)?(?:noexcept\s*)?(?:override\s*)?(?:final\s*)?(?:\{|;|$)",
        )
        .expect("valid c/cpp fn regex")
    });

    let mut matches: Vec<(usize, String)> = Vec::new();

    for cap in type_re.captures_iter(source) {
        let (Some(m), Some(kind), Some(name)) = (cap.get(0), cap.get(1), cap.get(2)) else {
            continue;
        };
        matches.push((m.start(), format!("{} {}", kind.as_str(), name.as_str())));
    }

    for cap in typedef_simple_re.captures_iter(source) {
        let (Some(m), Some(name)) = (cap.get(0), cap.get(1)) else {
            continue;
        };
        matches.push((m.start(), format!("typedef {}", name.as_str())));
    }

    for cap in typedef_fnptr_re.captures_iter(source) {
        let (Some(m), Some(name)) = (cap.get(0), cap.get(1)) else {
            continue;
        };
        matches.push((m.start(), format!("typedef {}", name.as_str())));
    }

    for cap in fn_re.captures_iter(source) {
        let (Some(m), Some(ret), Some(name)) = (cap.get(0), cap.get(1), cap.get(2)) else {
            continue;
        };
        let ret_str = ret.as_str();
        let name_str = name.as_str();
        if matches!(
            ret_str,
            "return"
                | "else"
                | "delete"
                | "throw"
                | "co_return"
                | "typedef"
                | "using"
                | "namespace"
        ) || matches!(
            name_str,
            "if" | "else" | "for" | "while" | "switch" | "catch" | "return" | "sizeof" | "typeof"
        ) {
            continue;
        }
        matches.push((m.start(), format!("fn {name_str}")));
    }

    matches.sort_by_key(|(pos, _)| *pos);

    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (_pos, entry) in matches {
        if seen.insert(entry.clone()) {
            out.push(entry);
            if out.len() >= MAX_FILE_DECLARATIONS {
                break;
            }
        }
    }
    out
}

fn is_stop_symbol(s: &str) -> bool {
    matches!(
        s,
        "true"
            | "false"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "Self"
            | "String"
            | "Vec"
            | "Result"
            | "Option"
            | "usize"
            | "bool"
            | "str"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_code_files_and_symbols_without_quote_noise() {
        let text = r#"
            Update `src/policy.rs` to support wildcard "*" in `PolicyEngine::from_dsl`
            and add tests in `tests/integration.rs` using `AuditLog` and `ParseError`.
            Run `cargo test` and verify `Cargo.toml`.
        "#;
        let entities = extract_entities(text, None);
        let files: Vec<&str> = entities
            .iter()
            .filter(|e| e.entity_type == "File")
            .map(|e| e.name.as_str())
            .collect();
        let symbols: Vec<&str> = entities
            .iter()
            .filter(|e| e.entity_type == "Symbol")
            .map(|e| e.name.as_str())
            .collect();

        assert!(files.contains(&"src/policy.rs"), "files={files:?}");
        assert!(files.contains(&"tests/integration.rs"), "files={files:?}");
        assert!(files.contains(&"Cargo.toml"), "files={files:?}");
        assert!(
            symbols.contains(&"PolicyEngine::from_dsl"),
            "symbols={symbols:?}"
        );
        assert!(symbols.contains(&"AuditLog"), "symbols={symbols:?}");
        assert!(symbols.contains(&"ParseError"), "symbols={symbols:?}");
        // Must never emit "*" or quote noise.
        assert!(
            !entities
                .iter()
                .any(|e| e.name == "*" || e.entity_type == "Quote")
        );

        let concepts = extract_concepts(&entities);
        assert!(concepts.iter().any(|c| c.name == "module:policy"));
        assert!(!concepts.iter().any(|c| c.name == "Knowledge Graph"));
    }

    #[test]
    fn normalizes_tool_target_paths_relative_to_working_dir() {
        let wd = Path::new("/tmp/repo");
        let args = r#"{"path": "/tmp/repo/src/audit.rs"}"#;
        assert_eq!(
            extract_tool_target_file("file_edit", args, Some(wd)).as_deref(),
            Some("src/audit.rs")
        );
    }

    #[test]
    fn extracts_rust_public_declarations_deduped_and_capped() {
        let src = r#"
            pub struct PolicyEngine { rules: Vec<Rule> }
            pub enum Action { Allow, Deny }
            pub trait Evaluator {}
            pub type RuleId = u64;
            impl PolicyEngine {
                pub fn new() -> Self { todo!() }
                pub fn from_dsl(src: &str) -> Result<Self, ()> { todo!() }
                pub async fn evaluate_batch(&self) {}
                fn private_helper(&self) {}
            }
            pub fn from_dsl(src: &str) {}
        "#;
        let symbols = extract_declarations_from_source(src, "rs");
        assert_eq!(
            symbols,
            vec![
                "struct PolicyEngine",
                "enum Action",
                "trait Evaluator",
                "type RuleId",
                "fn new",
                "fn from_dsl",
                "fn evaluate_batch",
            ]
        );
    }

    #[test]
    fn extracts_c_cpp_ruby_and_php_file_paths() {
        let text = r#"
            Inspect `src/parser.c`, `src/engine.cc`, `src/runtime.cpp`,
            `include/parser.h`, `include/engine.hpp`, `app/models/user.rb`,
            and `src/Http/Controller.php`.
        "#;
        let entities = extract_entities(text, None);
        let files: Vec<&str> = entities
            .iter()
            .filter(|e| e.entity_type == "File")
            .map(|e| e.name.as_str())
            .collect();

        for expected in [
            "src/parser.c",
            "src/engine.cc",
            "src/runtime.cpp",
            "include/parser.h",
            "include/engine.hpp",
            "app/models/user.rb",
            "src/Http/Controller.php",
        ] {
            assert!(
                files.contains(&expected),
                "missing {expected} in files={files:?}"
            );
        }
    }

    #[test]
    fn extracts_c_and_cpp_declarations() {
        let c_src = r#"
            typedef unsigned long RuleId;
            typedef int (*CompareFn)(const void *a, const void *b);
            struct PolicyRule {
                int id;
            };
            enum Action {
                ALLOW,
                DENY
            };
            static inline struct PolicyRule *create_rule(int id) {
                if (id < 0) {
                    return fallback_rule(id);
                }
                return NULL;
            }
            int evaluate_rule(const struct PolicyRule *rule);
        "#;
        let c_decls = extract_declarations_from_source(c_src, "c");
        assert_eq!(
            c_decls,
            vec![
                "typedef RuleId",
                "typedef CompareFn",
                "struct PolicyRule",
                "enum Action",
                "fn create_rule",
                "fn evaluate_rule",
            ]
        );
        // Header extensions share C/C++ extraction
        assert_eq!(extract_declarations_from_source(c_src, "h"), c_decls);

        let cpp_src = r#"
            enum class Verdict { Allow, Deny };
            class PolicyEngine : public BaseEngine {
            public:
                bool evaluate(const Request &req) const;
            };
            void PolicyEngine::reset() noexcept {
            }
        "#;
        for ext in ["cc", "cpp", "hpp"] {
            let cpp_decls = extract_declarations_from_source(cpp_src, ext);
            assert_eq!(
                cpp_decls,
                vec![
                    "enum Verdict",
                    "class PolicyEngine",
                    "fn evaluate",
                    "fn PolicyEngine::reset",
                ],
                "failed for ext={ext}"
            );
        }
    }

    #[test]
    fn extracts_ruby_and_php_declarations() {
        let rb_src = r#"
            module Auth
              class PolicyEngine < Base
                def self.from_dsl(src)
                end

                def evaluate(req)
                end

                def valid?
                end
              end
            end
        "#;
        assert_eq!(
            extract_declarations_from_source(rb_src, "rb"),
            vec![
                "module Auth",
                "class PolicyEngine",
                "def from_dsl",
                "def evaluate",
                "def valid?",
            ]
        );

        let php_src = r#"
            <?php
            interface Evaluator {}
            trait Auditable {}
            final readonly class PolicyEngine implements Evaluator {
                public static function fromDsl(string $src): self {}
                protected function evaluate(array $req): bool {}
            }
            function helper_fn($x) {}
        "#;
        assert_eq!(
            extract_declarations_from_source(php_src, "php"),
            vec![
                "interface Evaluator",
                "trait Auditable",
                "class PolicyEngine",
                "function fromDsl",
                "function evaluate",
                "function helper_fn",
            ]
        );
    }

    #[test]
    fn caps_per_file_declarations_at_24() {
        let src: String = (0..30)
            .map(|i| format!("pub fn func_{i}() {{}}\n"))
            .collect();
        let decls = extract_declarations_from_source(&src, "rs");
        assert_eq!(decls.len(), 24);
        assert_eq!(decls[0], "fn func_0");
        assert_eq!(decls[23], "fn func_23");

        let c_src: String = (0..30)
            .map(|i| format!("int c_func_{i}(void);\n"))
            .collect();
        let c_decls = extract_declarations_from_source(&c_src, "c");
        assert_eq!(c_decls.len(), 24);
        assert_eq!(c_decls[0], "fn c_func_0");
        assert_eq!(c_decls[23], "fn c_func_23");
    }
}
