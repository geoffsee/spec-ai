//! Agent Client Protocol (ACP) v1 compatibility layer for Spec-AI.
//!
//! Exposes Spec-AI's [`spec_ai_core::agent::AgentEngine`] and project-scoped
//! session persistence over the standard ACP JSON-RPC 2.0 protocol used by
//! editors and IDEs such as Zed, JetBrains, and VS Code.

pub mod convert;
pub mod server;

pub use agent_client_protocol;
pub use server::{AcpServer, AcpServerOptions};
