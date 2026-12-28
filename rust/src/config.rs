use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use crate::errors::{Error, Result};
use crate::text::{pattern, strip};

static ROOM_ID: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[a-z][a-z0-9_-]{1,63}$"));
static KAKAO_VERSION: LazyLock<Regex> = LazyLock::new(|| pattern(r"^\d+\.\d+\.\d+\.\d+$"));
static SECRET_ENV: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Z][A-Z0-9_]{2,127}$"));
pub const DEFAULT_BACKEND_KAKAO_VERSION: &str = "26.7.1.5263";
pub const ROOM_CATEGORIES: [&str; 7] = [
    "vip_professor",
    "priority",
    "work_agency",
    "school_research",
    "community",
    "service_notice",
    "general",
];
pub const ROOM_TRACKING_POLICIES: [&str; 2] = ["schedule", "on_demand"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterKind {
    Win32,
    Mock,
}

impl AdapterKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Win32 => "win32",
            Self::Mock => "mock",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RoomConfig {
    pub room_id: String,
    pub title: String,
    pub my_name: String,
    pub enabled: bool,
    pub self_chat: bool,
    pub schedule_watch_enabled: bool,
    pub category: String,
    pub tracking_policy: String,
    pub source_label: String,
    pub source_people: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct WebhookConfig {
    pub url: String,
    pub secret_env: String,
    pub event_type: String,
    pub timeout_seconds: f64,
}

/// Local clock hours, `from` included and `until` not. May cross midnight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoOpenHours {
    pub from: u32,
    pub until: u32,
}

impl NoOpenHours {
    pub fn contains(self, hour: u32) -> bool {
        if self.from < self.until {
            (self.from..self.until).contains(&hour)
        } else {
            hour >= self.from || hour < self.until
        }
    }
}

#[derive(Debug, Clone)]
pub struct BackendCollectorConfig {
    pub enabled: bool,
    pub room_ids: Vec<String>,
    pub max_batch_rows: i64,
    pub bootstrap_retry_seconds: f64,
    pub expected_client_version: String,
    /// Rooms whose new messages are kept in the local state for another local program to read.
    pub handoff_room_ids: Vec<String>,
    pub handoff_retention_minutes: i64,
    /// Rooms whose photos and files are downloaded to read the text in them.
    pub attachment_text_room_ids: Vec<String>,
    /// Hours in which the watcher must not open a chat room by itself.
    pub no_open_hours: Option<NoOpenHours>,
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub config_path: PathBuf,
    pub adapter: AdapterKind,
    pub auto_reply_enabled: bool,
    pub schedule_automation_enabled: bool,
    pub watch_interval_seconds: f64,
    pub event_retention_minutes: i64,
    pub schedule_candidate_retention_minutes: i64,
    pub state_path: PathBuf,
    /// In configuration order.
    pub rooms: Vec<RoomConfig>,
    pub mock_transcripts: HashMap<String, String>,
    pub webhook: Option<WebhookConfig>,
    pub backend_collector: Option<BackendCollectorConfig>,
}

impl Settings {
    pub fn enabled_rooms(&self) -> impl Iterator<Item = &RoomConfig> {
        self.rooms.iter().filter(|room| room.enabled)
    }

    pub fn backend_enabled(&self) -> bool {
        self.backend_collector
            .as_ref()
            .is_some_and(|backend| backend.enabled)
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::home_dir().filter(|home| !home.as_os_str().is_empty())
}

fn expand_user(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), home_dir()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_owned(),
    }
}

/// Absolute path with symlinks resolved for the part that exists.
fn resolve(path: &Path) -> Result<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in std::path::absolute(path)?.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            other => {
                resolved.push(other);
                if matches!(other, Component::Normal(_))
                    && let Ok(real) = dunce::canonicalize(&resolved)
                {
                    resolved = real;
                }
            }
        }
    }
    Ok(resolved)
}

pub fn default_config_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("HERMES_KAKAO_CONFIG").filter(|path| !path.is_empty()) {
        return resolve(&expand_user(Path::new(&path)));
    }
    let home = || home_dir().ok_or_else(|| Error::config("Home directory could not be determined"));
    if cfg!(windows) {
        let root = match std::env::var_os("LOCALAPPDATA") {
            Some(root) => PathBuf::from(root),
            None => home()?.join("AppData").join("Local"),
        };
        return Ok(root.join("HermesKakaoMCP").join("config.json"));
    }
    Ok(home()?
        .join(".config")
        .join("hermes-kakao-mcp")
        .join("config.json"))
}

