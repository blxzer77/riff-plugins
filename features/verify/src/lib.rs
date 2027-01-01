//! `riff-verify`: deterministic verification runtime, acceptance contracts,
//! loopback probes (HTTP, TCP, command, file, SQLite, service-restart, headless
//! Chrome CDP DOM), evidence bundles, and diff-bound delivery gates.

pub mod browser;
pub mod cache;
pub mod canary;
pub mod cli;
pub mod contract;
pub mod evidence;
pub mod feedback;
pub mod gate;
pub mod harness;
pub mod insights;
pub mod observe;
pub mod overlay;
pub mod probe;
pub mod process;
pub mod remote;
pub mod review;
pub mod runner;
pub mod scheduler;
pub mod session_mutations;
pub mod trust;
