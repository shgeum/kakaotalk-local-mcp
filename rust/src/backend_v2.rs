//! Bounded, allowlist-scoped readers for the KakaoTalk v2 databases.
//!
//! This module contains schema-tolerant SQLite queries shared by the Windows
//! RAM-only collector and synthetic fixture tests. Identifiers are quoted
//! before they are used in SQL because they come from the database schema.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use chrono::{Local, Timelike};
use encoding_rs::EUC_KR;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

use crate::adapters::KakaoAdapter;
use crate::config::{AdapterKind, NoOpenHours, RoomConfig, Settings};
use crate::errors::{Error, Result};

pub const SELF_SENDER: &str = "self";
pub const OTHER_SENDER: &str = "other";
pub const PAGE_SIZE: usize = crate::backend_crypto::PAGE_SIZE;
#[cfg(windows)]
pub(super) const CODEC_PATTERN: [u8; 32] = [
    0x00, 0xe8, 0x03, 0x00, 0x02, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x20, 0x00, 0x00, 0x00,
    0x10, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x63, 0x00, 0x00, 0x00,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendRecord {
    pub log_id: i64,
    pub sender: &'static str,
    pub sent_at: i64,
    /// For anything but a plain message, a label such as `[사진]` and what KakaoTalk shows for it.
    pub text: String,
    pub is_text: bool,
    /// KakaoTalk stores only the start of a very long message.
    pub is_cut: bool,
    /// Opaque KakaoTalk reference for a long message. Kept in RAM and never returned to callers.
    pub long_text_ref: Option<String>,
    pub attachment: Option<Attachment>,
}

impl BackendRecord {
    pub fn handoff_text(&self) -> String {
        if self.is_cut {
            format!("{}\n(글이 길어 뒷부분은 카카오톡에만 있습니다)", self.text)
        } else {
            self.text.clone()
        }
    }
}

/// Where KakaoTalk's server keeps a photo, a set of photos or a file until it expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Photo,
    Video,
    File,
}

impl AttachmentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Photo => "photo",
            Self::Video => "video",
            Self::File => "file",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub kind: AttachmentKind,
    /// The file name. None for photos.
    pub name: Option<String>,
    /// Number of files represented by this KakaoTalk message.
    #[serde(default)]
    pub count: usize,
    /// Short-lived KakaoTalk download references. These are never written to the history cache.
    pub urls: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecoveryStats {
    pub codec_context_count: usize,
    pub candidate_key_count: usize,
    pub matched_database_count: usize,
}

pub type RecoveredKeys = HashMap<PathBuf, Zeroizing<Vec<u8>>>;
pub type KeyRecoveryResult = Result<(RecoveredKeys, RecoveryStats)>;

#[derive(Debug)]
pub struct EphemeralRoom {
    pub room_id: String,
    pub source_path: PathBuf,
    pub source_hash: String,
    pub legacy_source_hash: String,
    pub key: Zeroizing<Vec<u8>>,
}

impl EphemeralRoom {
    pub fn wipe(&mut self) {
        self.key.zeroize();
    }
}

pub fn legacy_source_hash(path: &Path) -> Result<String> {
    let name = path
        .file_name()
        .ok_or_else(|| {
            Error::new(
                "backend_source_identity_unavailable",
                "The backend source has no file name",
            )
        })?
        .to_string_lossy();
    Ok(hex_digest(&Sha256::digest(name.as_bytes())))
}

fn hex_digest(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn source_hash(path: &Path) -> Result<String> {
    #[cfg(windows)]
    let (device, inode) = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let file = std::fs::File::open(path)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file handle is valid and info points to writable storage.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
        if ok == 0 {
            return Err(Error::new(
                "backend_source_identity_unavailable",
                "The backend source has no stable filesystem identity",
            ));
        }
        (
            info.dwVolumeSerialNumber,
            ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        )
    };
    #[cfg(unix)]
    let (device, inode) = {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path)?;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(not(any(windows, unix)))]
    let (device, inode) = {
        let _ = metadata;
        return Err(Error::new(
            "backend_source_identity_unavailable",
            "The backend source has no stable filesystem identity",
        ));
    };
    if inode == 0 {
        return Err(Error::new(
            "backend_source_identity_unavailable",
            "The backend source has no stable filesystem identity",
        ));
    }
    let name = path
        .file_name()
        .ok_or_else(|| {
            Error::new(
                "backend_source_identity_unavailable",
                "The backend source has no file name",
            )
        })?
        .to_string_lossy();
    let identity = format!("v2\0{name}\0{device}\0{inode}");
    Ok(hex_digest(&Sha256::digest(identity.as_bytes())))
}

pub fn source_signature(path: &Path) -> Result<(u64, u128, u64, u128)> {
    let database = std::fs::metadata(path)?;
    let wal_path = PathBuf::from(format!("{}-wal", path.to_string_lossy()));
    let wal = std::fs::metadata(wal_path).ok();
    let modified_ns = |metadata: &std::fs::Metadata| {
        metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |time| time.as_nanos())
    };
    Ok((
        database.len(),
        modified_ns(&database),
        wal.as_ref().map_or(0, std::fs::Metadata::len),
        wal.as_ref().map_or(0, modified_ns),
    ))
}

pub fn active_user_dir() -> Result<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .filter(|path| !path.is_empty())
        .ok_or_else(|| {
            Error::new(
                "backend_user_directory_ambiguous",
                "The KakaoTalk user directory could not be found",
            )
        })?;
    let root = PathBuf::from(local_app_data)
        .join("Kakao")
        .join("KakaoTalk")
        .join("users");
    let entries = std::fs::read_dir(root)?;
    let users = entries
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path.join("appstate.dat").is_file())
        .collect::<Vec<_>>();
    if users.len() != 1 {
        return Err(Error::new(
            "backend_user_directory_ambiguous",
            "Exactly one active KakaoTalk user directory is required",
        )
        .with_detail("directory_count", users.len()));
    }
    Ok(users[0].clone())
}

fn backend_error(code: &'static str, message: &'static str) -> Error {
    Error::new(code, message)
}

fn decode_bytes(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let (text, _) = EUC_KR.decode_without_bom_handling(bytes);
    text.into_owned()
}

fn text_value(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => String::new(),
        ValueRef::Text(text) | ValueRef::Blob(text) => decode_bytes(text),
        ValueRef::Integer(value) => value.to_string(),
        ValueRef::Real(value) => value.to_string(),
    }
}

fn int_value(value: ValueRef<'_>) -> Option<i64> {
    match value {
        ValueRef::Integer(value) => Some(value),
        ValueRef::Text(_) | ValueRef::Blob(_) => text_value(value).trim().parse().ok(),
        ValueRef::Null | ValueRef::Real(_) => None,
    }
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn table_columns(connection: &Connection, table: &str) -> Result<Vec<String>> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND lower(name) = lower(?1))",
        [table],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(Vec::new());
    }
    let mut statement =
        connection.prepare(&format!("PRAGMA table_info({})", quote_identifier(table)))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Error::from)
}

fn pick(columns: &[String], candidates: &[&str]) -> Option<String> {
    candidates.iter().find_map(|candidate| {
        columns
            .iter()
            .find(|column| column.eq_ignore_ascii_case(candidate))
            .cloned()
    })
}

fn optional_columns(columns: &[Option<String>]) -> Vec<String> {
    columns.iter().filter_map(Clone::clone).collect()
}

