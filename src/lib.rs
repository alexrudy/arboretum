pub mod config;
pub mod db;
pub mod handlers;
pub mod level;
pub mod otlp;
pub mod query;
pub mod server;
pub mod web;

#[cfg(feature = "tui")]
pub mod tui;

/// The package version and the git commit it was built from.
///
/// Uncommitted changes are not reflected in the commit hash.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("VERGEN_GIT_SHA"), ")");
