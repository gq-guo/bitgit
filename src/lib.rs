//! bitgit: git workspaces for many concurrent coding agents.

/// `bitgit --version`: `0.0.3 (<short sha>[-dirty] <commit date>)`, or
/// `0.0.3 (unknown)` when built outside a git checkout (see `build.rs`).
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("BITGIT_COMMIT"), ")");

/// Absolute path of the source directory this binary was built from.
pub const SOURCE_DIR: &str = env!("CARGO_MANIFEST_DIR");

pub mod cli;
pub mod diag;
pub mod error;
pub mod gitx;
pub mod lock;
pub mod paths;
pub mod progress;
pub mod repoid;

// Workspace modules.
pub mod config;
pub mod fsprobe;
pub mod manifest;
pub mod metrics;
pub mod safety;
pub mod ssh;
pub mod store;
pub mod taskclone;
pub mod template;
pub mod update;