fn json_names(value: &str) -> Vec<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(decoded) = serde_json::from_str::<Value>(trimmed) else {
        return vec![trimmed.to_owned()];
    };
    fn walk(value: &Value, names: &mut Vec<String>) {
        match value {
            Value::Object(object) => {
                for key in ["nickName", "nickname", "name", "displayName", "userName"] {
                    if let Some(name) = object
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                    {
                        names.push(name.to_owned());
                        return;
                    }
                }
                for nested in object.values() {
                    walk(nested, names);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, names)),
            Value::String(text) if !text.trim().is_empty() => names.push(text.trim().to_owned()),
            _ => {}
        }
    }
    let mut names = Vec::new();
    walk(&decoded, &mut names);
    names
}

pub fn load_contacts(connection: Option<&Connection>) -> Result<BTreeMap<i64, String>> {
    let Some(connection) = connection else {
        return Ok(BTreeMap::new());
    };
    let columns = table_columns(connection, "talkUser")?;
    if columns.is_empty() {
        return Ok(BTreeMap::new());
    }
    let user_column = pick(&columns, &["userid", "userId", "id"]);
    let Some(user_column) = user_column else {
        return Ok(BTreeMap::new());
    };
    let nickname_column = pick(&columns, &["nickName", "name"]);
    let friend_column = pick(&columns, &["friendNickName"]);
    let selected = optional_columns(&[
        Some(user_column.clone()),
        nickname_column.clone(),
        friend_column.clone(),
    ]);
    let query = format!(
        "SELECT {} FROM {}",
        selected
            .iter()
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>()
            .join(", "),
        quote_identifier("talkUser")
    );
    let mut statement = connection.prepare(&query)?;
    let mut rows = statement.query([])?;
    let mut contacts = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let values = (0..selected.len())
            .map(|index| row.get_ref(index).map(text_value))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let user_id = values[0].trim().parse::<i64>().ok();
        let Some(user_id) = user_id else {
            continue;
        };
        let name = values
            .iter()
            .skip(1)
            .map(|name| name.trim())
            .rfind(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| user_id.to_string());
        contacts.insert(user_id, name);
    }
    Ok(contacts)
}

pub fn resolve_room_chat_ids(
    connection: &Connection,
    rooms: &[RoomConfig],
    contacts: &BTreeMap<i64, String>,
) -> Result<BTreeMap<String, i64>> {
    let columns = table_columns(connection, "chatRoomList")?;
    let chat_column = pick(&columns, &["chatId"]);
    let Some(chat_column) = chat_column else {
        return Err(backend_error(
            "backend_room_metadata_missing",
            "chatRoomList has no chatId column",
        ));
    };
    let title_column = pick(&columns, &["chatRoomTitle"]);
    let direct_column = pick(&columns, &["directChatMemberId"]);
    let members_column = pick(&columns, &["titleDisplayMembers"]);
    let selected = optional_columns(&[
        Some(chat_column.clone()),
        title_column.clone(),
        direct_column.clone(),
        members_column.clone(),
    ]);
    let query = format!(
        "SELECT {} FROM {}",
        selected
            .iter()
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>()
            .join(", "),
        quote_identifier("chatRoomList")
    );
    let mut statement = connection.prepare(&query)?;
    let mut rows = statement.query([])?;
    let mut by_title = BTreeMap::<String, Vec<i64>>::new();
    while let Some(row) = rows.next()? {
        let values = (0..selected.len())
            .map(|index| row.get_ref(index).map(text_value))
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let get = |column: &Option<String>| {
            column
                .as_ref()
                .and_then(|column| selected.iter().position(|name| name == column))
                .and_then(|index| values.get(index))
        };
        let Some(chat_id) = values[0].trim().parse::<i64>().ok() else {
            continue;
        };
        let mut title =
            get(&title_column).map_or_else(String::new, |value| value.trim().to_owned());
        let direct_id = get(&direct_column).and_then(|value| value.trim().parse::<i64>().ok());
        let member_names = get(&members_column).map_or_else(Vec::new, |value| json_names(value));
        if title.is_empty()
            && let Some(direct_id) = direct_id
        {
            title = contacts.get(&direct_id).cloned().unwrap_or_default();
        }
        if title.is_empty() && !member_names.is_empty() {
            let mut unique: Vec<&String> = Vec::new();
            for name in member_names.iter().take(8) {
                if !unique.contains(&name) {
                    unique.push(name);
                }
            }
            title = unique
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
        }
        if !title.is_empty() {
            by_title.entry(title).or_default().push(chat_id);
        }
    }

    let mut resolved = BTreeMap::new();
    for room in rooms {
        let candidates: BTreeSet<i64> = by_title
            .get(&room.title)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        if candidates.len() != 1 {
            return Err(backend_error(
                "backend_room_mapping_ambiguous",
                "An allowlisted room did not map to exactly one local chat database",
            )
            .with_detail("room_id", room.room_id.clone())
            .with_detail("candidate_count", candidates.len()));
        }
        resolved.insert(room.room_id.clone(), *candidates.first().unwrap());
    }
    Ok(resolved)
}

fn active_members(connection: &Connection, chat_id: i64) -> Result<BTreeSet<i64>> {
    let columns = table_columns(connection, "chatMembers")?;
    let chat_column = pick(&columns, &["chatId"]);
    let user_column = pick(&columns, &["userId", "userid"]);
    let (Some(chat_column), Some(user_column)) = (chat_column, user_column) else {
        return Err(backend_error(
            "backend_self_identity_missing",
            "chatMembers cannot identify the local user",
        ));
    };
    let active_column = pick(&columns, &["isActive"]);
    let mut selected = vec![user_column.clone()];
    if let Some(active_column) = &active_column {
        selected.push(active_column.clone());
    }
    let query = format!(
        "SELECT {} FROM {} WHERE {} = ?",
        selected
            .iter()
            .map(|column| quote_identifier(column))
            .collect::<Vec<_>>()
            .join(", "),
        quote_identifier("chatMembers"),
        quote_identifier(&chat_column)
    );
    let mut statement = connection.prepare(&query)?;
    let rows = statement.query_map([chat_id], |row| {
        let user_id = int_value(row.get_ref(0)?);
        let active = if active_column.is_some() {
            int_value(row.get_ref(1)?).unwrap_or(0)
        } else {
            1
        };
        Ok((user_id, active))
    })?;
    let mut members = BTreeSet::new();
    for row in rows {
        let (user_id, active) = row?;
        if let Some(user_id) = user_id.filter(|_| active != 0) {
            members.insert(user_id);
        }
    }
    Ok(members)
}

