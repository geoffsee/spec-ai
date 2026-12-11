mod backend;
mod handlers;
mod models;
mod state;
mod ui;

use anyhow::Result;
use backend::{BackendEvent, BackendHandle, BackendRequest, spawn_backend};
use handlers::{handle_event, on_tick};
use spec_ai_core::agent::EngineType;
use spec_ai_core::config::ApprovalMode;
use spec_ai_tui::{
    app::{App, AppRunner},
    buffer::Buffer,
    event::Event,
    geometry::Rect,
};
use state::AppState;
use std::path::PathBuf;
use std::sync::Mutex;

struct SpecAiTuiApp {
    backend_tx: tokio::sync::mpsc::UnboundedSender<BackendRequest>,
    backend_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<BackendEvent>>>,
}

impl SpecAiTuiApp {
    fn new(handle: BackendHandle) -> Self {
        Self {
            backend_tx: handle.request_tx,
            backend_rx: Mutex::new(Some(handle.event_rx)),
        }
    }
}

impl App for SpecAiTuiApp {
    type State = AppState;

    fn init(&self) -> Self::State {
        let rx = self
            .backend_rx
            .lock()
            .expect("backend receiver poisoned")
            .take()
            .expect("backend receiver already taken");
        AppState::new(rx)
    }

    fn handle_event(&mut self, event: Event, state: &mut Self::State) -> bool {
        handle_event(event, state, &self.backend_tx)
    }

    fn on_tick(&mut self, state: &mut Self::State) {
        on_tick(state);
    }

    fn render(&self, state: &Self::State, area: Rect, buf: &mut Buffer) {
        ui::render(state, area, buf);
    }
}

/// Run the spec-ai TUI app, optionally providing an explicit config path.
pub async fn run_tui(config_path: Option<PathBuf>) -> Result<()> {
    run_tui_with_engine(config_path, None).await
}

/// Run the TUI with an optional engine override.
pub async fn run_tui_with_engine(
    config_path: Option<PathBuf>,
    engine: Option<EngineType>,
) -> Result<()> {
    run_tui_with_overrides(config_path, engine, None).await
}

/// Run the TUI with optional invocation-level engine and approval overrides.
pub async fn run_tui_with_overrides(
    config_path: Option<PathBuf>,
    engine: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
) -> Result<()> {
    run_tui_with_options(config_path, engine, approval_override, None).await
}

/// Run the TUI, optionally resuming a saved session by ID.
pub async fn run_tui_with_options(
    config_path: Option<PathBuf>,
    engine: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
    resume: Option<String>,
) -> Result<()> {
    let _span = tracing::info_span!("tui.turn").entered();
    spec_ai_core::tools::builtin::set_frontend_owns_terminal(true);
    let backend = spawn_backend(config_path, engine, approval_override, resume)?;
    let request_tx = backend.request_tx.clone();
    let exit_summary = backend.exit_summary.clone();
    let app = SpecAiTuiApp::new(backend);
    let mut runner = AppRunner::new(app)?;
    let result = runner.run().await;
    // Exit follows the session contract: owned jobs are cleaned up first.
    let (done, wait) = tokio::sync::oneshot::channel();
    if request_tx.send(BackendRequest::Shutdown { done }).is_ok() {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(15), wait).await;
    }
    // The runner has restored the terminal, so this stays visible after exit.
    if let Some(summary) = exit_summary.lock().unwrap().take() {
        eprintln!("{summary}");
    }
    result?;
    Ok(())
}
