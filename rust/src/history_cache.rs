//! Persistent, allowlist-scoped message cache for database-backed reads.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::backend_v2::{Attachment, AttachmentKind, BackendRecord};
use crate::errors::Result;

#[derive(Debug)]
pub struct HistoryCache {
    connection: Connection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomProgress {
    pub last_log_id: i64,
    pub initial_scan_complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMedia {
    pub index: i64,
    pub kind: AttachmentKind,
    pub name: Option<String>,
    pub local_path: String,
    pub mime_type: String,
    pub byte_size: i64,
    pub sha256: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CachedAttachment {
    #[serde(default)]
    kind: Option<AttachmentKind>,
    name: Option<String>,
    #[serde(default)]
    count: usize,
    /// Accepted only when upgrading an older cache that stored signed URLs.
    #[serde(default, skip_serializing)]
    urls: Vec<String>,
}

fn cached_attachment_json(attachment: Option<&Attachment>) -> Result<String> {
    let cached = attachment.map(|attachment| CachedAttachment {
        kind: Some(attachment.kind),
        name: attachment.name.clone(),
        count: attachment.count.max(attachment.urls.len()),
        urls: Vec::new(),
    });
    Ok(serde_json::to_string(&cached)?)
}

impl HistoryCache {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(path)?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS history_cache_rooms (
                 room_id TEXT PRIMARY KEY,
                 source_hash TEXT NOT NULL,
                 last_log_id INTEGER NOT NULL DEFAULT 0,
                 initial_scan_complete INTEGER NOT NULL DEFAULT 0,
                 updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS history_cache_messages (
                 room_id TEXT NOT NULL,
                 source_hash TEXT NOT NULL,
                 log_id INTEGER NOT NULL,
                 sender_role TEXT NOT NULL,
                 sent_at INTEGER NOT NULL,
                 text TEXT NOT NULL,
                 is_text INTEGER NOT NULL,
                 is_truncated INTEGER NOT NULL,
                 long_text_ref TEXT,
                 full_text TEXT,
                 attachment_json TEXT,
                 PRIMARY KEY (room_id, source_hash, log_id)
             );
             CREATE INDEX IF NOT EXISTS idx_history_cache_by_time
                 ON history_cache_messages(room_id, source_hash, sent_at, log_id);",
        )?;
        let has_attachment_json = {
            let mut statement = connection.prepare("PRAGMA table_info(history_cache_messages)")?;
            let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
            columns
                .collect::<rusqlite::Result<Vec<_>>>()?
                .iter()
                .any(|column| column == "attachment_json")
        };
        if !has_attachment_json {
            connection.execute(
                "ALTER TABLE history_cache_messages ADD COLUMN attachment_json TEXT",
                [],
            )?;
        }
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS history_cache_media (
                 room_id TEXT NOT NULL,
                 source_hash TEXT NOT NULL,
                 log_id INTEGER NOT NULL,
                 attachment_index INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 name TEXT,
                 local_path TEXT NOT NULL,
                 mime_type TEXT NOT NULL,
                 byte_size INTEGER NOT NULL,
                 sha256 TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 PRIMARY KEY (room_id, source_hash, log_id, attachment_index)
             );",
        )?;
        let legacy_rows = {
            let mut statement = connection.prepare(
                "SELECT rowid, attachment_json FROM history_cache_messages
                 WHERE attachment_json IS NOT NULL AND instr(attachment_json, '\"urls\"') > 0",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (row_id, legacy_json) in legacy_rows {
            let cached = serde_json::from_str::<Option<CachedAttachment>>(&legacy_json)
                .ok()
                .flatten()
                .map(|mut attachment| {
                    attachment.count = attachment.count.max(attachment.urls.len());
                    attachment.urls.clear();
                    attachment
                });
            let sanitized = serde_json::to_string(&cached)?;
            connection.execute(
                "UPDATE history_cache_messages SET attachment_json = ? WHERE rowid = ?",
                params![sanitized, row_id],
            )?;
        }
        Ok(Self { connection })
    }

    /// Reset a room when KakaoTalk has replaced the underlying database.
    pub fn ensure_room(&mut self, room_id: &str, source_hash: &str) -> Result<RoomProgress> {
        let previous: Option<(String, i64, bool)> = self
            .connection
            .query_row(
                "SELECT source_hash, last_log_id, initial_scan_complete
                 FROM history_cache_rooms WHERE room_id = ?",
                [room_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, i64>(2)? != 0)),
            )
            .optional()?;
        if previous
            .as_ref()
            .is_some_and(|(old_hash, _, _)| old_hash != source_hash)
        {
            let transaction = self
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            transaction.execute(
                "DELETE FROM history_cache_messages WHERE room_id = ?",
                [room_id],
            )?;
            transaction.execute(
                "DELETE FROM history_cache_media WHERE room_id = ?",
                [room_id],
            )?;
            transaction.execute(
                "UPDATE history_cache_rooms
                 SET source_hash = ?, last_log_id = 0, initial_scan_complete = 0, updated_at = unixepoch()
                 WHERE room_id = ?",
                params![source_hash, room_id],
            )?;
            transaction.commit()?;
            return Ok(RoomProgress {
                last_log_id: 0,
                initial_scan_complete: false,
            });
        }
        if let Some((_, last_log_id, initial_scan_complete)) = previous {
            return Ok(RoomProgress {
                last_log_id,
                initial_scan_complete,
            });
        }
        self.connection.execute(
            "INSERT INTO history_cache_rooms(room_id, source_hash, last_log_id,
                 initial_scan_complete, updated_at)
             VALUES (?, ?, 0, 0, unixepoch())",
            params![room_id, source_hash],
        )?;
        Ok(RoomProgress {
            last_log_id: 0,
            initial_scan_complete: false,
        })
    }