fn bounded_int(
    data: &Map<String, Value>,
    key: &str,
    default: i64,
    low: i64,
    high: i64,
) -> Result<i64> {
    data.get(key)
        .map_or(Some(default), Value::as_i64)
        .filter(|value| (low..=high).contains(value))
        .ok_or_else(|| Error::config(format!("{key} must be an integer between {low} and {high}")))
}

fn bounded_float(
    data: &Map<String, Value>,
    key: &str,
    default: f64,
    low: f64,
    high: f64,
) -> Result<f64> {
    data.get(key)
        .map_or(Some(default), Value::as_f64)
        .filter(|value| (low..=high).contains(value))
        .ok_or_else(|| {
            Error::config(format!(
                "{key} must be a number between {low:?} and {high:?}"
            ))
        })
}

fn bool_or(data: &Map<String, Value>, key: &str, default: bool) -> Option<bool> {
    data.get(key).map_or(Some(default), Value::as_bool)
}

fn str_or<'a>(data: &'a Map<String, Value>, key: &str, default: &'a str) -> Option<&'a str> {
    data.get(key).map_or(Some(default), Value::as_str)
}

pub fn load_settings(path: Option<&Path>) -> Result<Settings> {
    let config_path = match path {
        Some(path) => resolve(&expand_user(path))?,
        None => default_config_path()?,
    };
    if !config_path.is_file() {
        return Err(Error::new(
            "config_not_found",
            "Kakao MCP configuration file was not found",
        )
        .with_detail("path", config_path.to_string_lossy()));
    }
    let data: Value = std::fs::read(&config_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| Error::config("Configuration is not valid UTF-8 JSON"))?;
    let Value::Object(data) = data else {
        return Err(Error::config("Configuration root must be an object"));
    };
    parse_settings(config_path, &data)
}

fn parse_settings(config_path: PathBuf, data: &Map<String, Value>) -> Result<Settings> {
    let adapter = match str_or(data, "adapter", "win32") {
        Some("win32") => AdapterKind::Win32,
        Some("mock") => AdapterKind::Mock,
        _ => return Err(Error::config("adapter must be 'win32' or 'mock'")),
    };
    let rooms = parse_rooms(data)?;

    let state_value = str_or(data, "state_path", "state/hermes-kakao.sqlite3")
        .filter(|value| !strip(value).is_empty())
        .ok_or_else(|| Error::config("state_path must be a non-empty string"))?;
    let base = config_path.parent().unwrap_or(Path::new(""));
    let state_path = resolve(&base.join(expand_user(Path::new(state_value))))?;

    let mock_transcripts = match data.get("mock_transcripts") {
        None => Some(HashMap::new()),
        Some(value) => value.as_object().and_then(|transcripts| {
            transcripts
                .iter()
                .map(|(title, text)| Some((title.clone(), text.as_str()?.to_owned())))
                .collect()
        }),
    }
    .ok_or_else(|| Error::config("mock_transcripts must map strings to strings"))?;

    // Settings of the Python edition's send feature. This edition cannot send, so
    // they are only checked, to accept and reject the same shared files.
    let send_enabled = bool_or(data, "send_enabled", false)
        .ok_or_else(|| Error::config("send_enabled must be true or false"))?;
    bounded_int(data, "max_message_chars", 500, 1, 2000)?;
    bounded_int(data, "operation_ttl_seconds", 60, 10, 300)?;
    bounded_float(data, "readback_delay_seconds", 1.0, 0.0, 10.0)?;
    if bool_or(data, "auto_reply_enabled", false) != Some(false) {
        return Err(Error::config(
            "auto_reply_enabled must remain false; schedule ingestion never sends source-chat replies",
        ));
    }
    let schedule_automation_enabled = bool_or(data, "schedule_automation_enabled", false)
        .ok_or_else(|| Error::config("schedule_automation_enabled must be true or false"))?;

    let backend_collector = match data.get("backend_collector") {
        None | Some(Value::Null) => None,
        Some(Value::Object(raw)) => Some(parse_backend(raw, &rooms, adapter)?),
        Some(_) => {
            return Err(Error::config("backend_collector must be null or an object"));
        }
    };
    if send_enabled
        && backend_collector
            .as_ref()
            .is_some_and(|backend| backend.enabled)
    {
        return Err(Error::config(
            "An enabled backend_collector requires send_enabled=false",
        ));
    }
    let webhook = match data.get("webhook") {
        None | Some(Value::Null) => None,
        Some(Value::Object(raw)) => Some(parse_webhook(raw)?),
        Some(_) => return Err(Error::config("webhook must be null or an object")),
    };

    Ok(Settings {
        config_path,
        adapter,
        auto_reply_enabled: false,
        schedule_automation_enabled,
        watch_interval_seconds: bounded_float(data, "watch_interval_seconds", 8.0, 3.0, 60.0)?,
        event_retention_minutes: bounded_int(data, "event_retention_minutes", 60, 1, 1440)?,
        schedule_candidate_retention_minutes: bounded_int(
            data,
            "schedule_candidate_retention_minutes",
            10080,
            60,
            43200,
        )?,
        state_path,
        rooms,
        mock_transcripts,
        webhook,
        backend_collector,
    })
}

