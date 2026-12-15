//! CLI subcommands owned by the `riff-web` feature (`riff web` and web hooks).
//!
//! Platform-level commands (`init`, `prompt`, `setup`, `doctor`, `mcp`) live in
//! the top-level `crates/riff` binary crate.

pub mod decisions;
pub mod doctor;
pub mod hook;
pub mod web;
