//! tuido-service: the single writer of `tuido.db`, serving clients over a Unix socket.

pub mod error;
pub mod server;
pub mod store;

pub use error::ServiceError;
