#![cfg(feature = "cli")]

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use serde_json::{Value, json};

#[test]
fn spec_ai_acp_stdio_emits_only_valid_jsonrpc_frames_on_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    let project_canonical = project.canonicalize().unwrap();

    let config = dir.path().join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"default_agent = "acp_test"
[database]
path = {:?}
[model]
provider = "mock"
[audio]
provider = "mock"
speak_responses = false
[agents.acp_test]
enable_graph = false
cortex_mode = "off"
"#,
            dir.path().join("home/sessions.duckdb").to_str().unwrap()
        ),
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_spec-ai"))
        .args(["acp", "--config"])
        .arg(&config)
        .env("OTEL_SDK_DISABLED", "true")
        .env("RUST_LOG", "spec_ai=info")
        .current_dir(&project_canonical)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn spec-ai acp");

    let mut stdin = child.stdin.take().expect("child stdin");
    let stdout = child.stdout.take().expect("child stdout");
    let mut reader = BufReader::new(stdout);

    let send_rpc = |stdin: &mut std::process::ChildStdin, msg: &Value| {
        let mut line = serde_json::to_string(msg).unwrap();
        line.push('\n');
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.flush().unwrap();
    };

    let read_rpc = |reader: &mut BufReader<std::process::ChildStdout>| -> Value {
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "unexpected EOF on spec-ai acp stdout");
        let parsed: Value = serde_json::from_str(line.trim())
            .unwrap_or_else(|err| panic!("non-JSON-RPC line on stdout: {line:?} ({err})"));
        assert_eq!(
            parsed["jsonrpc"], "2.0",
            "invalid jsonrpc envelope: {parsed}"
        );
        parsed
    };

    // 1. initialize
    send_rpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {}
            }
        }),
    );
    let init_resp = read_rpc(&mut reader);
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["protocolVersion"], 1);
    assert_eq!(init_resp["result"]["agentInfo"]["name"], "spec-ai");

    // 2. session/new
    send_rpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": {
                "cwd": project_canonical,
                "mcpServers": []
            }
        }),
    );
    let new_resp = read_rpc(&mut reader);
    assert_eq!(new_resp["id"], 2);
    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .expect("sessionId string")
        .to_string();

    // 3. session/prompt -> streamed session/update notifications followed by PromptResponse
    send_rpc(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": [{ "type": "text", "text": "Ping over stdio" }]
            }
        }),
    );

    let mut streamed_chunks = Vec::new();
    let prompt_resp = loop {
        let frame = read_rpc(&mut reader);
        if frame.get("method").and_then(Value::as_str) == Some("session/update") {
            if frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                && let Some(text) = frame["params"]["update"]["content"]["text"].as_str()
            {
                streamed_chunks.push(text.to_string());
            }
        } else if frame.get("id") == Some(&json!(3)) {
            break frame;
        }
    };
    assert_eq!(prompt_resp["result"]["stopReason"], "end_turn");
    assert!(
        !streamed_chunks.is_empty(),
        "expected streamed agent_message_chunk notifications"
    );

    drop(stdin);
    // Drain any remaining stdout bytes through the existing BufReader before EOF
    // and assert every trailing line is a valid JSON-RPC 2.0 frame.
    loop {
        let mut rest_line = String::new();
        let n = reader.read_line(&mut rest_line).unwrap();
        if n == 0 {
            break;
        }
        let trimmed = rest_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = serde_json::from_str(trimmed)
            .unwrap_or_else(|err| panic!("trailing non-JSON-RPC stdout: {rest_line:?} ({err})"));
        assert_eq!(parsed["jsonrpc"], "2.0");
    }
    let output = child.wait_with_output().expect("wait for spec-ai acp exit");
    assert!(output.status.success(), "{output:?}");
}
