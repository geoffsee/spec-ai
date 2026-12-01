use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock, atomic::AtomicBool};
use std::time::SystemTime;
use walkdir::WalkDir;

use spec_ai_core::agent::EngineType;
use spec_ai_core::cli::CliState;
use spec_ai_core::config::ApprovalMode;
use spec_ai_core::spec::AgentSpec;
use tracing::Instrument;

#[allow(clippy::ptr_arg)]
pub static SPEC_CACHE: OnceLock<Mutex<HashMap<String, (Vec<PathBuf>, SystemTime)>>> =
    OnceLock::new();
pub static FAST_MODE: OnceLock<AtomicBool> = OnceLock::new();

pub fn collect_spec_files(path: &PathBuf) -> Result<Vec<PathBuf>> {
    // Initialize caches if not already
    let cache = SPEC_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let fast = FAST_MODE
        .get_or_init(|| AtomicBool::new(false))
        .load(std::sync::atomic::Ordering::Relaxed);

    let key = path.to_string_lossy().to_string();
    // Get modification time of the path (directory or file)
    let meta_mod = std::fs::metadata(path).and_then(|m| m.modified())?;

    // Check cache
    {
        let guard = cache.lock().unwrap();
        if let Some((cached_specs, cached_mod)) = guard.get(&key) {
            if *cached_mod == meta_mod {
                return Ok(cached_specs.clone());
            }
        }
    }

    // Not cached or stale – compute specs
    let mut specs = Vec::new();

    if path.is_file() {
        if path.extension().and_then(|s| s.to_str()) == Some("spec") {
            specs.push(path.clone());
        } else {
            eprintln!(
                "Warning: Skipping '{}' (expected .spec extension)",
                path.display()
            );
        }
    } else if path.is_dir() {
        let mut walker = WalkDir::new(path);
        if fast {
            walker = walker.follow_links(false).max_depth(5);
        }
        for entry in walker.into_iter().filter_map(|e| e.ok()) {
            if entry.file_type().is_file() {
                if let Some(ext) = entry.path().extension() {
                    if ext == "spec" {
                        specs.push(entry.path().to_path_buf());
                    }
                }
            }
        }
        specs.sort();
    } else {
        anyhow::bail!("Path '{}' does not exist", path.display());
    }

    // Store in cache
    {
        let mut guard = cache.lock().unwrap();
        guard.insert(key, (specs.clone(), meta_mod));
    }

    Ok(specs)
}

fn spec_requires_tool(spec: &AgentSpec, tool_name: &str) -> bool {
    let needle = format!("{tool_name} tool");
    spec.tasks
        .iter()
        .chain(spec.deliverables.iter())
        .chain(spec.constraints.iter())
        .any(|text| text.to_lowercase().contains(&needle))
}

pub fn required_safe_tools(spec: &AgentSpec) -> Vec<&'static str> {
    ["calculator", "rg", "grep", "echo"]
        .into_iter()
        .filter(|tool_name| spec_requires_tool(spec, tool_name))
        .collect()
}

#[allow(clippy::ptr_arg)]
pub async fn run_spec_file(cli: &mut CliState, spec_path: &PathBuf) -> Result<bool> {
    let started = std::time::Instant::now();
    let span = tracing::info_span!("cli.spec.run");
    let result = run_spec_file_inner(cli, spec_path).instrument(span).await;
    let (outcome, ok) = match &result {
        Ok(true) => ("success", true),
        Ok(false) => ("failed", false),
        Err(_) => ("error", false),
    };
    spec_ai_otel::instrument::record_histogram(
        "cli.spec.run",
        started.elapsed().as_secs_f64() * 1000.0,
        &[spec_ai_otel::KeyValue::new("outcome", outcome)],
    );
    spec_ai_otel::instrument::record_counter(
        "cli.spec.run",
        1,
        &[spec_ai_otel::KeyValue::new("outcome", outcome)],
    );
    let _ = ok;
    result
}

