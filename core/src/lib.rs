#![deny(clippy::unwrap_used, clippy::expect_used)]

pub mod config;
pub mod error;
pub mod keychain;
pub mod llm_client;
pub mod net;
pub mod notify;
pub mod proc;
pub mod redact;
pub mod state;
pub mod store;

pub use error::{CoreError, Result};
pub use rusqlite;