fn parse_rooms(data: &Map<String, Value>) -> Result<Vec<RoomConfig>> {
    let raw_rooms = match data.get("rooms") {
        None => return Ok(Vec::new()),
        Some(value) => value
            .as_array()
            .ok_or_else(|| Error::config("rooms must be an array"))?,
    };
    let mut rooms: Vec<RoomConfig> = Vec::with_capacity(raw_rooms.len());
    for item in raw_rooms {
        let item = item
            .as_object()
            .ok_or_else(|| Error::config("Each room must be an object"))?;
        let room_id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|room_id| ROOM_ID.is_match(room_id))
            .ok_or_else(|| Error::config("Room id must match ^[a-z][a-z0-9_-]{1,63}$"))?;
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(strip)
            .filter(|title| !title.is_empty())
            .ok_or_else(|| Error::config(format!("Room '{room_id}' needs an exact title")))?;
        if rooms
            .iter()
            .any(|room| room.room_id == room_id || room.title == title)
        {
            return Err(Error::config("Room ids and exact titles must be unique"));
        }
        let room = parse_room_fields(item, room_id, title)
            .ok_or_else(|| Error::config(format!("Room '{room_id}' has invalid fields")))?;
        rooms.push(room);
    }
    Ok(rooms)
}

fn parse_room_fields(item: &Map<String, Value>, room_id: &str, title: &str) -> Option<RoomConfig> {
    let self_chat = bool_or(item, "self_chat", false)?;
    let schedule_watch_enabled = bool_or(item, "schedule_watch_enabled", false)?;
    let category = str_or(item, "category", "general")?;
    let default_policy = if schedule_watch_enabled {
        "schedule"
    } else {
        "on_demand"
    };
    let tracking_policy = str_or(item, "tracking_policy", default_policy)?;
    let source_label = strip(str_or(item, "source_label", "")?);
    let mut source_people: Vec<String> = Vec::new();
    if let Some(people) = item.get("source_people") {
        let people = people.as_array().filter(|people| people.len() <= 8)?;
        for person in people {
            let person = strip(person.as_str()?);
            if person.is_empty() || person.chars().count() > 50 {
                return None;
            }
            if !source_people.iter().any(|known| known == person) {
                source_people.push(person.to_owned());
            }
        }
    }
    if !ROOM_CATEGORIES.contains(&category)
        || !ROOM_TRACKING_POLICIES.contains(&tracking_policy)
        || schedule_watch_enabled != (tracking_policy == "schedule")
        || source_label.chars().count() > 100
    {
        return None;
    }
    let mut my_name = strip(str_or(item, "my_name", "")?);
    if self_chat && my_name.is_empty() {
        my_name = title;
    }
    Some(RoomConfig {
        room_id: room_id.to_owned(),
        title: title.to_owned(),
        my_name: my_name.to_owned(),
        enabled: bool_or(item, "enabled", true)?,
        self_chat,
        schedule_watch_enabled,
        category: category.to_owned(),
        tracking_policy: tracking_policy.to_owned(),
        source_label: source_label.to_owned(),
        source_people,
    })
}

