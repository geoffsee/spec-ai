//! Gated interop smoke test with the official Python a2a-sdk.
//! Run with `SPEC_AI_A2A_PYTHON=/path/to/venv/bin/python cargo nextest run -p spec-ai-a2a --all-features --run-ignored all -E 'binary(interop)'`.
use spec_ai_a2a::testing::{ALICE, EchoExecutor, spawn};
use spec_ai_config::persistence::Persistence;
use std::sync::Arc;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs SPEC_AI_A2A_PYTHON pointing at a Python with a2a-sdk installed"]
async fn python_a2a_sdk_client_talks_to_our_server() {
    let Ok(python) = std::env::var("SPEC_AI_A2A_PYTHON") else {
        return;
    };
    let server = spawn(
        Persistence::new(":memory:").unwrap(),
        Arc::new(EchoExecutor),
    )
    .await
    .unwrap();
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/interop/a2a_sdk_client_smoke.py"
    );
    let output = tokio::process::Command::new(python)
        .arg(script)
        .arg(&server.base)
        .arg(ALICE)
        .output()
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    println!("{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success() && stdout.contains("INTEROP OK"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs SPEC_AI_A2A_PYTHON pointing at a Python with a2a-sdk, starlette and uvicorn"]
async fn our_client_talks_to_a_python_a2a_sdk_server() {
    use futures::StreamExt;
    use spec_ai_a2a::*;
    use tokio::io::AsyncBufReadExt;
    let Ok(python) = std::env::var("SPEC_AI_A2A_PYTHON") else {
        return;
    };
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/interop/a2a_sdk_echo_server.py"
    );
    let mut child = tokio::process::Command::new(python)
        .arg(script)
        .arg(port.to_string())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let ready = tokio::time::timeout(std::time::Duration::from_secs(30), lines.next_line())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ready.as_deref(), Some("READY"));

    let client = Client::new(&spec_ai_config::config::A2aRemoteConfig {
        url: format!("http://127.0.0.1:{port}"),
        auth: None,
        api_key_header: None,
        description: None,
        timeout_secs: 20,
    })
    .unwrap();
    let card = client.card().await.unwrap();
    assert_eq!(card.name, "python-echo");
    let StreamResponse::Task(task) = client.send_text("hi").await.unwrap() else {
        panic!("expected a task")
    };
    assert_eq!(task.status.state, TaskState::Completed);
    let task = client.get(&task.id, None).await.unwrap();
    assert_eq!(task.text(), "python echo: hi");
    let events: Vec<_> = client
        .send_stream(SendMessageRequest {
            message: Message::user("streamed"),
            configuration: None,
            extra: Extra::new(),
        })
        .await
        .unwrap()
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert!(
        matches!(events.first(), Some(StreamResponse::Task(_))),
        "{events:?}"
    );
    assert!(events.last().unwrap().final_event(), "{events:?}");
    assert!(client.list(Default::default()).await.unwrap().tasks.len() >= 2);
    let err = client.cancel(&task.id).await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<RpcError>().map(|e| e.code),
        Some(-32002),
        "{err:#}"
    );
    println!(
        "events: {}",
        events
            .iter()
            .map(|e| serde_json::to_value(e)
                .unwrap()
                .as_object()
                .unwrap()
                .keys()
                .next()
                .unwrap()
                .clone())
            .collect::<Vec<_>>()
            .join(",")
    );
    child.kill().await.unwrap();
}
