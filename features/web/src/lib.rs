//! riff web: external search and verbatim page fetch for coding agents.
//!
//! Shared platform facilities (`$RIFF_HOME`, settings, HTTP transport,
//! `DecisionProvider`, and state locks) live in `riff-core` and are re-exported
//! here so internal modules and callers share one namespace.

pub use riff_core::{decision, home, net, runtime, service_health, settings};

pub mod cli;
pub mod rerank;
pub mod state;
pub mod web;

#[cfg(test)]
pub use riff_core::test_env;
