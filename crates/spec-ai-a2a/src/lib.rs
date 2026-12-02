//! A2A v1.0.0, JSON-RPC binding only. The adapter never depends on an agent
//! engine: callers supply an executor and an authentication function.
pub mod client;
pub mod server;
pub mod testing;
pub mod types;
pub use client::Client;
pub use server::{ExecutionResult, Executor, Server};
pub use types::*;
