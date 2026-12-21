//! Headless Dioxus `VirtualDom` -> `ViewNode` -> `ratatui` rendering bridge.
//!
//! Vendored from `geoffsee/muxox` (`crates/tui-bridge` and `crates/muxox-core/src/utils.rs`,
//! MIT License, Copyright (c) 2025 Geoff Seemueller) and extended with rich scrollable panels,
//! cursor/selection-aware editor boxes, floating slash-command popups, three-zone status bars,
//! and a reusable `DioxusTuiBridge` driver for `spec-ai`.

pub mod ansi;
pub mod bridge;
pub mod render;
pub mod view;

pub use ansi::ansi_to_line;
pub use bridge::{DioxusTuiBridge, ViewportSize, emit_view, use_bridge_state, use_viewport};
pub use render::render_view;
pub use view::*;

#[cfg(test)]
mod render_tests;
