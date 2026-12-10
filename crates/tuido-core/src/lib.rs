//! Shared types, paths, git context and service client for tuido.

pub mod client;
pub mod config;
pub mod context;
pub mod error;
pub mod exec;
pub mod model;
pub mod paths;
pub mod protocol;
pub mod telemetry;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;
pub mod tree;

pub use error::{Error, Result};
