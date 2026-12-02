#![cfg(feature = "cli")]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run(config: &Path, cwd: &Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spec-ai"))
        .arg("--config")
        .arg(config)
        .args(["--mode", "legacy"])
        .args(args)
        .env("OTEL_SDK_DISABLED", "true")
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn piped_repl_exits_and_resumes_history_from_another_directory() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(&elsewhere).unwrap();
    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"default_agent = "test"
[database]
path = {:?}
[model]
provider = "mock"
[audio]
provider = "mock"
[agents.test]
enable_graph = false
cortex_mode = "off"
"#,
            dir.path().join("home/sessions.duckdb").to_str().unwrap()
        ),
    )
    .unwrap();
    let first = run(&config, &project, &[], "remember this message\n/quit\n");
    assert!(first.status.success(), "{first:?}");
    let stderr = String::from_utf8_lossy(&first.stderr);
    let command = stderr.lines().find(|l| l.contains(" resume ")).unwrap();
    let id = command.split_whitespace().last().unwrap();
    let second = run(
        &config,
        &elsewhere,
        &["resume", id],
        "/memory show\n/quit\n",
    );
    assert!(second.status.success(), "{second:?}");
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(
        stdout.contains(&format!("Resumed session {id}")),
        "{stdout}"
    );
    assert!(stdout.contains("user: remember this message"), "{stdout}");
    assert!(
        !stdout.contains("saved. Resume it"),
        "exit hints belong on stderr"
    );
}
