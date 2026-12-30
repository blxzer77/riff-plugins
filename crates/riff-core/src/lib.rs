//! Shared platform kernel for `riff`: `$RIFF_HOME`, configuration, locked state,
//! workspace snapshotting, privacy-safe telemetry, HTTP transport, and the
//! closed-set Decision Provider.

pub mod decision;
pub mod git_guard;
pub mod home;
pub mod net;
pub mod policy;
pub mod runtime;
pub mod service_health;
pub mod settings;
pub mod state;
pub mod telemetry;
pub mod workspace;

#[cfg(any(test, feature = "test-support"))]
pub mod test_env;
