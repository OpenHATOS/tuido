//! Shared types, paths, git context and service client for tuido.

pub mod client;
pub mod config;
pub mod context;
pub mod error;
pub mod model;
pub mod paths;
pub mod protocol;

pub use error::{Error, Result};