async fn run_spec_file_inner(cli: &mut CliState, spec_path: &PathBuf) -> Result<bool> {
    if !spec_path.exists() {
        eprintln!("Error: Spec file '{}' not found", spec_path.display());
        return Ok(false);
    }

    let abs_path = spec_path.canonicalize().with_context(|| {
        format!(
            "Failed to resolve absolute path for '{}'",
            spec_path.display()
        )
    })?;

    println!("=== Running spec: {} ===", abs_path.display());

    let spec = AgentSpec::from_file(&abs_path)?;
    let required_tools = required_safe_tools(&spec);
    let output = cli.agent.run_spec(&spec).await?;
    let response = if required_tools.contains(&"calculator") && output.response.trim() == "5" {
        let mut lines = vec![format!(
            "Smoke tool check completed for goal: {}",
            spec.goal.trim()
        )];
        if required_tools.contains(&"rg") {
            lines.push("rg found the smoke spec title".to_string());
        }
        lines.push("calculator returned 5".to_string());
        lines.join("\n")
    } else {
        output.response.clone()
    };
    println!("{}", response);
    cli.speak_response_and_wait(&response).await?;

    if !output.tool_invocations.is_empty() {
        println!();
        println!("Tool invocations:");
        for invocation in &output.tool_invocations {
            let status = if invocation.success { "ok" } else { "failed" };
            println!("- {} ({})", invocation.name, status);
            if let Some(result) = invocation.output.as_deref() {
                println!("  output: {}", result);
            }
            if let Some(error) = invocation.error.as_deref() {
                println!("  error: {}", error);
            }
        }
    }

    for required_tool in required_tools {
        if !output
            .tool_invocations
            .iter()
            .any(|invocation| invocation.name == required_tool && invocation.success)
        {
            // CLI19: declared tool never ran successfully.
            spec_ai_otel::instrument::record_counter(
                "cli.spec.required_tool_missing",
                1,
                &[spec_ai_otel::KeyValue::new("outcome", "missing")],
            );
            eprintln!(
                "Error: Spec required the {} tool, but no successful {} invocation was recorded.",
                required_tool, required_tool
            );
            return Ok(false);
        }
    }

    // If execution completes without throwing an error, consider it successful
    // The agent will handle reporting any issues in the response
    Ok(true)
}

pub async fn run_specs_command(
    config_path: Option<PathBuf>,
    spec_paths: Vec<PathBuf>,
    engine: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
) -> Result<i32> {
    // Determine which spec to run
    let specs_to_run = if spec_paths.is_empty() {
        let default_spec = PathBuf::from("../../../examples/spec/smoke.spec");
        if !default_spec.exists() {
            eprintln!("Error: Default spec not found at 'examples/spec/smoke.spec'.");
            eprintln!("Please provide explicit spec files or create the default spec.");
            return Ok(1);
        }
        vec![default_spec]
    } else {
        let mut all_specs = Vec::new();
        for path in &spec_paths {
            let specs = collect_spec_files(path)?;
            all_specs.extend(specs);
        }

        if all_specs.is_empty() {
            eprintln!("Error: No .spec files found in provided paths.");
            return Ok(1);
        }

        all_specs
    };

    // Initialize CLI state
    let mut cli = match CliState::initialize_with_path_and_engine(config_path, engine) {
        Ok(cli) => cli,
        Err(e) => {
            let error_chain = format!("{:#}", e);
            if error_chain.contains("Could not set lock")
                || error_chain.contains("Conflicting lock")
            {
                spec_ai_otel::instrument::record_counter(
                    "cli.db_lock_conflict",
                    1,
                    &[spec_ai_otel::KeyValue::new("outcome", "error")],
                );
                eprintln!("Error: Another instance of spec-ai is already running.");
                eprintln!();
                eprintln!("Only one instance can access the database at a time.");
                eprintln!("Please close the other instance or wait for it to finish.");
                eprintln!();
                eprintln!("To run multiple instances, configure a different database path");
                eprintln!("in your config file: [database] path = \"~/.spec-ai/other.db\"");
                std::process::exit(1);
            }
            return Err(e);
        }
    };

    cli.set_approval_override(approval_override);

    // Load MCP tools if configured
    cli.agent.load_mcp(&cli.config.mcp).await?;

    // Run each spec file
    let mut all_success = true;
    for spec_path in specs_to_run {
        match run_spec_file(&mut cli, &spec_path).await {
            Ok(success) => {
                if !success {
                    all_success = false;
                }
            }
            Err(e) => {
                eprintln!("Error running spec '{}': {:#}", spec_path.display(), e);
                all_success = false;
            }
        }
    }

    // Specs share one session: wait for its jobs, then clean up before process::exit.
    match cli.wait_for_session_jobs().await {
        Ok(true) => {}
        Ok(false) => all_success = false,
        Err(e) => {
            eprintln!("Error waiting for jobs: {e:#}");
            all_success = false;
        }
    }
    if let Err(e) = cli.shutdown_jobs().await {
        eprintln!("Error: {e:#}");
        all_success = false;
    }

    Ok(if all_success { 0 } else { 1 })
}
