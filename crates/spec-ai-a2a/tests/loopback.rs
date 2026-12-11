use futures::StreamExt;
use serde_json::{Value, json};
use spec_ai_a2a::testing::{ALICE, BOB, EchoExecutor, spawn};
use spec_ai_a2a::*;
use spec_ai_config::config::A2aRemoteConfig;
use spec_ai_config::persistence::Persistence;
use std::sync::Arc;

fn remote(base: &str, var: &str, token: &str) -> Client {
    // SAFETY: each test uses its own variable name.
    unsafe { std::env::set_var(var, token) };
    Client::new(&A2aRemoteConfig {
        url: base.into(),
        auth: Some(format!("env:{var}")),
        api_key_header: None,
        description: None,
        timeout_secs: 20,
    })
    .unwrap()
}
fn code(error: anyhow::Error) -> i32 {
    error
        .downcast_ref::<RpcError>()
        .map(|e| e.code)
        .unwrap_or_else(|| panic!("not an RPC error: {error:#}"))
}
fn immediate(text: &str) -> SendMessageRequest {
    SendMessageRequest {
        message: Message::user(text),
        configuration: Some(SendConfiguration {
            return_immediately: true,
            ..Default::default()
        }),
        extra: Extra::new(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn send_get_list_cancel_and_artifacts() {
    let server = spawn(
        Persistence::new(":memory:").unwrap(),
        Arc::new(EchoExecutor),
    )
    .await
    .unwrap();
    let client = remote(&server.base, "A2A_T1_ALICE", ALICE);
    let card = client.card().await.unwrap();
    assert!(card.capabilities.streaming);
    assert!(
        !card.capabilities.push_notifications,
        "push is not advertised"
    );
    assert_eq!(card.supported_interfaces.len(), 1);

    let StreamResponse::Task(task) = client.send_text("hello").await.unwrap() else {
        panic!()
    };
    assert_eq!(task.status.state, TaskState::Completed);
    assert_eq!(task.text(), "echo: hello");
    let fetched = client.get(&task.id, Some(0)).await.unwrap();
    assert_eq!(fetched.history.as_ref().map(Vec::len), Some(0));
    assert_eq!(
        fetched.artifacts.as_ref().unwrap()[0].parts[0]
            .text
            .as_deref(),
        Some("echo: hello")
    );

    let StreamResponse::Task(slow) = client.send(immediate("slow")).await.unwrap() else {
        panic!()
    };
    assert!(!slow.status.state.terminal());
    let canceled = client.cancel(&slow.id).await.unwrap();
    assert_eq!(canceled.status.state, TaskState::Canceled);
    assert_eq!(
        client.get(&slow.id, None).await.unwrap().status.state,
        TaskState::Canceled,
        "terminal state is preserved"
    );
    assert_eq!(code(client.cancel(&slow.id).await.unwrap_err()), -32002);

    let page = client
        .list(ListTasksRequest {
            page_size: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(page.total_size, 2);
    assert_eq!(page.tasks.len(), 1);
    assert!(
        page.tasks[0].artifacts.is_none(),
        "artifacts are omitted unless requested"
    );
    assert_eq!(page.next_page_token, "1");
    let rest = client
        .list(ListTasksRequest {
            page_token: page.next_page_token,
            include_artifacts: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(rest.next_page_token, "");
    let done = client
        .list(ListTasksRequest {
            status: Some(TaskState::Completed),
            include_artifacts: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(done.tasks[0].id, task.id);
    assert!(done.tasks[0].artifacts.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_is_ordered_and_ends_at_the_terminal_event() {
    let server = spawn(
        Persistence::new(":memory:").unwrap(),
        Arc::new(EchoExecutor),
    )
    .await
    .unwrap();
    let client = remote(&server.base, "A2A_T2_ALICE", ALICE);
    let events: Vec<_> = client
        .send_stream(SendMessageRequest {
            message: Message::user("stream me"),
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
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| match e {
            StreamResponse::Task(_) => "task",
            StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Working => "working",
            StreamResponse::ArtifactUpdate(_) => "artifact",
            StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Completed => {
                "completed"
            },
            _ => "other",
        })
        .collect();
    assert_eq!(kinds, ["task", "working", "artifact", "completed"]);

    let StreamResponse::Task(slow) = client.send(immediate("slow")).await.unwrap() else {
        panic!()
    };
    let mut subscription = client.subscribe(&slow.id).await.unwrap();
    let StreamResponse::Task(first) = subscription.next().await.unwrap().unwrap() else {
        panic!("first event is the task")
    };
    assert_eq!(first.id, slow.id);
    client.cancel(&slow.id).await.unwrap();
    let mut last = None;
    while let Some(event) = subscription.next().await {
        last = Some(event.unwrap());
    }
    let Some(StreamResponse::StatusUpdate(update)) = last else {
        panic!()
    };
    assert_eq!(update.status.state, TaskState::Canceled);
    assert_eq!(
        code(client.subscribe(&slow.id).await.err().unwrap()),
        -32004,
        "terminal tasks cannot be subscribed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn input_required_continues_the_same_task_and_context() {
    let server = spawn(
        Persistence::new(":memory:").unwrap(),
        Arc::new(EchoExecutor),
    )
    .await
    .unwrap();
    let client = remote(&server.base, "A2A_T3_ALICE", ALICE);
    let StreamResponse::Task(task) = client.send_text("ask me").await.unwrap() else {
        panic!()
    };
    assert_eq!(task.status.state, TaskState::InputRequired);
    assert_eq!(task.status.message.as_ref().unwrap().text(), "Which one?");
    let StreamResponse::Task(done) = client.continue_task(&task, "the blue one").await.unwrap()
    else {
        panic!()
    };
    assert_eq!(
        (done.id.as_str(), done.context_id.as_str()),
        (task.id.as_str(), task.context_id.as_str())
    );
    assert_eq!(done.status.state, TaskState::Completed);
    assert_eq!(done.text(), "echo: the blue one");
    assert_eq!(
        code(client.continue_task(&done, "again").await.unwrap_err()),
        -32004,
        "terminal tasks accept no input"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tasks_and_contexts_are_owner_scoped_and_message_ids_are_idempotent() {
    let server = spawn(
        Persistence::new(":memory:").unwrap(),
        Arc::new(EchoExecutor),
    )
    .await
    .unwrap();
    let alice = remote(&server.base, "A2A_T4_ALICE", ALICE);
    let bob = remote(&server.base, "A2A_T4_BOB", BOB);
    let request = SendMessageRequest {
        message: Message::user("once"),
        configuration: None,
        extra: Extra::new(),
    };
    let StreamResponse::Task(first) = alice.send(request.clone()).await.unwrap() else {
        panic!()
    };
    let StreamResponse::Task(again) = alice.send(request.clone()).await.unwrap() else {
        panic!()
    };
    assert_eq!(
        first.id, again.id,
        "a repeated messageId returns the original task"
    );
    assert_eq!(alice.list(Default::default()).await.unwrap().total_size, 1);

    assert_eq!(code(bob.get(&first.id, None).await.unwrap_err()), -32001);
    assert_eq!(code(bob.cancel(&first.id).await.unwrap_err()), -32001);
    assert_eq!(bob.list(Default::default()).await.unwrap().total_size, 0);
    let mut joined = Message::user("join");
    joined.context_id = Some(first.context_id.clone());
    let err = bob
        .send(SendMessageRequest {
            message: joined,
            configuration: None,
            extra: Extra::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(
        code(err),
        -32001,
        "another principal's context is not visible"
    );
    let StreamResponse::Task(bobs) = bob.send(request).await.unwrap() else {
        panic!()
    };
    assert_ne!(bobs.id, first.id, "message ids are scoped per principal");
}

#[tokio::test(flavor = "multi_thread")]
async fn auth_version_push_and_unknown_methods() {
    let server = spawn(
        Persistence::new(":memory:").unwrap(),
        Arc::new(EchoExecutor),
    )
    .await
    .unwrap();
    let http = reqwest::Client::new();
    let body = json!({"jsonrpc":"2.0","id":1,"method":"ListTasks","params":{}});
    let endpoint = format!("{}/a2a", server.base);
    let response = http
        .post(&endpoint)
        .header("A2A-Version", "1.0")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let response = http
        .post(&endpoint)
        .bearer_auth("wrong")
        .header("A2A-Version", "1.0")
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let card = http
        .get(format!("{}/.well-known/agent-card.json", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(card.status(), 200, "the public card needs no credentials");
    let card: Value = card.json().await.unwrap();
    assert!(card["securitySchemes"]["bearer"]["httpAuthSecurityScheme"].is_object());

    let old: Value = http
        .post(&endpoint)
        .bearer_auth(ALICE)
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        old["error"]["code"], -32009,
        "a missing version header means 0.3"
    );
    let unknown: Value = http
        .post(&endpoint)
        .bearer_auth(ALICE)
        .header("A2A-Version", "1.0")
        .json(&json!({"jsonrpc":"2.0","id":"x","method":"message/send","params":{}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unknown["error"]["code"], -32601);

    let client = remote(&server.base, "A2A_T5_ALICE", ALICE);
    assert_eq!(
        code(
            client
                .push_config("CreateTaskPushNotificationConfig", json!({}))
                .await
                .unwrap_err()
        ),
        -32003
    );
    for method in [
        "CreateTaskPushNotificationConfig",
        "GetTaskPushNotificationConfig",
        "ListTaskPushNotificationConfigs",
        "DeleteTaskPushNotificationConfig",
    ] {
        assert_eq!(
            code(
                client
                    .call::<Value>(method, json!({"taskId":"t"}))
                    .await
                    .unwrap_err()
            ),
            -32003
        );
    }
    assert_eq!(
        code(
            client
                .call::<Value>("GetExtendedAgentCard", json!({}))
                .await
                .unwrap_err()
        ),
        -32007
    );
    let mut config = SendConfiguration::default();
    config.task_push_notification_config = Some(json!({"url":"https://example.com/hook"}));
    let err = client
        .send(SendMessageRequest {
            message: Message::user("x"),
            configuration: Some(config),
            extra: Extra::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(code(err), -32003);
    let mut message = Message::user("x");
    message.parts = vec![Part {
        text: None,
        raw: None,
        url: Some("https://example.com/f".into()),
        data: None,
        filename: None,
        media_type: None,
        extra: Extra::new(),
    }];
    assert_eq!(
        code(
            client
                .send(SendMessageRequest {
                    message,
                    configuration: None,
                    extra: Extra::new()
                })
                .await
                .unwrap_err()
        ),
        -32005
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_fails_unfinished_tasks_without_replaying_them() {
    let persistence = Persistence::new(":memory:").unwrap();
    let task = Task {
        id: "t-restart".into(),
        context_id: "c".into(),
        status: TaskStatus::new(TaskState::Working),
        artifacts: None,
        history: Some(vec![Message::user("do something")]),
        extra: Extra::new(),
    };
    persistence
        .a2a_task_put(
            &task.id,
            "c",
            "alice",
            &task.status.state.wire(),
            false,
            &serde_json::to_string(&task).unwrap(),
        )
        .unwrap();
    let done = Task {
        id: "t-done".into(),
        status: TaskStatus::new(TaskState::Completed),
        ..task.clone()
    };
    persistence
        .a2a_task_put(
            &done.id,
            "c",
            "alice",
            &done.status.state.wire(),
            true,
            &serde_json::to_string(&done).unwrap(),
        )
        .unwrap();
    let server = spawn(persistence.clone(), Arc::new(EchoExecutor))
        .await
        .unwrap();
    let client = remote(&server.base, "A2A_T6_ALICE", ALICE);
    let restarted = client.get("t-restart", None).await.unwrap();
    assert_eq!(restarted.status.state, TaskState::Failed);
    assert!(
        restarted
            .status
            .message
            .unwrap()
            .text()
            .contains("not replayed")
    );
    assert_eq!(
        client.get("t-done", None).await.unwrap().status.state,
        TaskState::Completed
    );
    assert!(persistence.a2a_nonterminal_tasks().unwrap().is_empty());
}

#[test]
fn callbacks_must_be_explicitly_allowlisted() {
    let allow = vec![
        "https://hooks.example.com/a2a".to_string(),
        "http://127.0.0.1:9000/cb".to_string(),
    ];
    assert!(server::validate_callback("https://hooks.example.com/a2a/task-1", &allow).is_ok());
    assert!(server::validate_callback("http://127.0.0.1:9000/cb", &allow).is_ok());
    for bad in [
        "https://hooks.example.com/a2a-evil",
        "https://hooks.example.com.evil.net/a2a",
        "http://hooks.example.com/a2a",
        "https://10.0.0.5/a2a",
        "https://169.254.169.254/latest",
        "https://user:pw@hooks.example.com/a2a",
        "https://hooks.example.com/a2a?x=1",
        "file:///etc/passwd",
    ] {
        assert!(server::validate_callback(bad, &allow).is_err(), "{bad}");
    }
}

#[test]
fn client_refuses_insecure_or_credentialed_urls() {
    for url in [
        "http://example.com",
        "https://u:p@example.com",
        "ftp://example.com",
    ] {
        assert!(
            Client::new(&A2aRemoteConfig {
                url: url.into(),
                auth: None,
                api_key_header: None,
                description: None,
                timeout_secs: 5
            })
            .is_err(),
            "{url}"
        );
    }
}
