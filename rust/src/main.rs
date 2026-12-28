use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use clap::{Parser, Subcommand};
use serde_json::{Map, Value, json};

use hermes_kakao_mcp::adapters::win32::{Timing, Win32KakaoAdapter, native_adapter};
use hermes_kakao_mcp::backend_watch;
use hermes_kakao_mcp::config::{AdapterKind, Settings, load_settings};
use hermes_kakao_mcp::errors::{Error, Result};
use hermes_kakao_mcp::room_setup::{adopt_single_open_room, merge_discovered_rooms};
use hermes_kakao_mcp::service::KakaoService;
use hermes_kakao_mcp::{server, watcher};

/// Restricted, read-only Hermes KakaoTalk MCP bridge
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
    /// Run the version-gated, RAM-only KakaoTalk database watcher
    BackendWatch {
        /// Bootstrap, observe selected rooms once, then exit
        #[arg(long)]
        once: bool,
    },
    /// Read a file from standard input and print the text in it. The watcher runs this
    #[command(hide = true)]
    ExtractText { extension: String },
    /// Validate config without reading KakaoTalk
    ValidateConfig,
    /// Run stdio MCP server
    Serve,
    /// Adopt exactly one open chat locally without printing its title
    AdoptOpenRoom {
        #[arg(long, default_value = "self-test")]
        room_id: String,
        #[arg(long, default_value = "")]
        my_name: String,
        /// Treat the one open room as KakaoTalk's self chat
        #[arg(long)]
        self_chat: bool,
    },
    /// Discover every visible local chat room without printing titles
    ///
    /// Opens each room briefly, which marks its messages as read.
    DiscoverAllRooms {
        /// Merge discovered rooms into the private config
        #[arg(long)]
        apply: bool,
    },
    /// Compare reading speed and results of the fast and careful timing
    ///
    /// Prints no title or message content.
    MeasureRoom {
        #[arg(long)]
        room_id: String,
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=20))]
        rounds: u32,
    },
    /// Run local no-AI watcher
    Watch {
        /// Room id to watch; repeat for more. Default: every watch-ready room
        #[arg(long = "room")]
        rooms: Vec<String>,
        #[arg(long)]
        once: bool,
    },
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
        "send_enabled": false,
        "auto_reply_enabled": settings.auto_reply_enabled,
        "schedule_automation_enabled": settings.schedule_automation_enabled,
        "allowed_room_count": settings.enabled_rooms().count(),
        "backend_collector_enabled": settings.backend_enabled(),
        "backend_room_count":
            settings.backend_collector.as_ref().map_or(0, |backend| backend.room_ids.len()),
    })
}

fn windows_adapter(settings: &Settings) -> Result<Win32KakaoAdapter> {
    if settings.adapter != AdapterKind::Win32 {
        return Err(Error::new(
            "windows_required",
            "This command requires the win32 adapter",
        ));
    }
    native_adapter(Timing::FAST)
}

fn adopt(settings: &Settings, room_id: &str, my_name: &str, self_chat: bool) -> Result<Value> {
    let title = windows_adapter(settings)?.single_open_room_title()?;
    let updated =
        adopt_single_open_room(&settings.config_path, room_id, &title, my_name, self_chat)?;
    let watch_ready = updated
        .enabled_rooms()
        .any(|room| room.room_id == room_id && !room.my_name.is_empty());
    Ok(json!({
        "ok": true,
        "room_id": room_id,
        "configured": true,
        "watch_ready": watch_ready,
        "self_chat": self_chat,
        "send_enabled": false,
    }))
}

fn discover(settings: Settings, apply: bool) -> Result<Value> {
    let titles = windows_adapter(&settings)?.discover_room_titles()?;
    let (updated, added, backup_created) = if apply {
        let merged = merge_discovered_rooms(&settings.config_path, &titles)?;
        (merged.settings, merged.added, merged.backup.is_file())
    } else {
        (settings, 0, false)
    };
    Ok(json!({
        "ok": true,
        "applied": apply,
        "discovered_room_count": titles.len(),
        "added_room_count": added,
        "configured_room_count": updated.enabled_rooms().count(),
        "schedule_watch_room_count":
            updated.rooms.iter().filter(|room| room.schedule_watch_enabled).count(),
        "send_enabled": false,
        "auto_reply_enabled": updated.auto_reply_enabled,
        "backup_created": backup_created,
    }))
}