    pub fn store_page(
        &mut self,
        room_id: &str,
        source_hash: &str,
        records: &[BackendRecord],
        observed_through: i64,
    ) -> Result<()> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for record in records {
            let attachment_json = cached_attachment_json(record.attachment.as_ref())?;
            transaction.execute(
                "INSERT INTO history_cache_messages(
                     room_id, source_hash, log_id, sender_role, sent_at, text,
                     is_text, is_truncated, long_text_ref, full_text, attachment_json
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?)
                 ON CONFLICT(room_id, source_hash, log_id) DO UPDATE SET
                     sender_role = excluded.sender_role,
                     sent_at = excluded.sent_at,
                     text = excluded.text,
                     is_text = excluded.is_text,
                     is_truncated = excluded.is_truncated,
                     long_text_ref = excluded.long_text_ref,
                     attachment_json = excluded.attachment_json",
                params![
                    room_id,
                    source_hash,
                    record.log_id,
                    record.sender,
                    record.sent_at,
                    record.text,
                    record.is_text,
                    record.is_cut,
                    record.long_text_ref,
                    attachment_json,
                ],
            )?;
        }
        transaction.execute(
            "UPDATE history_cache_rooms
             SET last_log_id = MAX(last_log_id, ?), updated_at = unixepoch()
             WHERE room_id = ? AND source_hash = ?",
            params![observed_through, room_id, source_hash],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Find cached non-text rows whose attachment metadata still needs a one-time DB lookup.
    pub fn pending_attachment_log_ids(
        &self,
        room_id: &str,
        source_hash: &str,
        limit: usize,
    ) -> Result<Vec<i64>> {
        let mut statement = self.connection.prepare(
            "SELECT log_id FROM history_cache_messages
             WHERE room_id = ? AND source_hash = ? AND is_text = 0 AND attachment_json IS NULL
             ORDER BY log_id LIMIT ?",
        )?;
        let rows = statement.query_map(
            params![room_id, source_hash, limit.clamp(1, 10_000) as i64],
            |row| row.get(0),
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Store only durable attachment metadata. Signed download URLs are deliberately discarded.
    pub fn update_attachment_metadata(
        &mut self,
        room_id: &str,
        source_hash: &str,
        log_ids: &[i64],
        records: &[BackendRecord],
    ) -> Result<()> {
        if log_ids.is_empty() {
            return Ok(());
        }
        let by_id = records
            .iter()
            .map(|record| (record.log_id, record))
            .collect::<std::collections::BTreeMap<_, _>>();
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for log_id in log_ids {
            let attachment_json = cached_attachment_json(
                by_id
                    .get(log_id)
                    .and_then(|record| record.attachment.as_ref()),
            )?;
            transaction.execute(
                "UPDATE history_cache_messages SET attachment_json = ?
                 WHERE room_id = ? AND source_hash = ? AND log_id = ? AND attachment_json IS NULL",
                params![attachment_json, room_id, source_hash, log_id],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn mark_initial_scan_complete(&mut self, room_id: &str, source_hash: &str) -> Result<()> {
        self.connection.execute(
            "UPDATE history_cache_rooms
             SET initial_scan_complete = 1, updated_at = unixepoch()
             WHERE room_id = ? AND source_hash = ?",
            params![room_id, source_hash],
        )?;
        Ok(())
    }

    pub fn store_long_text(
        &mut self,
        room_id: &str,
        source_hash: &str,
        log_id: i64,
        text: &str,
    ) -> Result<()> {
        self.connection.execute(
            "UPDATE history_cache_messages
             SET full_text = ?, long_text_ref = NULL
             WHERE room_id = ? AND source_hash = ? AND log_id = ? AND is_truncated = 1",
            params![text, room_id, source_hash, log_id],
        )?;
        Ok(())
    }

    pub fn store_media(
        &mut self,
        room_id: &str,
        source_hash: &str,
        log_id: i64,
        media: &StoredMedia,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT INTO history_cache_media(
                 room_id, source_hash, log_id, attachment_index, kind, name,
                 local_path, mime_type, byte_size, sha256, created_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, unixepoch())
             ON CONFLICT(room_id, source_hash, log_id, attachment_index) DO UPDATE SET
                 kind = excluded.kind,
                 name = excluded.name,
                 local_path = excluded.local_path,
                 mime_type = excluded.mime_type,
                 byte_size = excluded.byte_size,
                 sha256 = excluded.sha256,
                 created_at = excluded.created_at",
            params![
                room_id,
                source_hash,
                log_id,
                media.index,
                media.kind.as_str(),
                media.name,
                media.local_path,
                media.mime_type,
                media.byte_size,
                media.sha256,
            ],
        )?;
        Ok(())
    }

    pub fn saved_media(
        &self,
        room_id: &str,
        source_hash: &str,
        log_id: i64,
    ) -> Result<Vec<StoredMedia>> {
        let mut statement = self.connection.prepare(
            "SELECT attachment_index, kind, name, local_path, mime_type, byte_size, sha256
             FROM history_cache_media
             WHERE room_id = ? AND source_hash = ? AND log_id = ?
             ORDER BY attachment_index",
        )?;
        let rows = statement.query_map(params![room_id, source_hash, log_id], stored_media)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn saved_media_item(
        &self,
        room_id: &str,
        source_hash: &str,
        log_id: i64,
        index: i64,
    ) -> Result<Option<StoredMedia>> {
        Ok(self
            .connection
            .query_row(
                "SELECT attachment_index, kind, name, local_path, mime_type, byte_size, sha256
                 FROM history_cache_media
                 WHERE room_id = ? AND source_hash = ? AND log_id = ? AND attachment_index = ?",
                params![room_id, source_hash, log_id, index],
                stored_media,
            )
            .optional()?)
    }

    pub fn reset_room(&mut self, room_id: &str, source_hash: &str) -> Result<()> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "DELETE FROM history_cache_messages WHERE room_id = ?",
            [room_id],
        )?;
        transaction.execute(
            "DELETE FROM history_cache_media WHERE room_id = ?",
            [room_id],
        )?;
        transaction.execute(
            "UPDATE history_cache_rooms
             SET source_hash = ?, last_log_id = 0, initial_scan_complete = 0, updated_at = unixepoch()
             WHERE room_id = ?",
            params![source_hash, room_id],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn progress(&self, room_id: &str, source_hash: &str) -> Result<RoomProgress> {
        Ok(self.connection.query_row(
            "SELECT last_log_id, initial_scan_complete FROM history_cache_rooms
             WHERE room_id = ? AND source_hash = ?",
            params![room_id, source_hash],
            |row| {
                Ok(RoomProgress {
                    last_log_id: row.get(0)?,
                    initial_scan_complete: row.get::<_, i64>(1)? != 0,
                })
            },
        )?)
    }

    pub fn history(
        &self,
        room_id: &str,
        source_hash: &str,
        start_at: Option<i64>,
        end_before: Option<i64>,
        limit: i64,
    ) -> Result<Vec<BackendRecord>> {
        let query = match (start_at, end_before) {
            (Some(_), Some(_)) => {
                "SELECT log_id, sender_role, sent_at, COALESCE(full_text, text), is_text,
                    CASE WHEN full_text IS NULL THEN is_truncated ELSE 0 END,
                    CASE WHEN full_text IS NULL THEN long_text_ref ELSE NULL END,
                    attachment_json
                 FROM history_cache_messages
                 WHERE room_id = ? AND source_hash = ? AND sent_at >= ? AND sent_at < ?
                 ORDER BY log_id DESC LIMIT ?"
            }
            (Some(_), None) => {
                "SELECT log_id, sender_role, sent_at, COALESCE(full_text, text), is_text,
                    CASE WHEN full_text IS NULL THEN is_truncated ELSE 0 END,
                    CASE WHEN full_text IS NULL THEN long_text_ref ELSE NULL END,
                    attachment_json
                 FROM history_cache_messages
                 WHERE room_id = ? AND source_hash = ? AND sent_at >= ?
                 ORDER BY log_id DESC LIMIT ?"
            }
            (None, Some(_)) => {
                "SELECT log_id, sender_role, sent_at, COALESCE(full_text, text), is_text,
                    CASE WHEN full_text IS NULL THEN is_truncated ELSE 0 END,
                    CASE WHEN full_text IS NULL THEN long_text_ref ELSE NULL END,
                    attachment_json
                 FROM history_cache_messages
                 WHERE room_id = ? AND source_hash = ? AND sent_at < ?
                 ORDER BY log_id DESC LIMIT ?"
            }
            (None, None) => {
                "SELECT log_id, sender_role, sent_at, COALESCE(full_text, text), is_text,
                    CASE WHEN full_text IS NULL THEN is_truncated ELSE 0 END,
                    CASE WHEN full_text IS NULL THEN long_text_ref ELSE NULL END,
                    attachment_json
                 FROM history_cache_messages
                 WHERE room_id = ? AND source_hash = ?
                 ORDER BY log_id DESC LIMIT ?"
            }
        };
        let mut statement = self.connection.prepare(query)?;
        let rows = match (start_at, end_before) {
            (Some(start), Some(end)) => statement.query_map(
                params![room_id, source_hash, start, end, limit.clamp(1, 10_000)],
                cached_record,
            )?,
            (Some(start), None) => statement.query_map(
                params![room_id, source_hash, start, limit.clamp(1, 10_000)],
                cached_record,
            )?,
            (None, Some(end)) => statement.query_map(
                params![room_id, source_hash, end, limit.clamp(1, 10_000)],
                cached_record,
            )?,
            (None, None) => statement.query_map(
                params![room_id, source_hash, limit.clamp(1, 10_000)],
                cached_record,
            )?,
        };
        let mut records = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        records.reverse();
        Ok(records)
    }

    pub fn message(
        &self,
        room_id: &str,
        source_hash: &str,
        log_id: i64,
    ) -> Result<Option<BackendRecord>> {
        Ok(self
            .connection
            .query_row(
                "SELECT log_id, sender_role, sent_at, COALESCE(full_text, text), is_text,
                    CASE WHEN full_text IS NULL THEN is_truncated ELSE 0 END,
                    CASE WHEN full_text IS NULL THEN long_text_ref ELSE NULL END,
                    attachment_json
                 FROM history_cache_messages
                 WHERE room_id = ? AND source_hash = ? AND log_id = ?",
                params![room_id, source_hash, log_id],
                cached_record,
            )
            .optional()?)
    }

    pub fn full_text(
        &self,
        room_id: &str,
        source_hash: &str,
        log_id: i64,
    ) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row(
                "SELECT full_text FROM history_cache_messages
                 WHERE room_id = ? AND source_hash = ? AND log_id = ?",
                params![room_id, source_hash, log_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }
}

fn cached_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<BackendRecord> {
    let sender: String = row.get(1)?;
    let attachment = row
        .get::<_, Option<String>>(7)?
        .map(|value| serde_json::from_str::<Option<CachedAttachment>>(&value))
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                7,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?
        .flatten()
        .map(|cached| {
            let kind = cached.kind.unwrap_or_else(|| {
                if cached.name.is_some() {
                    AttachmentKind::File
                } else {
                    AttachmentKind::Photo
                }
            });
            Attachment {
                kind,
                name: cached.name,
                count: cached.count.max(cached.urls.len()),
                urls: Vec::new(),
            }
        });
    Ok(BackendRecord {
        log_id: row.get(0)?,
        sender: if sender == crate::backend_v2::SELF_SENDER {
            crate::backend_v2::SELF_SENDER
        } else {
            crate::backend_v2::OTHER_SENDER
        },
        sent_at: row.get(2)?,
        text: row.get(3)?,
        is_text: row.get::<_, i64>(4)? != 0,
        is_cut: row.get::<_, i64>(5)? != 0,
        long_text_ref: row.get(6)?,
        attachment,
    })
}

fn stored_media(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredMedia> {
    let kind: String = row.get(1)?;
    let kind = match kind.as_str() {
        "photo" => AttachmentKind::Photo,
        "video" => AttachmentKind::Video,
        "file" => AttachmentKind::File,
        _ => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                format!("unknown media kind {kind}").into(),
            ));
        }
    };
    Ok(StoredMedia {
        index: row.get(0)?,
        kind,
        name: row.get(2)?,
        local_path: row.get(3)?,
        mime_type: row.get(4)?,
        byte_size: row.get(5)?,
        sha256: row.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn photo_record(log_id: i64, urls: &[&str]) -> BackendRecord {
        BackendRecord {
            log_id,
            sender: "other",
            sent_at: 200,
            text: "[사진]".to_owned(),
            is_text: false,
            is_cut: false,
            long_text_ref: None,
            attachment: Some(Attachment {
                kind: AttachmentKind::Photo,
                name: None,
                count: urls.len(),
                urls: urls.iter().map(|url| (*url).to_owned()).collect(),
            }),
        }
    }

    fn record(log_id: i64, sent_at: i64, text: &str, truncated: bool) -> BackendRecord {
        BackendRecord {
            log_id,
            sender: "other",
            sent_at,
            text: text.to_owned(),
            is_text: true,
            is_cut: truncated,
            long_text_ref: truncated.then(|| "https://talk.kakaocdn.net/long-text".to_owned()),
            attachment: None,
        }
    }

    #[test]
    fn cache_pages_resume_and_date_queries_return_latest_in_chronological_order() {
        let directory = tempfile::tempdir().unwrap();
        let mut cache = HistoryCache::open(&directory.path().join("history.sqlite3")).unwrap();
        assert_eq!(
            cache.ensure_room("room-one", "source-a").unwrap(),
            RoomProgress {
                last_log_id: 0,
                initial_scan_complete: false
            }
        );
        cache
            .store_page(
                "room-one",
                "source-a",
                &[record(1, 100, "one", false), record(2, 200, "two", true)],
                2,
            )
            .unwrap();
        assert_eq!(
            cache.progress("room-one", "source-a").unwrap(),
            RoomProgress {
                last_log_id: 2,
                initial_scan_complete: false
            }
        );
        cache
            .store_page("room-one", "source-a", &[record(3, 300, "three", false)], 3)
            .unwrap();
        cache
            .mark_initial_scan_complete("room-one", "source-a")
            .unwrap();

        let selected = cache
            .history("room-one", "source-a", Some(100), Some(300), 10)
            .unwrap();
        assert_eq!(
            selected
                .iter()
                .map(|message| (message.log_id, message.text.as_str()))
                .collect::<Vec<_>>(),
            [(1, "one"), (2, "two")]
        );
        assert!(selected[1].is_cut);
    }

    #[test]
    fn full_long_text_is_cached_and_source_changes_clear_prior_rows() {
        let directory = tempfile::tempdir().unwrap();
        let mut cache = HistoryCache::open(&directory.path().join("history.sqlite3")).unwrap();
        cache.ensure_room("room-one", "source-a").unwrap();
        cache
            .store_page(
                "room-one",
                "source-a",
                &[record(9, 900, "preview", true)],
                9,
            )
            .unwrap();
        cache
            .store_long_text("room-one", "source-a", 9, "complete message")
            .unwrap();
        let message = cache.message("room-one", "source-a", 9).unwrap().unwrap();
        assert_eq!(message.text, "complete message");
        assert!(!message.is_cut);
        assert_eq!(message.long_text_ref, None);

        assert_eq!(
            cache.ensure_room("room-one", "source-b").unwrap(),
            RoomProgress {
                last_log_id: 0,
                initial_scan_complete: false
            }
        );
        assert!(cache.message("room-one", "source-a", 9).unwrap().is_none());
    }

    #[test]
    fn attachment_metadata_is_cached_without_signed_urls_and_saved_media_stays_linked() {
        let directory = tempfile::tempdir().unwrap();
        let mut cache = HistoryCache::open(&directory.path().join("history.sqlite3")).unwrap();
        cache.ensure_room("room-one", "source-a").unwrap();
        let record = photo_record(7, &["https://talk.kakaocdn.net/signed-secret"]);
        cache
            .store_page("room-one", "source-a", &[record], 7)
            .unwrap();

        let cached = cache.message("room-one", "source-a", 7).unwrap().unwrap();
        let attachment = cached.attachment.unwrap();
        assert_eq!(attachment.kind, AttachmentKind::Photo);
        assert_eq!(attachment.count, 1);
        assert!(attachment.urls.is_empty());
        let stored: String = cache
            .connection
            .query_row(
                "SELECT attachment_json FROM history_cache_messages WHERE log_id = 7",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!stored.contains("kakaocdn"));

        let media = StoredMedia {
            index: 0,
            kind: AttachmentKind::Photo,
            name: None,
            local_path: directory
                .path()
                .join("saved.jpg")
                .to_string_lossy()
                .into_owned(),
            mime_type: "image/jpeg".to_owned(),
            byte_size: 123,
            sha256: "a".repeat(64),
        };
        cache
            .store_media("room-one", "source-a", 7, &media)
            .unwrap();
        assert_eq!(
            cache
                .saved_media_item("room-one", "source-a", 7, 0)
                .unwrap(),
            Some(media)
        );
        assert!(
            cache
                .pending_attachment_log_ids("room-one", "source-a", 500)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn attachment_metadata_backfill_marks_rows_without_attachments_complete() {
        let directory = tempfile::tempdir().unwrap();
        let mut cache = HistoryCache::open(&directory.path().join("history.sqlite3")).unwrap();
        cache.ensure_room("room-one", "source-a").unwrap();
        let mut old_style = record(8, 800, "[기타]", false);
        old_style.is_text = false;
        cache
            .store_page("room-one", "source-a", &[old_style.clone()], 8)
            .unwrap();
        cache
            .connection
            .execute(
                "UPDATE history_cache_messages SET attachment_json = NULL WHERE log_id = 8",
                [],
            )
            .unwrap();
        assert_eq!(
            cache
                .pending_attachment_log_ids("room-one", "source-a", 500)
                .unwrap(),
            [8]
        );
        cache
            .update_attachment_metadata("room-one", "source-a", &[8], &[old_style])
            .unwrap();
        assert!(
            cache
                .pending_attachment_log_ids("room-one", "source-a", 500)
                .unwrap()
                .is_empty()
        );
        assert!(
            cache
                .message("room-one", "source-a", 8)
                .unwrap()
                .unwrap()
                .attachment
                .is_none()
        );
    }

    #[test]
    fn old_cached_signed_urls_are_scrubbed_while_preserving_attachment_count() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite3");
        {
            let mut cache = HistoryCache::open(&path).unwrap();
            cache.ensure_room("room-one", "source-a").unwrap();
            cache
                .store_page(
                    "room-one",
                    "source-a",
                    &[record(11, 1_100, "[사진]", false)],
                    11,
                )
                .unwrap();
            cache
                .connection
                .execute(
                    "UPDATE history_cache_messages SET attachment_json = ? WHERE log_id = 11",
                    [r#"{"name":null,"urls":["https://talk.kakaocdn.net/signed-secret"]}"#],
                )
                .unwrap();
        }
        let cache = HistoryCache::open(&path).unwrap();
        let cached = cache.message("room-one", "source-a", 11).unwrap().unwrap();
        let attachment = cached.attachment.unwrap();
        assert_eq!(attachment.kind, AttachmentKind::Photo);
        assert_eq!(attachment.count, 1);
        assert!(attachment.urls.is_empty());
        let stored: String = cache
            .connection
            .query_row(
                "SELECT attachment_json FROM history_cache_messages WHERE log_id = 11",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!stored.contains("kakaocdn"));
    }
}
