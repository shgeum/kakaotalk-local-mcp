//! Atomic changes to the private configuration file.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::config::{Settings, load_settings};
use crate::errors::{Error, Result};
use crate::text::strip;

pub struct Merged {
    pub settings: Settings,
    pub added: usize,
    pub backup: PathBuf,
}

fn random_hex(length: usize) -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)?;
    let mut hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    hex.truncate(length);
    Ok(hex)
}

fn read_config(path: &Path) -> Result<Map<String, Value>> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| Error::config("Config file is missing or invalid JSON"))
}

/// The room list, created when missing.
fn rooms_mut(data: &mut Map<String, Value>) -> Result<&mut Vec<Value>> {
    data.entry("rooms")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| Error::config("rooms must be a list"))
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(suffix);
    path.with_file_name(name)
}

/// Replace the file only after the new content has passed validation.
fn write_config(path: &Path, data: &Map<String, Value>) -> Result<Settings> {
    let temporary = sibling(path, &format!(".{}.tmp", std::process::id()));
    let replaced = std::fs::write(&temporary, serde_json::to_string_pretty(data)? + "\n")
        .map_err(Error::from)
        .and_then(|()| load_settings(Some(&temporary)))
        .and_then(|_| Ok(std::fs::rename(&temporary, path)?));
    if replaced.is_err() {
        // The first error matters more than a leftover temporary file.
        let _ = std::fs::remove_file(&temporary);
    }
    replaced?;
    load_settings(Some(path))
}

/// Adopt one already-open room while forcing read-only mode.
pub fn adopt_single_open_room(
    path: &Path,
    room_id: &str,
    exact_title: &str,
    my_name: &str,
    self_chat: bool,
) -> Result<Settings> {
    let mut data = read_config(path)?;
    let my_name = if self_chat && strip(my_name).is_empty() {
        exact_title
    } else {
        my_name
    };
    let adopted = json!({
        "id": room_id,
        "title": exact_title,
        "my_name": my_name,
        "enabled": true,
        "self_chat": self_chat,
        "schedule_watch_enabled": false,
        "category": "general",
        "tracking_policy": "on_demand",
        "policy_source": "manual",
    });
    let rooms = rooms_mut(&mut data)?;
    match rooms.iter_mut().find(|room| room["id"] == room_id) {
        Some(existing) => *existing = adopted,
        None => rooms.push(adopted),
    }
    for key in [
        "send_enabled",
        "auto_reply_enabled",
        "schedule_automation_enabled",
    ] {
        data.insert(key.to_owned(), json!(false));
    }
    write_config(path, &data)
}

/// Merge locally discovered titles, after backing up the configuration.
pub fn merge_discovered_rooms(path: &Path, titles: &[String]) -> Result<Merged> {
    let mut data = read_config(path)?;
    let rooms = rooms_mut(&mut data)?;
    let mut added = 0;
    for title in titles.iter().map(|title| strip(title)) {
        if title.is_empty() {
            continue;
        }
        if let Some(existing) = rooms.iter_mut().find(|room| room["title"] == title) {
            existing["enabled"] = json!(true);
            continue;
        }
        let room_id = loop {
            let candidate = format!("auto_{}", random_hex(16)?);
            if rooms.iter().all(|room| room["id"] != candidate) {
                break candidate;
            }
        };
        rooms.push(json!({
            "id": room_id,
            "title": title,
            "my_name": "",
            "enabled": true,
            "self_chat": false,
            "schedule_watch_enabled": false,
            "category": "general",
            "tracking_policy": "on_demand",
            "policy_source": "unclassified",
        }));
        added += 1;
    }
    for key in ["send_enabled", "auto_reply_enabled"] {
        data.insert(key.to_owned(), json!(false));
    }
    let backup = sibling(path, &format!(".backup-discovery-{}", random_hex(12)?));
    std::fs::copy(path, &backup)?;
    Ok(Merged {
        settings: write_config(path, &data)?,
        added,
        backup,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(data: Value) -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        std::fs::write(&path, data.to_string()).unwrap();
        (directory, path)
    }

    fn files(directory: &tempfile::TempDir) -> usize {
        std::fs::read_dir(directory.path()).unwrap().count()
    }

    #[test]
    fn adopting_a_room_forces_read_only_mode() {
        let (directory, path) = config(json!({
            "adapter": "mock", "send_enabled": true, "custom": 1.0,
            "rooms": [{"id": "self-test", "title": "이전 제목"}, {"id": "other", "title": "다른 방"}],
        }));
        let settings =
            adopt_single_open_room(&path, "self-test", "private title", "", true).unwrap();
        assert_eq!(settings.rooms.len(), 2);
        assert_eq!(settings.rooms[0].title, "private title");
        assert_eq!(settings.rooms[0].my_name, "private title");
        let written = read_config(&path).unwrap();
        assert_eq!(written["send_enabled"], false);
        assert_eq!(written["custom"], 1.0);
        assert_eq!(files(&directory), 1);
    }

    #[test]
    fn invalid_result_leaves_the_config_unchanged() {
        let (directory, path) =
            config(json!({"adapter": "mock", "rooms": [{"id": "other", "title": "같은 방"}]}));
        let before = std::fs::read(&path).unwrap();
        for (room_id, title) in [("Bad Id", "새 방"), ("room-two", "같은 방")] {
            assert!(adopt_single_open_room(&path, room_id, title, "", false).is_err());
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(files(&directory), 1);
    }

    #[test]
    fn merging_discovered_rooms_is_idempotent() {
        let (_directory, path) = config(json!({
            "adapter": "mock", "send_enabled": true, "schedule_automation_enabled": true,
            "rooms": [{"id": "known", "title": "known title", "enabled": false}],
        }));
        let titles = ["known title", "new title", " new title "].map(str::to_owned);
        let merged = merge_discovered_rooms(&path, &titles).unwrap();
        assert_eq!(merged.added, 1);
        assert!(merged.backup.is_file());
        assert!(merged.settings.schedule_automation_enabled);
        assert!(merged.settings.rooms.iter().all(|room| room.enabled));
        assert!(merged.settings.rooms[1].room_id.starts_with("auto_"));
        assert_eq!(merge_discovered_rooms(&path, &titles).unwrap().added, 0);
    }
}
