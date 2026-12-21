# spec-ai-tui-app

Interactive terminal UI application for `spec-ai` built on the 3-layer Dioxus `VirtualDom` -> `ViewNode` -> `Ratatui` bridge (`spec-ai-tui-bridge`, vendored and extended from `geoffsee/muxox`).

## Architecture

```
Layer 1 (Dioxus VirtualDom):  ui::tui_root() reads AppState + ViewportSize
                                    │
                                    ▼
Layer 2 (View Model):         spec_ai_tui_bridge::ViewNode declarative tree
                                    │
                                    ▼
Layer 3 (Ratatui Renderer):   spec_ai_tui_bridge::render_view(&mut ratatui::Frame, ...)
```

```
spec-ai-tui-app
├── backend.rs    # Async backend bridging CliState / spec-ai-core via mpsc channels
├── handlers.rs   # Keyboard, paste, slash-command, and clipboard event handlers
├── lib.rs        # LocalSet + DioxusTuiBridge + ratatui::Terminal reactive event loop
├── models.rs     # Data models for chat messages and tool activities
├── state.rs      # Application state and BackendEvent reducer
└── ui.rs         # Headless Dioxus root component producing ViewNode trees
```

## Running

The TUI can be launched via the `run_tui` function:

```rust
use spec_ai_tui_app::run_tui;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    run_tui(None).await
}
```

Or with an explicit config path:

```rust
use spec_ai_tui_app::run_tui;
use std::path::PathBuf;

run_tui(Some(PathBuf::from("~/.spec-ai/spec-ai.config.toml"))).await?;
```
