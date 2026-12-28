use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde_json::{Map, Value, json};

use hermes_kakao_mcp::config::{Settings, load_settings};
use hermes_kakao_mcp::errors::{Error, Result};
use hermes_kakao_mcp::server;
use hermes_kakao_mcp::service::KakaoService;

/// Restricted Hermes KakaoTalk MCP bridge
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Path to local JSON config
    #[arg(long)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check config, bridge and KakaoTalk process
    Doctor,
    /// Print only the pending schedule candidate count
    ScheduleCandidateCount,
    /// Read RAM-only backend watcher status without content
    BackendStatus,
    /// Validate config without reading KakaoTalk
    ValidateConfig,
    /// Run stdio MCP server
    Serve,
}

/// Same key order as the Python edition's `sort_keys=True`.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let mut fields: Vec<(String, Value)> = fields
                .into_iter()
                .map(|(key, value)| (key, sorted(value)))
                .collect();
            fields.sort_by(|left, right| left.0.cmp(&right.0));
            Value::Object(Map::from_iter(fields))
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

fn print_json(value: Value) {
    println!("{:#}", sorted(value));
}

fn validated(settings: &Settings) -> Value {
    json!({
        "ok": true,
        "config_path": settings.config_path.to_string_lossy(),
        "adapter": settings.adapter.as_str(),
        "send_enabled": settings.send_enabled,
        "auto_reply_enabled": settings.auto_reply_enabled,
        "schedule_automation_enabled": settings.schedule_automation_enabled,
        "allowed_room_count": settings.enabled_rooms().count(),
        "backend_collector_enabled": settings.backend_enabled(),
        "backend_room_count":
            settings.backend_collector.as_ref().map_or(0, |backend| backend.room_ids.len()),
    })
}

fn report(command: &Command, config: Option<&Path>) -> Result<Value> {
    let settings = load_settings(config)?;
    if let Command::ValidateConfig = command {
        return Ok(validated(&settings));
    }
    let mut service = KakaoService::from_settings(settings)?;
    match command {
        Command::Doctor => service.health(),
        Command::ScheduleCandidateCount => service.schedule_candidate_count(),
        Command::BackendStatus => service.backend_status(),
        Command::ValidateConfig | Command::Serve => unreachable!("handled before the service"),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Command::Serve = cli.command {
        return match server::serve(cli.config) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => {
                eprintln!("hermes-kakao-mcp: stdio server failed");
                ExitCode::FAILURE
            }
        };
    }
    match report(&cli.command, cli.config.as_deref()) {
        Ok(value) => {
            print_json(value);
            ExitCode::SUCCESS
        }
        Err(error @ Error::Bridge(_)) => {
            print_json(error.to_json());
            ExitCode::from(2)
        }
        Err(Error::Internal(_)) => {
            eprintln!("hermes-kakao-mcp: unexpected local error");
            ExitCode::FAILURE
        }
    }
}