pub fn infer_self_author_id(connection: &Connection, chat_ids: &[i64]) -> Result<i64> {
    let mut intersections: Option<BTreeSet<i64>> = None;
    for &chat_id in chat_ids {
        let members = active_members(connection, chat_id)?;
        if members.is_empty() {
            return Err(backend_error(
                "backend_self_identity_missing",
                "A watched room has no active member set",
            ));
        }
        intersections = Some(match intersections {
            None => members,
            Some(previous) => previous.intersection(&members).copied().collect(),
        });
    }
    let candidates = intersections.unwrap_or_default();
    if candidates.len() == 1 {
        return Ok(*candidates.first().unwrap());
    }

    let room_columns = table_columns(connection, "chatRoomList")?;
    let room_chat_column = pick(&room_columns, &["chatId"]);
    let direct_column = pick(&room_columns, &["directChatMemberId"]);
    let mut structural_candidates = BTreeSet::new();
    if let (Some(room_chat_column), Some(direct_column)) = (room_chat_column, direct_column) {
        let query = format!(
            "SELECT {}, {} FROM {} WHERE {} IS NOT NULL AND {} != 0",
            quote_identifier(&room_chat_column),
            quote_identifier(&direct_column),
            quote_identifier("chatRoomList"),
            quote_identifier(&direct_column),
            quote_identifier(&direct_column)
        );
        let mut statement = connection.prepare(&query)?;
        let rows = statement.query_map([], |row| {
            Ok((int_value(row.get_ref(0)?), int_value(row.get_ref(1)?)))
        })?;
        for row in rows {
            let (chat_id, direct_member_id) = row?;
            let (Some(chat_id), Some(direct_member_id)) = (chat_id, direct_member_id) else {
                continue;
            };
            let possible_self = active_members(connection, chat_id)?;
            let mut remaining: Vec<i64> = possible_self
                .difference(&BTreeSet::from([direct_member_id]))
                .copied()
                .collect();
            if remaining.len() == 1 {
                structural_candidates.insert(remaining.pop().unwrap());
            }
        }
    }
    let structural_matches: Vec<i64> = candidates
        .intersection(&structural_candidates)
        .copied()
        .collect();
    if structural_matches.len() == 1 {
        return Ok(structural_matches[0]);
    }
    Err(backend_error(
        "backend_self_identity_ambiguous",
        "The watched-room member intersection did not identify exactly one local user",
    )
    .with_detail("candidate_count", candidates.len())
    .with_detail("structural_match_count", structural_matches.len()))
}

fn required_chat_columns(
    connection: &Connection,
) -> Result<(String, String, String, String, String)> {
    let columns = table_columns(connection, "chatLogs")?;
    let id_column = pick(&columns, &["id", "logId", "_id"]);
    let author_column = pick(&columns, &["authorId", "userId"]);
    let type_column = pick(&columns, &["type"]);
    let message_column = pick(&columns, &["message"]);
    let time_column = pick(&columns, &["sendAt", "createdAt", "sentAt", "created_at"]);
    match (
        id_column,
        author_column,
        type_column,
        message_column,
        time_column,
    ) {
        (Some(id), Some(author), Some(kind), Some(message), Some(time)) => {
            Ok((id, author, kind, message, time))
        }
        _ => Err(backend_error(
            "backend_chat_schema_unsupported",
            "chatLogs is missing required columns",
        )),
    }
}

fn max_log_id(connection: &Connection, id_column: &str) -> Result<i64> {
    let query = format!(
        "SELECT MAX({}) FROM {}",
        quote_identifier(id_column),
        quote_identifier("chatLogs")
    );
    let value: Option<i64> = connection.query_row(&query, [], |row| row.get(0))?;
    Ok(value.unwrap_or(0))
}

/// False when the row limit cut the read short, so newer rows are still waiting.
fn caught_up(connection: &Connection, observed_through: i64) -> Result<bool> {
    Ok(observed_through >= max_chat_log_id(connection)?)
}

/// None for system notices, deleted messages and rows with nothing to show.
fn labelled(message_type: i64, text: &str) -> Option<String> {
    let label = match message_type {
        1 | 26 => "", // 26 is a reply. Its own text is in the same column.
        2 | 27 => "[사진]",
        3 => "[동영상]",
        4 | 17 => "[연락처]",
        5 => "[음성]",
        6 | 12 | 20 | 22 | 25 => "[이모티콘]",
        13 => "[일정]",
        14 => "[투표]",
        16 => "[위치]",
        18 => "[파일]",
        71 => "[공유]",
        // Deleting a message adds 0x4000 to its type.
        2..0x4000 if !text.is_empty() => "[기타]",
        _ => return None,
    };
    match (label, text) {
        ("", "") => None,
        ("", text) => Some(text.to_owned()),
        (label, text) if label.contains(text) => Some(label.to_owned()),
        (label, text) => Some(format!("{label} {text}")),
    }
}

