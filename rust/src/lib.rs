//! Restricted, read-only KakaoTalk PC MCP bridge for Hermes.

pub mod adapters;
pub mod attachments;
pub mod backend_crypto;
pub mod backend_v2;
pub mod backend_watch;
pub mod config;
pub mod errors;
pub mod extract;
pub mod fingerprint;
pub mod history_cache;
pub mod models;
pub mod parser;
pub mod room_setup;
pub mod schedule_gate;
pub mod server;
pub mod service;
pub mod state;
pub mod text;
pub mod watcher;
pub mod webhook;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