fn parse_backend(
    raw: &Map<String, Value>,
    rooms: &[RoomConfig],
    adapter: AdapterKind,
) -> Result<BackendCollectorConfig> {
    let enabled = bool_or(raw, "enabled", false)
        .ok_or_else(|| Error::config("backend_collector.enabled must be boolean"))?;
    if str_or(raw, "mode", "ram_only_v2") != Some("ram_only_v2") {
        return Err(Error::config(
            "backend_collector.mode must be 'ram_only_v2'",
        ));
    }
    let expected_client_version = str_or(
        raw,
        "expected_client_version",
        DEFAULT_BACKEND_KAKAO_VERSION,
    )
    .filter(|version| KAKAO_VERSION.is_match(version))
    .ok_or_else(|| {
        Error::config("backend_collector.expected_client_version must use four numeric components")
    })?;

    let room_ids: Vec<String> = raw
        .get("room_ids")
        .and_then(Value::as_array)
        .filter(|ids| (1..=16).contains(&ids.len()))
        .and_then(|ids| {
            ids.iter()
                .map(|id| id.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .filter(|ids| {
            ids.iter()
                .enumerate()
                .all(|(index, id)| !ids[..index].contains(id))
        })
        .ok_or_else(|| {
            Error::config("backend_collector.room_ids must contain 1 to 16 unique room ids")
        })?;
    if !room_ids
        .iter()
        .all(|id| rooms.iter().any(|room| room.enabled && room.room_id == *id))
    {
        return Err(Error::config(
            "backend_collector.room_ids must reference enabled allowlisted rooms",
        ));
    }
    if enabled && adapter != AdapterKind::Win32 {
        return Err(Error::config(
            "An enabled backend_collector requires the win32 adapter",
        ));
    }
    let chosen = |key: &str, from: &[String], from_name: &str| -> Result<Vec<String>> {
        match raw.get(key) {
            None => Some(Vec::new()),
            Some(value) => value.as_array().and_then(|ids| {
                ids.iter()
                    .map(|id| id.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            }),
        }
        .filter(|ids| {
            ids.iter()
                .enumerate()
                .all(|(index, id)| from.contains(id) && !ids[..index].contains(id))
        })
        .ok_or_else(|| {
            Error::config(format!(
                "backend_collector.{key} must be unique ids from {from_name}"
            ))
        })
    };
    let handoff_room_ids = chosen("handoff_room_ids", &room_ids, "room_ids")?;
    let attachment_text_room_ids = chosen(
        "attachment_text_room_ids",
        &handoff_room_ids,
        "handoff_room_ids",
    )?;
    let hour = |value: Option<&Value>| {
        value
            .and_then(Value::as_u64)
            .and_then(|hour| u32::try_from(hour).ok())
            .filter(|hour| *hour < 24)
    };
    let no_open_hours = match raw.get("no_open_hours") {
        None | Some(Value::Null) => None,
        Some(hours) => Some(
            hour(hours.get("from"))
                .zip(hour(hours.get("until")))
                .filter(|(from, until)| from != until)
                .map(|(from, until)| NoOpenHours { from, until })
                .ok_or_else(|| {
                    Error::config(
                        "backend_collector.no_open_hours needs two different hours from 0 to 23, \
                         as {\"from\": 1, \"until\": 9}",
                    )
                })?,
        ),
    };
    Ok(BackendCollectorConfig {
        enabled,
        room_ids,
        max_batch_rows: bounded_int(raw, "max_batch_rows", 200, 1, 1000)?,
        bootstrap_retry_seconds: bounded_float(raw, "bootstrap_retry_seconds", 30.0, 5.0, 600.0)?,
        expected_client_version: expected_client_version.to_owned(),
        handoff_room_ids,
        handoff_retention_minutes: bounded_int(raw, "handoff_retention_minutes", 10080, 60, 43200)?,
        attachment_text_room_ids,
        no_open_hours,
    })
}

/// Accept only plain `http` URLs whose host is literally a loopback name.
///
/// Deliberately stricter than a URL library: alternative spellings that such a
/// library would normalize to 127.0.0.1 are refused.
fn is_loopback_http(url: &str) -> bool {
    if url
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return false;
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    let host = match host_port.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next(),
        None => host_port.split(':').next(),
    };
    scheme.eq_ignore_ascii_case("http")
        && host.is_some_and(|host| {
            ["127.0.0.1", "localhost", "::1"].contains(&host.to_ascii_lowercase().as_str())
        })
}

fn parse_webhook(raw: &Map<String, Value>) -> Result<WebhookConfig> {
    let field = |key, default| {
        str_or(raw, key, default)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| Error::config("webhook string fields cannot be empty"))
    };
    let url = field("url", "")?;
    let secret_env = field("secret_env", "HERMES_KAKAO_WEBHOOK_SECRET")?;
    let event_type = field("event_type", "kakao.message")?;
    if !is_loopback_http(&url) {
        return Err(Error::config(
            "webhook URL must be an HTTP loopback address",
        ));
    }
    if !SECRET_ENV.is_match(&secret_env) {
        return Err(Error::config("webhook secret_env is invalid"));
    }
    Ok(WebhookConfig {
        url,
        secret_env,
        event_type,
        timeout_seconds: bounded_float(raw, "timeout_seconds", 5.0, 0.5, 30.0)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn load(data: Value) -> Result<Settings> {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(&path, data.to_string()).unwrap();
        load_settings(Some(&path))
    }

    fn message(data: Value) -> String {
        load(data).unwrap_err().to_string()
    }

    #[test]
    fn config_is_fail_closed_by_default() {
        let settings = load(json!({"adapter": "mock"})).unwrap();
        assert!(!settings.auto_reply_enabled);
        assert!(!settings.schedule_automation_enabled);
        assert!(settings.backend_collector.is_none());
        assert!(settings.webhook.is_none());
        assert!(settings.rooms.is_empty());
    }

    #[test]
    fn missing_or_malformed_config_is_reported() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        assert_eq!(
            load_settings(Some(&path)).unwrap_err().code(),
            "config_not_found"
        );
        std::fs::write(&path, "{").unwrap();
        assert_eq!(
            load_settings(Some(&path)).unwrap_err().code(),
            "invalid_config"
        );
    }

    #[test]
    fn rejects_unsafe_values() {
        let room = |extra: Value| {
            let mut room = json!({"id": "room-one", "title": "private"});
            room.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({"adapter": "mock", "rooms": [room]})
        };
        for (data, expected) in [
            (
                json!({"adapter": "mock", "max_message_chars": 9000}),
                "max_message_chars",
            ),
            (
                json!({"adapter": "mock", "max_message_chars": true}),
                "max_message_chars",
            ),
            (
                json!({"adapter": "mock", "auto_reply_enabled": true}),
                "auto_reply_enabled",
            ),
            (
                json!({"adapter": "mock", "send_enabled": "yes"}),
                "send_enabled",
            ),
            (room(json!({"self_chat": "yes"})), "invalid fields"),
            (room(json!({"schedule_watch_enabled": 1})), "invalid fields"),
            (room(json!({"category": "unknown"})), "invalid fields"),
            (
                room(json!({"tracking_policy": "on_demand", "schedule_watch_enabled": true})),
                "invalid fields",
            ),
            (
                json!({"rooms": [{"id": "Room", "title": "private"}]}),
                "Room id must match",
            ),
            (
                json!({"rooms": [{"id": "room-one", "title": "같은방"}, {"id": "room-two", "title": " 같은방 "}]}),
                "unique",
            ),
        ] {
            let found = message(data);
            assert!(
                found.contains(expected),
                "{found} should mention {expected}"
            );
        }
    }

    #[test]
    fn webhook_must_be_literal_http_loopback() {
        for url in [
            "http://127.0.0.1:8644/webhooks/kakao",
            "http://LOCALHOST/x",
            "http://[::1]:80/",
        ] {
            assert!(load(json!({"webhook": {"url": url}})).is_ok(), "{url}");
        }
        for url in [
            "https://example.com/webhooks/kakao",
            "https://127.0.0.1/",
            "http://127.0.0.1@example.com/",
            "http://127.0.0.1\\@example.com/",
            "http://127.0.0.1.example.com/",
            "http://example.com/http://127.0.0.1",
            "http://2130706433/",
        ] {
            assert!(
                message(json!({"webhook": {"url": url}})).contains("loopback"),
                "{url}"
            );
        }
    }

    #[test]
    fn backend_collector_stays_scoped() {
        let config = |adapter: &str, ids: Value| {
            json!({
                "adapter": adapter,
                "rooms": [{"id": "room-one", "title": "private"}],
                "backend_collector": {"enabled": true, "room_ids": ids},
            })
        };
        let settings = load(config("win32", json!(["room-one"]))).unwrap();
        assert!(settings.backend_enabled());
        assert!(
            message(json!({
                "adapter": "win32",
                "send_enabled": true,
                "rooms": [{"id": "room-one", "title": "private"}],
                "backend_collector": {"enabled": true, "room_ids": ["room-one"]}
            }))
            .contains("send_enabled=false")
        );
        assert!(message(config("mock", json!(["room-one"]))).contains("win32"));
        assert!(message(config("win32", json!(["other"]))).contains("allowlisted"));
        assert!(message(config("win32", json!([]))).contains("1 to 16"));
        assert!(message(config("win32", json!(["room-one", "room-one"]))).contains("1 to 16"));
    }

    #[test]
    fn message_handoff_is_off_unless_a_watched_room_is_named() {
        let config = |extra: Value| {
            let mut backend = json!({"enabled": true, "room_ids": ["room-one"]});
            backend
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({
                "adapter": "win32",
                "rooms": [
                    {"id": "room-one", "title": "private"},
                    {"id": "room-two", "title": "unwatched"},
                ],
                "backend_collector": backend,
            })
        };
        let backend = |extra| load(config(extra)).unwrap().backend_collector.unwrap();
        let default = backend(json!({}));
        assert!(default.handoff_room_ids.is_empty());
        assert_eq!(default.handoff_retention_minutes, 10080);
        let chosen = backend(json!({"handoff_room_ids": ["room-one"]}));
        assert_eq!(chosen.handoff_room_ids, ["room-one"]);
        for ids in [
            json!(["room-two"]),
            json!(["room-one", "room-one"]),
            json!("room-one"),
            json!([1]),
        ] {
            assert!(
                message(config(json!({"handoff_room_ids": ids}))).contains("handoff_room_ids"),
                "{ids}"
            );
        }
        assert!(
            message(config(json!({"handoff_retention_minutes": 1})))
                .contains("handoff_retention_minutes")
        );
        // Downloading is chosen separately, and only for a room that is handed over.
        assert!(chosen.attachment_text_room_ids.is_empty());
        assert!(
            message(config(json!({"attachment_text_room_ids": ["room-one"]})))
                .contains("attachment_text_room_ids")
        );
        assert_eq!(
            backend(
                json!({"handoff_room_ids": ["room-one"], "attachment_text_room_ids": ["room-one"]})
            )
            .attachment_text_room_ids,
            ["room-one"]
        );
    }

    #[test]
    fn rooms_may_be_opened_at_any_hour_unless_some_are_excluded() {
        let config = |hours: Value| {
            json!({
                "adapter": "win32",
                "rooms": [{"id": "room-one", "title": "private"}],
                "backend_collector": {"room_ids": ["room-one"], "no_open_hours": hours},
            })
        };
        let hours = |value| {
            load(config(value))
                .unwrap()
                .backend_collector
                .unwrap()
                .no_open_hours
        };
        assert_eq!(hours(Value::Null), None);
        let excluded = |value: Value| {
            let hours = hours(value).unwrap();
            (0..24)
                .filter(|&hour| hours.contains(hour))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            excluded(json!({"from": 1, "until": 9})),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(excluded(json!({"from": 23, "until": 2})), [0, 1, 23]);
        for bad in [
            json!({"from": 1}),
            json!({"from": 1, "until": 24}),
            json!({"from": 9, "until": 9}),
            json!({"from": "01:00", "until": "09:00"}),
            json!([1, 9]),
        ] {
            assert!(
                message(config(bad.clone())).contains("no_open_hours"),
                "{bad}"
            );
        }
    }

    #[test]
    fn state_path_is_relative_to_the_config_file() {
        let settings = load(json!({"state_path": "a/../state/x.sqlite3"})).unwrap();
        assert_eq!(
            settings.state_path,
            settings
                .config_path
                .with_file_name("state")
                .join("x.sqlite3")
        );
    }
}
