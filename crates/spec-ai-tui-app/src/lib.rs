mod backend;
mod handlers;
mod models;
mod state;
mod ui;

use anyhow::Result;
use backend::{BackendHandle, BackendRequest, spawn_backend};
use crossterm::{
    cursor::{Hide, Show},
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        EventStream, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures::StreamExt;
use handlers::{handle_event, on_tick};
use ratatui::{Terminal, backend::CrosstermBackend};
use spec_ai_core::agent::EngineType;
use spec_ai_core::config::ApprovalMode;
use spec_ai_tui::event::{Event, KeyCode, KeyModifiers};
use spec_ai_tui_bridge::DioxusTuiBridge;
use state::AppState;
use std::io::{self, Stdout};
use std::path::PathBuf;
use std::time::Duration;

/// RAII terminal guard that enables raw mode, alternate screen, hidden cursor,
/// bracketed paste, and mouse capture, restoring the terminal on normal exit,
/// error, or panic.
struct TerminalSessionGuard;

impl TerminalSessionGuard {
    fn enter(stdout: &mut Stdout) -> io::Result<Self> {
        enable_raw_mode()?;
        if let Err(err) = execute!(
            stdout,
            EnterAlternateScreen,
            Hide,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        Ok(Self)
    }
}

impl Drop for TerminalSessionGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            DisableMouseCapture,
            DisableBracketedPaste,
            Show,
            LeaveAlternateScreen
        );
        let _ = disable_raw_mode();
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

/// Run the TUI via the headless Dioxus `VirtualDom` -> `ViewNode` -> `ratatui` bridge,
/// optionally resuming a saved session by ID.
pub async fn run_tui_with_options(
    config_path: Option<PathBuf>,
    engine: Option<EngineType>,
    approval_override: Option<ApprovalMode>,
    resume: Option<String>,
) -> Result<()> {
    let _span = tracing::info_span!("tui.turn").entered();
    spec_ai_core::tools::builtin::set_frontend_owns_terminal(true);

    let BackendHandle {
        request_tx,
        mut event_rx,
        exit_summary,
    } = spawn_backend(config_path, engine, approval_override, resume)?;

    let local = tokio::task::LocalSet::new();
    let run_result: Result<()> = local
        .run_until(async {
            let mut stdout = io::stdout();
            let _guard = TerminalSessionGuard::enter(&mut stdout)?;
            let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

            // Forward reactive backend events into AppState's receiver so wakeups
            // are immediate (zero tick polling latency) while keeping AppState::new unchanged.
            let (state_event_tx, state_event_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut state = AppState::new(state_event_rx);
            while let Ok(ev) = event_rx.try_recv() {
                let _ = state_event_tx.send(ev);
            }
            state.drain_backend_events();

            let mut bridge = DioxusTuiBridge::new(state, ui::tui_root);
            bridge.draw(&mut terminal)?;

            let mut term_events = EventStream::new();
            let mut tick_interval = tokio::time::interval(Duration::from_millis(100));
            tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                let mut needs_draw = false;
                let mut force_clear = false;

                tokio::select! {
                    maybe_term = term_events.next() => {
                        match maybe_term {
                            Some(Ok(ct_event)) => {
                                let event: Event = ct_event.into();
                                if matches!(
                                    &event,
                                    Event::Key(k)
                                        if k.modifiers.contains(KeyModifiers::CONTROL)
                                            && k.code == KeyCode::Char('l')
                                ) {
                                    force_clear = true;
                                }
                                let is_non_scroll_mouse = matches!(
                                    &event,
                                    Event::Mouse(mouse)
                                        if !matches!(
                                            mouse.kind,
                                            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                                        )
                                );
                                let keep_running = {
                                    let mut st = bridge.state_mut();
                                    handle_event(event, &mut st, &request_tx)
                                };
                                if !keep_running {
                                    break;
                                }
                                if !is_non_scroll_mouse {
                                    needs_draw = true;
                                }
                            },
                            Some(Err(_)) | None => break,
                        }
                    }
                    Some(backend_ev) = event_rx.recv() => {
                        let _ = state_event_tx.send(backend_ev);
                        while let Ok(more) = event_rx.try_recv() {
                            let _ = state_event_tx.send(more);
                        }
                        let quit = {
                            let mut st = bridge.state_mut();
                            st.drain_backend_events();
                            st.quit
                        };
                        if quit {
                            break;
                        }
                        needs_draw = true;
                    }
                    _ = tick_interval.tick() => {
                        let (was_busy, is_busy, quit) = {
                            let mut st = bridge.state_mut();
                            let was_busy = st.busy;
                            on_tick(&mut st);
                            (was_busy, st.busy, st.quit)
                        };
                        if quit {
                            break;
                        }
                        // Only rebuild Dioxus + repaint Ratatui on idle ticks when
                        // animating the busy spinner / elapsed tool timers.
                        if was_busy || is_busy {
                            needs_draw = true;
                        }
                    }
                }

                if force_clear {
                    terminal.clear()?;
                }
                if needs_draw {
                    bridge.draw(&mut terminal)?;
                }
            }

            Ok(())
        })
        .await;

    // Exit follows the session contract: owned jobs are cleaned up first.
    let (done, wait) = tokio::sync::oneshot::channel();
    if request_tx.send(BackendRequest::Shutdown { done }).is_ok() {
        let _ = tokio::time::timeout(Duration::from_secs(15), wait).await;
    }
    // TerminalSessionGuard has already dropped and restored the terminal,
    // so this stays visible on stderr after exit.
    if let Some(summary) = exit_summary.lock().unwrap().take() {
        eprintln!("{summary}");
    }
    run_result
}