/// Alternate both timings, so that a new message affects them alike.
fn measure(settings: &Settings, room_id: &str, rounds: u32) -> Result<Value> {
    windows_adapter(settings)?;
    let mut editions = [("fast", Timing::FAST), ("careful", Timing::CAREFUL)]
        .into_iter()
        .map(|(name, timing)| {
            let adapter = Box::new(native_adapter(timing)?);
            let service = KakaoService::new(settings.clone(), adapter)?;
            Ok((name, service, Vec::new(), Vec::new()))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut results = Vec::new();
    for _ in 0..rounds {
        for (_, service, times, errors) in &mut editions {
            let started = Instant::now();
            match service.read_room(room_id, Some(50), None, None) {
                Ok(result) => {
                    times.push(started.elapsed().as_millis() as u64);
                    results.push(result);
                }
                Err(Error::Bridge(error)) => errors.push(match error.details.get("formats") {
                    Some(formats) => json!({"error": error.code, "formats": formats}),
                    None => json!(error.code),
                }),
                Err(error) => return Err(error),
            }
        }
    }
    // Unknown, rather than true, when there is nothing to compare.
    let same = (results.len() > 1).then(|| {
        results
            .windows(2)
            .all(|pair| pair[0]["fingerprint"] == pair[1]["fingerprint"])
    });
    let mut report = json!({
        "ok": !results.is_empty(),
        "room_id": room_id,
        "same_result": same,
        "message_count": results
            .last()
            .and_then(|result| result["messages"].as_array())
            .map(Vec::len),
    });
    for (name, _, mut times, errors) in editions {
        times.sort_unstable();
        report[name] = json!({
            "median_ms": times.get(times.len() / 2),
            "times_ms": times,
            "errors": errors,
        });
    }
    Ok(report)
}

fn report(command: Command, config: Option<&Path>) -> Result<Value> {
    let settings = load_settings(config)?;
    match command {
        Command::ValidateConfig => Ok(validated(&settings)),
        Command::Doctor => KakaoService::from_settings(settings)?.health(),
        Command::ScheduleCandidateCount => {
            KakaoService::from_settings(settings)?.schedule_candidate_count()
        }
        Command::BackendStatus => KakaoService::from_settings(settings)?.backend_status(),
        Command::AdoptOpenRoom {
            room_id,
            my_name,
            self_chat,
        } => adopt(&settings, &room_id, &my_name, self_chat),
        Command::DiscoverAllRooms { apply } => discover(settings, apply),
        Command::MeasureRoom { room_id, rounds } => measure(&settings, &room_id, rounds),
        Command::Serve
        | Command::Watch { .. }
        | Command::BackendWatch { .. }
        | Command::ExtractText { .. } => unreachable!("handled in main"),
    }
}

fn finish(result: Result<ExitCode>) -> ExitCode {
    match result {
        Ok(code) => code,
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

fn watch(config: Option<&Path>, rooms: Vec<String>, once: bool) -> Result<ExitCode> {
    let settings = load_settings(config)?;
    let stop = Arc::new(watcher::Stop::default());
    let signal = Arc::clone(&stop);
    ctrlc::set_handler(move || signal.request())
        .map_err(|error| Error::Internal(Box::new(error)))?;
    let all_ok = watcher::run(settings, rooms, once, &stop, |cycle| println!("{cycle}"))?;
    Ok(if stop.requested() {
        ExitCode::from(130)
    } else if all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

fn run_backend_watch_command(config: Option<&Path>, once: bool) -> Result<ExitCode> {
    let settings = load_settings(config)?;
    let stop = Arc::new(watcher::Stop::default());
    let signal = Arc::clone(&stop);
    ctrlc::set_handler(move || signal.request())
        .map_err(|error| Error::Internal(Box::new(error)))?;
    let all_ok = backend_watch::run(settings, once, &stop, |cycle| println!("{cycle}"))?;
    Ok(if stop.requested() {
        ExitCode::from(130)
    } else if all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    })
}

fn extract_text(extension: &str) -> ExitCode {
    let mut bytes = Vec::new();
    let text = std::io::stdin()
        .lock()
        .read_to_end(&mut bytes)
        .map_err(Into::into)
        .and_then(|_| hermes_kakao_mcp::extract::text(&format!("file.{extension}"), &bytes));
    match text {
        Ok(text) if std::io::stdout().write_all(text.as_bytes()).is_ok() => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Serve => match server::serve(cli.config) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => {
                eprintln!("hermes-kakao-mcp: stdio server failed");
                ExitCode::FAILURE
            }
        },
        Command::Watch { rooms, once } => finish(watch(cli.config.as_deref(), rooms, once)),
        Command::BackendWatch { once } => {
            finish(run_backend_watch_command(cli.config.as_deref(), once))
        }
        Command::ExtractText { extension } => extract_text(&extension),
        command => finish(report(command, cli.config.as_deref()).map(|value| {
            print_json(value);
            ExitCode::SUCCESS
        })),
    }
}
