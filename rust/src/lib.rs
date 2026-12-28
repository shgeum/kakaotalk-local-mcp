//! Restricted KakaoTalk PC MCP bridge for Hermes.

pub mod adapters;
pub mod config;
pub mod errors;
pub mod fingerprint;
pub mod models;
pub mod operations;
pub mod parser;
pub mod schedule_gate;
pub mod server;
pub mod service;
pub mod state;
pub mod text;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
