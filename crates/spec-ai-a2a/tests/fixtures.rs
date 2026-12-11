use serde_json::{Value, json};
use spec_ai_a2a::*;

fn round_trip<T: serde::Serialize + serde::de::DeserializeOwned>(fixture: Value) {
    let parsed: T = serde_json::from_value(fixture.clone()).expect("fixture parses");
    assert_eq!(serde_json::to_value(parsed).unwrap(), fixture);
}

#[test]
fn spec_sample_agent_card_round_trips() {
    let card: Value = serde_json::from_str(include_str!("fixtures/agent_card.json")).unwrap();
    round_trip::<AgentCard>(card.clone());
    let parsed: AgentCard = serde_json::from_value(card).unwrap();
    assert_eq!(parsed.supported_interfaces[0].protocol_binding, "JSONRPC");
    assert!(parsed.capabilities.streaming && parsed.capabilities.extended_agent_card);
}

#[test]
fn protocol_objects_round_trip() {
    round_trip::<Message>(json!({"messageId":"m1","contextId":"c1","role":"ROLE_USER",
        "parts":[{"text":"hi"},{"raw":"iVBORw0KGgo=","filename":"diagram.png","mediaType":"image/png"},
                 {"url":"https://example.com/a.pdf","mediaType":"application/pdf"},{"data":{"k":1},"mediaType":"application/json"}],
        "referenceTaskIds":["t0"],"metadata":{"x":true}}));
    let task = json!({"id":"t1","contextId":"c1","status":{"state":"TASK_STATE_COMPLETED","timestamp":"2025-01-01T00:00:00Z"},
        "artifacts":[{"artifactId":"a1","name":"result","parts":[{"text":"done"}]}],
        "history":[{"messageId":"m1","role":"ROLE_USER","parts":[{"text":"hi"}]}]});
    round_trip::<Task>(task.clone());
    round_trip::<StreamResponse>(json!({"task":task}));
    round_trip::<StreamResponse>(
        json!({"statusUpdate":{"taskId":"t1","contextId":"c1","status":{"state":"TASK_STATE_WORKING"}}}),
    );
    round_trip::<StreamResponse>(json!({"artifactUpdate":{"taskId":"t1","contextId":"c1",
        "artifact":{"artifactId":"a1","parts":[{"text":"x"}]},"append":false,"lastChunk":true}}));
    round_trip::<ListTasksResponse>(
        json!({"tasks":[],"nextPageToken":"","pageSize":50,"totalSize":0}),
    );
    for state in [
        "UNSPECIFIED",
        "SUBMITTED",
        "WORKING",
        "COMPLETED",
        "FAILED",
        "CANCELED",
        "INPUT_REQUIRED",
        "REJECTED",
        "AUTH_REQUIRED",
    ] {
        let wire = format!("TASK_STATE_{state}");
        let parsed: TaskState = serde_json::from_value(json!(wire)).unwrap();
        assert_eq!(parsed.wire(), wire);
    }
}

#[test]
fn error_codes_match_the_specification() {
    let cases = [
        (-32001, "TASK_NOT_FOUND"),
        (-32002, "TASK_NOT_CANCELABLE"),
        (-32003, "PUSH_NOTIFICATION_NOT_SUPPORTED"),
        (-32004, "UNSUPPORTED_OPERATION"),
        (-32005, "CONTENT_TYPE_NOT_SUPPORTED"),
        (-32006, "INVALID_AGENT_RESPONSE"),
        (-32007, "EXTENDED_AGENT_CARD_NOT_CONFIGURED"),
        (-32008, "EXTENSION_SUPPORT_REQUIRED"),
        (-32009, "VERSION_NOT_SUPPORTED"),
    ];
    for (code, reason) in cases {
        let error = serde_json::to_value(RpcError::new(code, "x")).unwrap();
        assert_eq!(error["data"][0]["reason"], reason);
        assert_eq!(
            error["data"][0]["@type"],
            "type.googleapis.com/google.rpc.ErrorInfo"
        );
        assert_eq!(error["data"][0]["domain"], "a2a-protocol.org");
    }
}

#[test]
fn part_validity_requires_exactly_one_content_member() {
    assert!(Part::text("x").valid());
    let mut both = Part::text("x");
    both.url = Some("https://e".into());
    assert!(!both.valid());
}
