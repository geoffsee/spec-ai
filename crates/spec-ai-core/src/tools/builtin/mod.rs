pub mod audio_transcription;
pub mod bash;
pub mod calculator;
pub mod echo;
pub mod file_edit;
pub mod file_extract;
pub mod file_read;
pub mod file_write;
pub mod generate_code;
pub mod graph;
pub mod grep;
pub(crate) mod process;
pub mod prompt;
pub mod rg;
pub mod search;
pub mod shell;
pub mod skill;

#[cfg(feature = "api")]
pub mod web_search;

#[cfg(feature = "web-scraping")]
pub mod web_scraper;

#[cfg(any(feature = "api", feature = "web-scraping"))]
pub mod web;

#[cfg(feature = "api")]
pub mod mesh_communication;

#[cfg(feature = "api")]
pub mod collective;

pub use audio_transcription::AudioTranscriptionTool;
pub use bash::BashTool;
pub use calculator::MathTool;
pub use echo::EchoTool;
pub use file_edit::FileEditTool;
pub use file_extract::FileExtractTool;
pub use file_read::FileReadTool;
pub use file_write::FileWriteTool;
pub use generate_code::GenerateCodeTool;
pub use graph::GraphTool;
pub use grep::GrepTool;
pub use prompt::{PromptUserTool, set_frontend_owns_terminal};
pub use rg::RgTool;
pub use search::SearchTool;
pub use shell::ShellTool;
pub use skill::ActivateSkillTool;

#[cfg(feature = "api")]
pub use web_search::WebSearchTool;

#[cfg(feature = "web-scraping")]
pub use web_scraper::WebScraperTool;

#[cfg(any(feature = "api", feature = "web-scraping"))]
pub use web::WebTool;

#[cfg(feature = "api")]
pub use mesh_communication::{GetMessagesTool, QueryMeshTool, SendMessageTool};

#[cfg(feature = "api")]
pub use collective::{
    CastVoteTool, CreateWorkflowTool, DelegateTaskTool, QueryCapabilitiesTool,
    ReportStageResultTool, ShareCapabilitiesTool, ShareStrategyTool, SubmitProposalTool,
};

/// Re-runs one test from this binary with stdin held open as a pipe and returns its stdout.
#[cfg(test)]
pub(crate) fn stdin_probe(test_name: &str) -> String {
    use std::process::{Command, Stdio};
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([test_name, "--exact", "--nocapture", "--test-threads=1"])
        .env("SPEC_AI_STDIN_PROBE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _open_stdin = child.stdin.take();
    let output = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&output.stdout).into_owned()
}
