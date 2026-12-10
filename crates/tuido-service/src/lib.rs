//! tuido-service: the single writer of `tuido.db`, serving clients over a Unix socket.

pub mod agents;
pub mod error;
pub mod herdr;
pub mod ideas;
pub mod liveness;
pub mod metrics;
pub mod resources;
pub mod server;
pub mod store;
pub mod upgrade;
pub mod watcher;

pub use error::ServiceError;
