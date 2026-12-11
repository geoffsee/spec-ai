use std::ffi::{CStr, CString, c_char};
use std::ptr;

use spec_ai_sdk::c_abi::{
    spec_ai_sdk_session_close, spec_ai_sdk_session_prompt, spec_ai_sdk_string_free,
};
use spec_ai_sdk::{SdkError, default_session_config, open_session, sdk_version};

const MOCK_RESPONSE: &str = "This is a mock response from the test provider.";

#[test]
fn default_config_and_version_match_the_crate() {
    let config = default_session_config();
    assert!(config.config_path.is_none());
    assert!(config.project_dir.is_none());
    assert_eq!(sdk_version(), env!("CARGO_PKG_VERSION"));
}

#[test]
fn open_session_rejects_blank_and_missing_config_paths() {
    let blank = open_session(spec_ai_sdk::SessionConfig {
        config_path: Some("   ".to_string()),
        project_dir: None,
    });
    match blank {
        Err(SdkError::InvalidConfig { reason }) => {
            assert!(
                reason.contains("config_path"),
                "expected config_path in error, got: {reason}"
            );
        },
        other => panic!("expected InvalidConfig, got {other:?}"),
    }

    let missing = open_session(spec_ai_sdk::SessionConfig {
        config_path: Some("/tmp/spec-ai-sdk-does-not-exist.toml".to_string()),
        project_dir: None,
    });
    match missing {
        Err(SdkError::InvalidConfig { reason }) => {
            assert!(
                reason.contains("config file not found"),
                "expected missing-file context, got: {reason}"
            );
        },
        other => panic!("expected InvalidConfig, got {other:?}"),
    }
}

#[test]
fn c_abi_rejects_null_session_handle() {
    let mut prompt_err: *mut c_char = ptr::null_mut();
    let instruction = CString::new("hello").expect("instruction");
    // SAFETY: NULL handle with a valid instruction and writable error slot.
    let prompt = unsafe {
        spec_ai_sdk_session_prompt(ptr::null(), instruction.as_ptr(), &raw mut prompt_err)
    };
    assert!(prompt.is_null());
    assert!(!prompt_err.is_null());
    // SAFETY: `prompt_err` was allocated by `spec_ai_sdk_session_prompt`.
    let prompt_msg = unsafe { CStr::from_ptr(prompt_err) }
        .to_str()
        .expect("utf-8")
        .to_owned();
    assert!(prompt_msg.contains("session handle must not be null"));
    // SAFETY: freeing the allocated error string once.
    unsafe { spec_ai_sdk_string_free(prompt_err) };

    let mut close_err: *mut c_char = ptr::null_mut();
    // SAFETY: NULL handle with a writable error slot.
    let rc = unsafe { spec_ai_sdk_session_close(ptr::null(), &raw mut close_err) };
    assert_eq!(rc, -1);
    assert!(!close_err.is_null());
    // SAFETY: freeing the allocated error string once.
    unsafe { spec_ai_sdk_string_free(close_err) };
}

#[test]
fn mock_session_returns_canned_response_and_closes() {
    let root = tempfile::tempdir().expect("tempdir");
    let project = root.path().join("project");
    std::fs::create_dir_all(&project).expect("project dir");
    let catalog = root.path().join("catalog.db");
    let config_path = root.path().join("spec-ai.config.toml");
    let catalog_display = catalog.display().to_string();
    std::fs::write(
        &config_path,
        format!(
            r#"[model]
provider = "mock"

[database]
path = "{catalog_display}"

[skills]
enabled = false

[audio]
speak_responses = false
provider = "mock"
"#
        ),
    )
    .expect("write config");

    let session = open_session(spec_ai_sdk::SessionConfig {
        config_path: Some(config_path.display().to_string()),
        project_dir: Some(project.display().to_string()),
    })
    .expect("open mock session");

    let result = session.prompt("hello".to_string()).expect("prompt");
    assert_eq!(result.response, MOCK_RESPONSE);
    assert!(!result.run_id.is_empty());

    session.close().expect("first close");
    session.close().expect("second close");
}