fn attachment(message_type: i64, stored: &Value) -> Option<Attachment> {
    let text = |key: &str| {
        let value = stored.get(key)?.as_str()?.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let (kind, name, urls) = match message_type {
        2 => (AttachmentKind::Photo, None, vec![text("url")?]),
        3 => (AttachmentKind::Video, None, vec![text("url")?]),
        27 => (
            AttachmentKind::Photo,
            None,
            stored
                .get("imageUrls")?
                .as_array()?
                .iter()
                .filter_map(|url| {
                    let value = url.as_str()?.trim();
                    (!value.is_empty()).then(|| value.to_owned())
                })
                .collect(),
        ),
        18 => (
            AttachmentKind::File,
            Some(text("name")?),
            vec![text("url")?],
        ),
        _ => return None,
    };
    (!urls.is_empty()).then_some(Attachment {
        kind,
        name,
        count: urls.len(),
        urls,
    })
}

fn read_record_rows(
    mut rows: rusqlite::Rows<'_>,
    self_author_id: i64,
    observed_through: &mut i64,
    records: &mut Vec<BackendRecord>,
) -> Result<()> {
    while let Some(row) = rows.next()? {
        let log_id = int_value(row.get_ref(0)?);
        let author_id = int_value(row.get_ref(1)?);
        let message_type = int_value(row.get_ref(2)?);
        let sent_at = int_value(row.get_ref(4)?).unwrap_or(0);
        let Some(log_id) = log_id else {
            continue;
        };
        *observed_through = (*observed_through).max(log_id);
        let (Some(author_id), Some(message_type)) = (author_id, message_type) else {
            continue;
        };
        let text = labelled(message_type, text_value(row.get_ref(3)?).trim());
        if let Some(text) = text {
            let stored =
                serde_json::from_str::<Value>(&text_value(row.get_ref(5)?)).unwrap_or(Value::Null);
            let full_size = stored["s"].as_u64().unwrap_or(0);
            let is_cut =
                message_type == 1 && stored["path"].is_string() && full_size > text.len() as u64;
            records.push(BackendRecord {
                log_id,
                sender: if author_id == self_author_id {
                    SELF_SENDER
                } else {
                    OTHER_SENDER
                },
                sent_at,
                is_text: message_type == 1,
                is_cut,
                long_text_ref: is_cut
                    .then(|| stored["path"].as_str().map(str::to_owned))
                    .flatten(),
                attachment: attachment(message_type, &stored),
                text,
            });
        }
    }
    Ok(())
}

pub fn read_chat_records(
    connection: &Connection,
    after_log_id: i64,
    self_author_id: i64,
    limit: i64,
    context_before: i64,
) -> Result<(Vec<BackendRecord>, i64)> {
    let (id, author, kind, message, time) = required_chat_columns(connection)?;
    let maximum = max_log_id(connection, &id)?;
    if maximum < after_log_id {
        return Err(backend_error(
            "backend_cursor_ahead",
            "The stored backend cursor is ahead of the current chat database",
        ));
    }
    let mut selected = [&id, &author, &kind, &message, &time]
        .into_iter()
        .map(|column| quote_identifier(column))
        .collect::<Vec<_>>();
    // KakaoTalk spells it this way.
    let stored = pick(
        &table_columns(connection, "chatLogs")?,
        &["attachement", "attachment"],
    );
    selected.push(stored.map_or("NULL".to_owned(), |column| quote_identifier(&column)));
    let selected = selected.join(", ");
    let table = quote_identifier("chatLogs");
    let id_q = quote_identifier(&id);
    let kind_q = quote_identifier(&kind);
    let prior_query = format!(
        "SELECT {selected} FROM {table} WHERE {id_q} <= ? AND {kind_q} = 1 ORDER BY {id_q} DESC LIMIT ?"
    );
    let new_query =
        format!("SELECT {selected} FROM {table} WHERE {id_q} > ? ORDER BY {id_q} LIMIT ?");
    let mut records = Vec::new();
    let mut observed_through = after_log_id;
    {
        let mut statement = connection.prepare(&prior_query)?;
        let rows = statement.query(params![after_log_id, context_before.max(0)])?;
        let mut prior = Vec::new();
        let mut through = after_log_id;
        read_record_rows(rows, self_author_id, &mut through, &mut prior)?;
        records.extend(prior.into_iter().rev());
    }
    {
        let mut statement = connection.prepare(&new_query)?;
        let rows = statement.query(params![after_log_id, limit.clamp(1, 10_000)])?;
        read_record_rows(rows, self_author_id, &mut observed_through, &mut records)?;
    }
    Ok((records, observed_through))
}

pub fn max_chat_log_id(connection: &Connection) -> Result<i64> {
    let columns = table_columns(connection, "chatLogs")?;
    let Some(id_column) = pick(&columns, &["id", "logId", "_id"]) else {
        return Err(backend_error(
            "backend_chat_schema_unsupported",
            "chatLogs has no log id column",
        ));
    };
    max_log_id(connection, &id_column)
}

pub struct EphemeralV2Collector {
    settings: Settings,
    rooms: BTreeMap<String, EphemeralRoom>,
    self_author_id: Option<i64>,
    recovery_stats: Option<RecoveryStats>,
    last_signatures: BTreeMap<String, (u64, u128, u64, u128)>,
}

impl EphemeralV2Collector {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            rooms: BTreeMap::new(),
            self_author_id: None,
            recovery_stats: None,
            last_signatures: BTreeMap::new(),
        }
    }

    pub fn room_count(&self) -> usize {
        self.rooms.len()
    }

    pub fn room_ids(&self) -> Vec<String> {
        self.rooms.keys().cloned().collect()
    }

    pub fn source_identity(&self, room_id: &str) -> Result<(String, String)> {
        let room = self
            .rooms
            .get(room_id)
            .ok_or_else(|| Error::new("backend_room_not_ready", "The backend room is not ready"))?;
        Ok((room.source_hash.clone(), room.legacy_source_hash.clone()))
    }

    pub fn close(&mut self) {
        for room in self.rooms.values_mut() {
            room.wipe();
        }
        self.rooms.clear();
        self.self_author_id = None;
        self.recovery_stats = None;
        self.last_signatures.clear();
    }

    fn selected_rooms(&self) -> Result<Vec<RoomConfig>> {
        if self.settings.adapter != AdapterKind::Win32 {
            return Err(Error::new(
                "windows_required",
                "The v2 backend collector requires the win32 adapter",
            ));
        }
        let backend = self
            .settings
            .backend_collector
            .as_ref()
            .filter(|backend| backend.enabled)
            .ok_or_else(|| {
                Error::new(
                    "backend_disabled",
                    "The RAM-only backend collector is disabled",
                )
            })?;
        let mut selected = Vec::with_capacity(backend.room_ids.len());
        for room_id in &backend.room_ids {
            let room = self
                .settings
                .rooms
                .iter()
                .find(|room| &room.room_id == room_id)
                .filter(|room| room.enabled)
                .ok_or_else(|| {
                    Error::new(
                        "backend_room_not_allowed",
                        "A backend room id is not enabled in the local allowlist",
                    )
                    .with_detail("room_id", room_id.clone())
                })?;
            selected.push(room.clone());
        }
        if selected.is_empty() {
            return Err(Error::new(
                "backend_rooms_empty",
                "No backend rooms were selected",
            ));
        }
        Ok(selected)
    }

    pub fn bootstrap(&mut self, adapter: &mut dyn KakaoAdapter) -> Result<Value> {
        let selected = self.selected_rooms()?;
        self.close();
        let user_dir = active_user_dir()?;
        let pid = kakao_process_id()?;
        let backend = self.settings.backend_collector.as_ref().unwrap();
        if kakao_client_version(pid)? != backend.expected_client_version {
            return Err(Error::new(
                "backend_client_version_mismatch",
                "The installed KakaoTalk version has not passed the backend safety gate",
            ));
        }
        let no_open_hours = backend.no_open_hours;
        let chatlist_path = user_dir.join("chat_data").join("chatListInfo.edb");
        let talkuser_path = user_dir.join("TalkUserDB.edb");
        let (mut metadata_keys, metadata_stats) = recover_in_room(
            adapter,
            &selected[0].title,
            pid,
            &chatlist_path,
            no_open_hours,
        )?;
        let mut totals = metadata_stats;
        let Some(chatlist_key) = metadata_keys.remove(&chatlist_path) else {
            return Err(Error::new(
                "backend_metadata_key_missing",
                "The chat-list metadata key was not loaded during bootstrap",
            ));
        };
        let chatlist_connection =
            crate::backend_crypto::open_encrypted_snapshot(&chatlist_path, &chatlist_key)?;
        let mapping_result =
            resolve_room_chat_ids(&chatlist_connection, &selected, &BTreeMap::new());
        let mapping = match mapping_result {
            Ok(mapping) => mapping,
            Err(error)
                if error.code() == "backend_room_mapping_ambiguous" && talkuser_path.is_file() =>
            {
                let (mut talkuser_keys, talkuser_stats) = recover_in_room(
                    adapter,
                    &selected[0].title,
                    pid,
                    &talkuser_path,
                    no_open_hours,
                )?;
                add_stats(&mut totals, talkuser_stats);
                let Some(talkuser_key) = talkuser_keys.remove(&talkuser_path) else {
                    return Err(Error::new(
                        "backend_contacts_key_missing",
                        "The contacts key was not loaded during bootstrap",
                    ));
                };
                let contacts_connection =
                    crate::backend_crypto::open_encrypted_snapshot(&talkuser_path, &talkuser_key)?;
                let contacts = load_contacts(Some(&contacts_connection))?;
                resolve_room_chat_ids(&chatlist_connection, &selected, &contacts)?
            }
            Err(error) => return Err(error),
        };
        let chat_ids = selected
            .iter()
            .map(|room| mapping[&room.room_id])
            .collect::<Vec<_>>();
        let self_author_id = infer_self_author_id(&chatlist_connection, &chat_ids)?;
        drop(chatlist_connection);

        let mut runtime_rooms = BTreeMap::new();
        for room in &selected {
            let source = user_dir
                .join("chat_data")
                .join(format!("chatLogs_{}.edb", mapping[&room.room_id]));
            let (mut room_keys, room_stats) =
                recover_in_room(adapter, &room.title, pid, &source, no_open_hours)?;
            add_stats(&mut totals, room_stats);
            let Some(key) = room_keys.remove(&source) else {
                return Err(Error::new(
                    "backend_room_key_missing",
                    "A watched room key was not loaded during bootstrap",
                )
                .with_detail("room_id", room.room_id.clone()));
            };
            runtime_rooms.insert(
                room.room_id.clone(),
                EphemeralRoom {
                    room_id: room.room_id.clone(),
                    source_path: source.clone(),
                    source_hash: source_hash(&source)?,
                    legacy_source_hash: legacy_source_hash(&source)?,
                    key,
                },
            );
        }
        let last_signatures = runtime_rooms
            .iter()
            .map(|(room_id, room)| Ok((room_id.clone(), source_signature(&room.source_path)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let matched_database_count = totals.matched_database_count;
        let watched_room_count = runtime_rooms.len();
        self.rooms = runtime_rooms;
        self.self_author_id = Some(self_author_id);
        self.recovery_stats = Some(totals);
        self.last_signatures = last_signatures;
        Ok(serde_json::json!({
            "ok": true,
            "mode": "ram_only_v2",
            "watched_room_count": watched_room_count,
            "mapped_room_count": mapping.len(),
            "self_identity_unique": true,
            "client_version_verified": true,
            "key_persisted": false,
            "plaintext_db_persisted": false,
            "message_content_emitted": false,
            "matched_database_count": matched_database_count,
        }))
    }

    pub fn baseline(&self, room_id: &str) -> Result<(String, i64)> {
        let room = self
            .rooms
            .get(room_id)
            .ok_or_else(|| Error::new("backend_room_not_ready", "The backend room is not ready"))?;
        let connection =
            crate::backend_crypto::open_encrypted_snapshot(&room.source_path, &room.key)?;
        Ok((room.source_hash.clone(), max_chat_log_id(&connection)?))
    }

    pub fn read_since(
        &mut self,
        room_id: &str,
        after_log_id: i64,
        limit: i64,
    ) -> Result<(Vec<BackendRecord>, i64)> {
        let room = self
            .rooms
            .get(room_id)
            .ok_or_else(|| Error::new("backend_room_not_ready", "The backend room is not ready"))?;
        let signature = source_signature(&room.source_path)?;
        let connection =
            crate::backend_crypto::open_encrypted_snapshot(&room.source_path, &room.key)?;
        let (records, observed_through) = read_chat_records(
            &connection,
            after_log_id,
            self.self_author_id.ok_or_else(|| {
                Error::new(
                    "backend_not_ready",
                    "The backend collector has no self identity",
                )
            })?,
            limit,
            3,
        )?;
        // Without a signature the room counts as changed, so the next cycle reads the rest.
        if caught_up(&connection, observed_through)? {
            self.last_signatures.insert(room_id.to_owned(), signature);
        } else {
            self.last_signatures.remove(room_id);
        }
        Ok((records, observed_through))
    }

    /// Page through the current database snapshot while opening its decrypted view only once.
    pub fn scan_to_current(
        &self,
        room_id: &str,
        after_log_id: i64,
        page_size: i64,
        mut store_page: impl FnMut(&[BackendRecord], i64) -> Result<()>,
    ) -> Result<i64> {
        let room = self
            .rooms
            .get(room_id)
            .ok_or_else(|| Error::new("backend_room_not_ready", "The backend room is not ready"))?;
        let connection =
            crate::backend_crypto::open_encrypted_snapshot(&room.source_path, &room.key)?;
        let maximum = max_chat_log_id(&connection)?;
        if maximum < after_log_id {
            return Err(Error::new(
                "backend_cursor_ahead",
                "The cached backend cursor is ahead of the current chat database",
            ));
        }
        let mut cursor = after_log_id;
        while cursor < maximum {
            let (records, observed_through) =
                read_chat_records(&connection, cursor, self_author_id(self)?, page_size, 0)?;
            if observed_through <= cursor {
                break;
            }
            store_page(&records, observed_through)?;
            cursor = observed_through;
        }
        Ok(cursor)
    }

    /// Read exact cached log IDs so media metadata can be added without another full scan.
    pub fn read_records_by_ids(
        &self,
        room_id: &str,
        log_ids: &[i64],
    ) -> Result<Vec<BackendRecord>> {
        if log_ids.is_empty() {
            return Ok(Vec::new());
        }
        if log_ids.len() > 10_000 {
            return Err(Error::new(
                "backend_batch_too_large",
                "Attachment metadata lookup is limited to 10000 log IDs per call",
            ));
        }
        let room = self
            .rooms
            .get(room_id)
            .ok_or_else(|| Error::new("backend_room_not_ready", "The backend room is not ready"))?;
        let connection =
            crate::backend_crypto::open_encrypted_snapshot(&room.source_path, &room.key)?;
        let (id, author, kind, message, time) = required_chat_columns(&connection)?;
        let stored = pick(
            &table_columns(&connection, "chatLogs")?,
            &["attachement", "attachment"],
        );
        let selected = [&id, &author, &kind, &message, &time]
            .into_iter()
            .map(|column| quote_identifier(column))
            .chain(std::iter::once(
                stored.map_or("NULL".to_owned(), |column| quote_identifier(&column)),
            ))
            .collect::<Vec<_>>()
            .join(", ");
        let placeholders = std::iter::repeat_n("?", log_ids.len())
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!(
            "SELECT {selected} FROM chatLogs WHERE {} IN ({placeholders}) ORDER BY {}",
            quote_identifier(&id),
            quote_identifier(&id)
        );
        let mut statement = connection.prepare(&query)?;
        let rows = statement.query(params_from_iter(log_ids.iter()))?;
        let mut records = Vec::new();
        let mut observed_through = 0;
        read_record_rows(
            rows,
            self_author_id(self)?,
            &mut observed_through,
            &mut records,
        )?;
        Ok(records)
    }

    pub fn changed_room_ids(&self) -> Result<Vec<String>> {
        let mut changed = Vec::new();
        for (room_id, room) in &self.rooms {
            let signature = source_signature(&room.source_path)?;
            if self.last_signatures.get(room_id) != Some(&signature) {
                changed.push(room_id.clone());
            }
        }
        Ok(changed)
    }
}

fn self_author_id(collector: &EphemeralV2Collector) -> Result<i64> {
    collector.self_author_id.ok_or_else(|| {
        Error::new(
            "backend_not_ready",
            "The backend collector has no self identity",
        )
    })
}

fn add_stats(total: &mut RecoveryStats, next: RecoveryStats) {
    total.codec_context_count += next.codec_context_count;
    total.candidate_key_count += next.candidate_key_count;
    total.matched_database_count += next.matched_database_count;
}

/// Opening a room can mark its messages as read, so in the excluded hours the owner has to do it.
fn enter_room(
    adapter: &mut dyn KakaoAdapter,
    title: &str,
    no_open_hours: Option<NoOpenHours>,
    hour: u32,
) -> Result<()> {
    if !no_open_hours.is_some_and(|hours| hours.contains(hour)) {
        return adapter.begin_room_session(title);
    }
    adapter.enter_open_room(title).map_err(|error| {
        if error.code() != "room_not_open" {
            return error;
        }
        Error::new(
            "backend_no_open_hours",
            "Rooms are not opened automatically at this hour; open the watched room to continue",
        )
    })
}

fn recover_in_room(
    adapter: &mut dyn KakaoAdapter,
    title: &str,
    pid: u32,
    target: &Path,
    no_open_hours: Option<NoOpenHours>,
) -> KeyRecoveryResult {
    enter_room(adapter, title, no_open_hours, Local::now().hour())?;
    let recovered = recover_loaded_keys(pid, &[target.to_owned()]);
    let cleanup = adapter.end_room_session(title);
    match (recovered, cleanup) {
        (Ok(keys), Ok(())) => Ok(keys),
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
    }
}

#[cfg(windows)]
mod key_recovery {
    use std::collections::{HashMap, HashSet};
    use std::ffi::c_void;
    use std::fs::File;
    use std::io::Read;
    use std::path::PathBuf;
    use std::ptr;

    use sha2::{Digest, Sha256};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
        PAGE_WRITECOPY, VirtualQueryEx,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId};
    use zeroize::Zeroize;
    use zeroize::Zeroizing;

    use super::CODEC_PATTERN;
    use crate::backend_crypto::sqlite_header_oracle;
    use crate::backend_v2::{KeyRecoveryResult, PAGE_SIZE, RecoveryStats};
    use crate::errors::{Error, Result};

    const READABLE: [u32; 7] = [
        PAGE_READONLY,
        PAGE_READWRITE,
        PAGE_WRITECOPY,
        PAGE_EXECUTE_READ,
        PAGE_EXECUTE_READWRITE,
        PAGE_EXECUTE_WRITECOPY,
        0x80,
    ];
    const MAX_REGION_BYTES: usize = 256 << 20;
    const CHUNK_BYTES: usize = 4 << 20;
    const OVERLAP_BYTES: usize = CODEC_PATTERN.len() + 8;

    struct ProcessHandle(HANDLE);

    impl Drop for ProcessHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the handle was returned by OpenProcess and is owned here.
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain([0]).collect()
    }

    fn process_handle(pid: u32, access: u32) -> Result<ProcessHandle> {
        // SAFETY: opening a process for the requested read-only access is valid.
        let handle = unsafe { OpenProcess(access, 0, pid) };
        if handle.is_null() {
            return Err(Error::new(
                "process_read_failed",
                "KakaoTalk could not be opened for read-only process access",
            ));
        }
        Ok(ProcessHandle(handle))
    }

    pub fn kakao_process_id() -> Result<u32> {
        let class_name = wide("EVA_Window_Dblclk");
        let title = wide("카카오톡");
        // SAFETY: both inputs are NUL-terminated UTF-16 strings.
        let window = unsafe { FindWindowW(class_name.as_ptr(), title.as_ptr()) };
        if window.is_null() {
            return Err(Error::new(
                "kakao_not_running",
                "KakaoTalk main window was not found",
            ));
        }
        let mut pid = 0;
        // SAFETY: `pid` points to writable storage and `window` is a valid HWND.
        unsafe { GetWindowThreadProcessId(window, &mut pid) };
        if pid == 0 {
            return Err(Error::new(
                "backend_client_version_unavailable",
                "KakaoTalk process identity could not be read",
            ));
        }
        Ok(pid)
    }

    fn process_image_path(pid: u32) -> Result<String> {
        let handle = process_handle(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
        let mut path = vec![0u16; 32_768];
        let mut length = path.len() as u32;
        // SAFETY: the buffer is writable and the API is given its capacity.
        let ok = unsafe { QueryFullProcessImageNameW(handle.0, 0, path.as_mut_ptr(), &mut length) };
        if ok == 0 || length == 0 || length as usize > path.len() {
            return Err(Error::new(
                "backend_client_version_unavailable",
                "KakaoTalk executable path could not be read",
            ));
        }
        Ok(String::from_utf16_lossy(&path[..length as usize]))
    }

    pub fn kakao_client_version(pid: u32) -> Result<String> {
        let image_path = process_image_path(pid)?;
        let image_path = wide(&image_path);
        let mut ignored = 0u32;
        // SAFETY: `image_path` is a NUL-terminated path and `ignored` is writable.
        let size = unsafe { GetFileVersionInfoSizeW(image_path.as_ptr(), &mut ignored) };
        if size == 0 {
            return Err(Error::new(
                "backend_client_version_unavailable",
                "KakaoTalk version could not be read",
            ));
        }
        let mut data = Zeroizing::new(vec![0u8; size as usize]);
        // SAFETY: `data` is writable and has the required size.
        if unsafe { GetFileVersionInfoW(image_path.as_ptr(), 0, size, data.as_mut_ptr().cast()) }
            == 0
        {
            return Err(Error::new(
                "backend_client_version_unavailable",
                "KakaoTalk version could not be read",
            ));
        }
        let sub_block = wide("\\");
        let mut value: *mut c_void = ptr::null_mut();
        let mut value_size = 0;
        // SAFETY: version data and output pointers remain valid for this call.
        let ok = unsafe {
            VerQueryValueW(
                data.as_ptr().cast(),
                sub_block.as_ptr(),
                &mut value,
                &mut value_size,
            )
        };
        if ok == 0
            || value.is_null()
            || (value_size as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
        {
            return Err(Error::new(
                "backend_client_version_unavailable",
                "KakaoTalk version could not be read",
            ));
        }
        // SAFETY: VerQueryValueW returned a pointer to a complete fixed version structure.
        let info = unsafe { &*(value.cast::<VS_FIXEDFILEINFO>()) };
        Ok(format!(
            "{}.{}.{}.{}",
            info.dwFileVersionMS >> 16,
            info.dwFileVersionMS & 0xffff,
            info.dwFileVersionLS >> 16,
            info.dwFileVersionLS & 0xffff,
        ))
    }

    fn read_exact(handle: HANDLE, address: usize, size: usize) -> Option<Zeroizing<Vec<u8>>> {
        if address == 0 || size == 0 {
            return None;
        }
        let mut buffer = Zeroizing::new(vec![0u8; size]);
        let mut read = 0usize;
        // SAFETY: the local buffer is writable for `size` bytes. The remote address is
        // obtained from a readable KakaoTalk region or its codec structures.
        let ok = unsafe {
            ReadProcessMemory(
                handle,
                address as *const c_void,
                buffer.as_mut_ptr().cast(),
                size,
                &mut read,
            )
        };
        (ok != 0 && read == size).then_some(buffer)
    }

    fn dwords(raw: &[u8]) -> Vec<u32> {
        raw.as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| u32::from_le_bytes(*bytes))
            .collect()
    }

    fn candidate_keys_for_context(
        handle: HANDLE,
        context_address: usize,
    ) -> Vec<Zeroizing<Vec<u8>>> {
        let Some(raw) = read_exact(handle, context_address, 92) else {
            return Vec::new();
        };
        let values = dwords(&raw);
        if values.len() != 23
            || values[7] as usize != PAGE_SIZE
            || values[9] != 80
            || values[10] != 64
            || values[14] & 1 == 0
        {
            return Vec::new();
        }
        let mut candidates = Vec::new();
        for cipher_address in [values[19], values[20]] {
            let Some(cipher_raw) = read_exact(handle, cipher_address as usize, 96) else {
                continue;
            };
            let fields = dwords(&cipher_raw);
            if fields.len() != 24 {
                continue;
            }
            for field in [2, 3] {
                if let Some(candidate) = read_exact(handle, fields[field] as usize, 32)
                    && candidate.iter().any(|&byte| byte != 0)
                {
                    candidates.push(candidate);
                }
            }
        }
        candidates
    }

    pub fn recover_loaded_keys(pid: u32, targets: &[PathBuf]) -> KeyRecoveryResult {
        let mut first_pages = HashMap::<PathBuf, Zeroizing<Vec<u8>>>::new();
        for path in targets {
            let Ok(metadata) = std::fs::metadata(path) else {
                continue;
            };
            if metadata.len() < PAGE_SIZE as u64 {
                continue;
            }
            let mut page = Zeroizing::new(vec![0u8; PAGE_SIZE]);
            let Ok(mut file) = File::open(path) else {
                continue;
            };
            if file.read_exact(&mut page[..]).is_ok() {
                first_pages.insert(path.clone(), page);
            }
        }
        if first_pages.is_empty() {
            return Err(Error::new(
                "backend_targets_missing",
                "No encrypted KakaoTalk database targets were found",
            ));
        }
        let handle = process_handle(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
        let mut matches = HashMap::new();
        let mut seen_contexts = HashSet::new();
        let mut seen_key_hashes = HashSet::new();
        let mut stats = RecoveryStats::default();
        let mut address = 0usize;
        let maximum = 0x0000_7fff_ffff_ffffusize;
        while address < maximum && matches.len() < first_pages.len() {
            let mut info = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: `info` is writable and the process handle belongs to KakaoTalk.
            let queried = unsafe {
                VirtualQueryEx(
                    handle.0,
                    address as *const c_void,
                    &mut info,
                    std::mem::size_of_val(&info),
                )
            };
            if queried == 0 {
                break;
            }
            let base = info.BaseAddress as usize;
            let region_size = info.RegionSize;
            let protection = info.Protect & 0xff;
            let readable = info.State == MEM_COMMIT
                && READABLE.contains(&protection)
                && info.Protect & PAGE_GUARD == 0
                && info.Protect & PAGE_NOACCESS == 0;
            if readable && region_size > 0 && region_size <= MAX_REGION_BYTES {
                let mut overlap = Zeroizing::new(Vec::<u8>::new());
                for offset in (0..region_size).step_by(CHUNK_BYTES) {
                    let size = CHUNK_BYTES.min(region_size - offset);
                    let Some(chunk) = read_exact(handle.0, base + offset, size) else {
                        continue;
                    };
                    let mut search_data =
                        Zeroizing::new(Vec::with_capacity(overlap.len() + chunk.len()));
                    search_data.extend_from_slice(&overlap);
                    search_data.extend_from_slice(&chunk);
                    let search_base = base + offset - overlap.len();
                    if search_data.len() >= CODEC_PATTERN.len() {
                        for position in 0..=search_data.len() - CODEC_PATTERN.len() {
                            if search_data[position..position + CODEC_PATTERN.len()]
                                != CODEC_PATTERN
                                || position < 4
                            {
                                continue;
                            }
                            let context_address = search_base + position - 4;
                            if !seen_contexts.insert(context_address) {
                                continue;
                            }
                            stats.codec_context_count += 1;
                            for mut candidate in
                                candidate_keys_for_context(handle.0, context_address)
                            {
                                let digest = Sha256::digest(&candidate[..]);
                                if !seen_key_hashes.insert(digest.to_vec()) {
                                    candidate.zeroize();
                                    continue;
                                }
                                stats.candidate_key_count += 1;
                                for (path, first_page) in &first_pages {
                                    if !matches.contains_key(path)
                                        && sqlite_header_oracle(first_page, &candidate)
                                    {
                                        matches.insert(
                                            path.clone(),
                                            Zeroizing::new(candidate.to_vec()),
                                        );
                                    }
                                }
                                candidate.zeroize();
                                if matches.len() == first_pages.len() {
                                    break;
                                }
                            }
                            if matches.len() == first_pages.len() {
                                break;
                            }
                        }
                    }
                    let start = search_data.len().saturating_sub(OVERLAP_BYTES);
                    overlap.zeroize();
                    overlap.extend_from_slice(&search_data[start..]);
                    if matches.len() == first_pages.len() {
                        break;
                    }
                }
            }
            address = base.saturating_add(region_size.max(PAGE_SIZE));
        }
        stats.matched_database_count = matches.len();
        Ok((matches, stats))
    }
}

#[cfg(windows)]
pub use key_recovery::{kakao_client_version, kakao_process_id, recover_loaded_keys};

#[cfg(not(windows))]
pub fn kakao_process_id() -> Result<u32> {
    Err(Error::new(
        "windows_required",
        "The v2 backend collector must run in Windows",
    ))
}

#[cfg(not(windows))]
pub fn kakao_client_version(_pid: u32) -> Result<String> {
    Err(Error::new(
        "windows_required",
        "The v2 backend collector must run in Windows",
    ))
}

#[cfg(not(windows))]
pub fn recover_loaded_keys(_pid: u32, _targets: &[PathBuf]) -> KeyRecoveryResult {
    Err(Error::new(
        "windows_required",
        "The v2 backend collector must run in Windows",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata_connection() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE talkUser(userid INTEGER PRIMARY KEY, nickName TEXT, friendNickName TEXT);
                 INSERT INTO talkUser VALUES (20, 'direct', '직접 상대');
                 CREATE TABLE chatRoomList(chatId INTEGER PRIMARY KEY, chatRoomTitle TEXT, directChatMemberId INTEGER, titleDisplayMembers TEXT);
                 INSERT INTO chatRoomList VALUES (101, '지정 그룹', NULL, '[]');
                 INSERT INTO chatRoomList VALUES (102, '', 20, '[]');
                 CREATE TABLE chatMembers(chatId INTEGER, userId INTEGER, isActive INTEGER);
                 INSERT INTO chatMembers VALUES (101, 1, 1), (101, 2, 1), (102, 1, 1), (102, 20, 1);",
            )
            .unwrap();
        connection
    }

    fn room(room_id: &str, title: &str) -> RoomConfig {
        RoomConfig {
            room_id: room_id.to_owned(),
            title: title.to_owned(),
            my_name: String::new(),
            enabled: true,
            self_chat: false,
            schedule_watch_enabled: true,
            category: "general".to_owned(),
            tracking_policy: "schedule".to_owned(),
            source_label: String::new(),
            source_people: Vec::new(),
        }
    }

    #[test]
    fn metadata_maps_exact_rooms_and_infers_unique_self() {
        let connection = metadata_connection();
        let rooms = [
            room("room-group", "지정 그룹"),
            room("room-direct", "직접 상대"),
        ];
        let contacts = load_contacts(Some(&connection)).unwrap();
        let mapping = resolve_room_chat_ids(&connection, &rooms, &contacts).unwrap();
        let self_id = infer_self_author_id(
            &connection,
            &[mapping["room-group"], mapping["room-direct"]],
        )
        .unwrap();
        assert_eq!(mapping["room-group"], 101);
        assert_eq!(mapping["room-direct"], 102);
        assert_eq!(self_id, 1);
    }

    #[test]
    fn ambiguous_member_intersection_fails_closed() {
        let connection = metadata_connection();
        connection
            .execute("INSERT INTO chatMembers VALUES (102, 2, 1)", [])
            .unwrap();
        let error = infer_self_author_id(&connection, &[101, 102]).unwrap_err();
        assert_eq!(error.code(), "backend_self_identity_ambiguous");
    }

    #[test]
    fn direct_room_structure_narrows_common_members() {
        let connection = metadata_connection();
        connection.execute_batch("INSERT INTO chatRoomList VALUES (103, '다른 그룹', NULL, '[]'); INSERT INTO chatMembers VALUES (103, 1, 1), (103, 2, 1);").unwrap();
        assert_eq!(infer_self_author_id(&connection, &[101, 103]).unwrap(), 1);
    }

    #[test]
    fn reader_includes_bounded_context_and_every_new_row() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE chatLogs(id INTEGER PRIMARY KEY, authorId INTEGER, type INTEGER, message TEXT, sendAt INTEGER);
             INSERT INTO chatLogs VALUES (1, 2, 1, '이전 문맥', 100), (2, 1, 1, '내 메시지', 101), (3, 2, 1, '9월 3일 회의', 102), (4, 2, 2, 'attachment', 103);",
        ).unwrap();
        let (records, observed_through) = read_chat_records(&connection, 1, 1, 20, 1).unwrap();
        assert_eq!(observed_through, 4);
        assert_eq!(max_chat_log_id(&connection).unwrap(), 4);
        assert_eq!(
            records
                .iter()
                .map(|record| (record.log_id, record.sender))
                .collect::<Vec<_>>(),
            vec![
                (1, OTHER_SENDER),
                (2, SELF_SENDER),
                (3, OTHER_SENDER),
                (4, OTHER_SENDER)
            ]
        );
    }

    /// Has one open room, and notes every attempt to open another.
    struct Rooms {
        open: &'static str,
        opened: Vec<String>,
    }

    impl KakaoAdapter for Rooms {
        fn health(&mut self) -> Result<serde_json::Map<String, Value>> {
            unreachable!()
        }
        fn begin_room_session(&mut self, title: &str) -> Result<()> {
            self.opened.push(title.to_owned());
            Ok(())
        }
        fn enter_open_room(&mut self, title: &str) -> Result<()> {
            if title == self.open {
                return Ok(());
            }
            Err(Error::new("room_not_open", ""))
        }
        fn read_raw(&mut self, _: &str) -> Result<String> {
            unreachable!()
        }
    }

    #[test]
    fn during_excluded_hours_only_a_room_the_owner_opened_is_used() {
        let mut rooms = Rooms {
            open: "열린 방",
            opened: Vec::new(),
        };
        let night = Some(NoOpenHours { from: 1, until: 9 });
        enter_room(&mut rooms, "열린 방", night, 1).unwrap();
        let error = enter_room(&mut rooms, "닫힌 방", night, 8).unwrap_err();
        assert_eq!(error.code(), "backend_no_open_hours");
        assert!(rooms.opened.is_empty());

        enter_room(&mut rooms, "닫힌 방", night, 9).unwrap();
        enter_room(&mut rooms, "닫힌 방", night, 0).unwrap();
        enter_room(&mut rooms, "닫힌 방", None, 3).unwrap();
        assert_eq!(rooms.opened.len(), 3);
    }

    #[test]
    fn photos_files_and_replies_are_kept_with_a_label() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE chatLogs(logId INTEGER, authorId INTEGER, type INTEGER, message TEXT, sendAt INTEGER);
             INSERT INTO chatLogs VALUES
               (1, 2, 1, '글', 1), (2, 2, 2, '사진', 2), (3, 2, 18, '견적서.pdf', 3), (4, 1, 26, '네 확인했습니다', 4),
               (5, 2, 71, '공유한 제목', 5), (6, 2, 12, '', 6), (7, 2, 27, '사진 3장', 7), (8, 2, 999, '새 종류', 8),
               (9, 2, 999, '', 9), (10, 2, 0, '{\"feedType\":4}', 10), (11, 2, 16385, '지운 글', 11), (12, 2, 1, ' ', 12);",
        ).unwrap();
        let (records, through) = read_chat_records(&connection, 0, 1, 20, 0).unwrap();
        let kept = records
            .iter()
            .map(|r| (r.log_id, r.is_text, r.text.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            kept,
            [
                (1, true, "글"),
                (2, false, "[사진]"),
                (3, false, "[파일] 견적서.pdf"),
                (4, false, "네 확인했습니다"),
                (5, false, "[공유] 공유한 제목"),
                (6, false, "[이모티콘]"),
                (7, false, "[사진] 사진 3장"),
                (8, false, "[기타] 새 종류"),
            ]
        );
        // System notices and deleted messages are passed over, not read again.
        assert_eq!(through, 12);
    }

    #[test]
    fn attachments_and_cut_messages_are_noticed() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            r#"CREATE TABLE chatLogs(logId INTEGER, authorId INTEGER, type INTEGER, message TEXT, sendAt INTEGER, attachement TEXT);
             INSERT INTO chatLogs VALUES
               (1, 2, 1, '앞부분', 1, '{"path":"/a/b.txt","s":12000}'), (2, 2, 1, '짧은 글', 2, '{}'),
               (3, 2, 2, '사진', 3, '{"url":"https://a/1.jpg","s":5}'),
               (4, 2, 18, '견적서.pdf', 4, '{"url":"https://a/2","name":"견적서.pdf","size":5}'),
               (5, 2, 27, '사진 2장', 5, '{"imageUrls":["https://a/3.jpg","https://a/4.jpg"]}'),
               (6, 2, 18, '깨진.pdf', 6, 'not json'), (7, 2, 3, '동영상', 7, '{"url":"https://a/5.mp4"}');"#,
        ).unwrap();
        let (records, _) = read_chat_records(&connection, 0, 1, 20, 0).unwrap();
        assert!(records[0].is_cut && records[0].handoff_text().starts_with("앞부분\n("));
        assert_eq!(
            (records[0].text.as_str(), records[1].is_cut),
            ("앞부분", false)
        );
        let found = records
            .iter()
            .map(|r| {
                r.attachment
                    .as_ref()
                    .map(|a| (a.name.as_deref(), a.urls.len()))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            found,
            [
                None,
                None,
                Some((None, 1)),
                Some((Some("견적서.pdf"), 1)),
                Some((None, 2)),
                None,
                Some((None, 1))
            ]
        );
    }

    #[test]
    fn a_full_batch_is_not_mistaken_for_the_end_of_the_chat() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE chatLogs(id INTEGER PRIMARY KEY, authorId INTEGER, type INTEGER, message TEXT, sendAt INTEGER);
             INSERT INTO chatLogs VALUES (1, 2, 1, 'a', 1), (2, 2, 1, 'b', 2), (3, 2, 2, 'photo', 3);",
        ).unwrap();
        let (_, first) = read_chat_records(&connection, 0, 1, 2, 0).unwrap();
        assert_eq!(first, 2);
        assert!(!caught_up(&connection, first).unwrap());
        let (_, second) = read_chat_records(&connection, first, 1, 2, 0).unwrap();
        assert!(caught_up(&connection, second).unwrap());
    }

    #[test]
    fn dynamic_schema_identifiers_are_quoted_and_table_names_are_case_insensitive() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE chatLogs(id INTEGER, authorId INTEGER, type INTEGER, message TEXT, sendAt INTEGER); INSERT INTO chatLogs VALUES (1,2,1,'ok',1);").unwrap();
        assert_eq!(max_chat_log_id(&connection).unwrap(), 1);
        assert_eq!(table_columns(&connection, "CHATLOGS").unwrap().len(), 5);
    }

    #[test]
    fn replacing_a_database_changes_its_stable_source_identity() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("chatLogs_123.edb");
        let replacement = directory.path().join("replacement.edb");
        std::fs::write(&source, b"first").unwrap();
        std::fs::write(&replacement, b"second").unwrap();
        let original_hash = source_hash(&source).unwrap();
        std::fs::remove_file(&source).unwrap();
        std::fs::rename(&replacement, &source).unwrap();
        assert_ne!(source_hash(&source).unwrap(), original_hash);
    }
}
