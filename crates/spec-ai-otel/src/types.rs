//! Shared telemetry vocabulary: the enums used as bounded span/metric
//! attribute values across the workspace.
//!
//! This module is the single place to add or extend a shared enum. Rules:
//!
//! * every enum is `Copy`, has a stable lowercase [`Display`](std::fmt::Display)
//!   form (used verbatim as the attribute value), and an `as_str` for use in
//!   `KeyValue` without formatting,
//! * variants are additive-only: renaming a variant breaks existing
//!   dashboards and queries, so extend, never rename,
//! * crate-local vocabularies (command variants, event kinds, providers) stay
//!   in their owning crate; only cross-cutting values live here.

/// The telemetry signal a failure relates to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignalKind {
    /// Trace (span) signal.
    Traces,
    /// Metric signal.
    Metrics,
    /// Log signal.
    Logs,
}

impl SignalKind {
    /// The stable attribute value for this signal.
    pub const fn as_str(self) -> &'static str {
        match self {
            SignalKind::Traces => "traces",
            SignalKind::Metrics => "metrics",
            SignalKind::Logs => "logs",
        }
    }
}

impl std::fmt::Display for SignalKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The lifecycle operation that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignalOperation {
    /// A flush of buffered telemetry.
    ForceFlush,
    /// A shutdown of the signal's provider.
    Shutdown,
}

impl SignalOperation {
    /// The stable attribute value for this operation.
    pub const fn as_str(self) -> &'static str {
        match self {
            SignalOperation::ForceFlush => "force_flush",
            SignalOperation::Shutdown => "shutdown",
        }
    }
}

impl std::fmt::Display for SignalOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The outcome of an instrumented operation, for the `outcome` attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    /// The operation completed successfully.
    Success,
    /// The operation failed with an error.
    Error,
    /// The operation was cancelled before completion.
    Cancelled,
}

impl Outcome {
    /// The stable attribute value for this outcome.
    pub const fn as_str(self) -> &'static str {
        match self {
            Outcome::Success => "success",
            Outcome::Error => "error",
            Outcome::Cancelled => "cancelled",
        }
    }
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
