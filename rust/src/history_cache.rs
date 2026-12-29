//! Persistent, allowlist-scoped message cache for database-backed reads.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::backend_v2::BackendRecord;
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
                 PRIMARY KEY (room_id, source_hash, log_id)
             );
             CREATE INDEX IF NOT EXISTS idx_history_cache_by_time
                 ON history_cache_messages(room_id, source_hash, sent_at, log_id);",
        )?;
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
            transaction.execute(
                "INSERT INTO history_cache_messages(
                     room_id, source_hash, log_id, sender_role, sent_at, text,
                     is_text, is_truncated, long_text_ref, full_text
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, NULL)
                 ON CONFLICT(room_id, source_hash, log_id) DO UPDATE SET
                     sender_role = excluded.sender_role,
                     sent_at = excluded.sent_at,
                     text = excluded.text,
                     is_text = excluded.is_text,
                     is_truncated = excluded.is_truncated,
                     long_text_ref = excluded.long_text_ref",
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

    pub fn reset_room(&mut self, room_id: &str, source_hash: &str) -> Result<()> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "DELETE FROM history_cache_messages WHERE room_id = ?",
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
                    CASE WHEN full_text IS NULL THEN long_text_ref ELSE NULL END
                 FROM history_cache_messages
                 WHERE room_id = ? AND source_hash = ? AND sent_at >= ? AND sent_at < ?
                 ORDER BY log_id DESC LIMIT ?"
            }
            (Some(_), None) => {
                "SELECT log_id, sender_role, sent_at, COALESCE(full_text, text), is_text,
                    CASE WHEN full_text IS NULL THEN is_truncated ELSE 0 END,
                    CASE WHEN full_text IS NULL THEN long_text_ref ELSE NULL END
                 FROM history_cache_messages
                 WHERE room_id = ? AND source_hash = ? AND sent_at >= ?
                 ORDER BY log_id DESC LIMIT ?"
            }
            (None, Some(_)) => {
                "SELECT log_id, sender_role, sent_at, COALESCE(full_text, text), is_text,
                    CASE WHEN full_text IS NULL THEN is_truncated ELSE 0 END,
                    CASE WHEN full_text IS NULL THEN long_text_ref ELSE NULL END
                 FROM history_cache_messages
                 WHERE room_id = ? AND source_hash = ? AND sent_at < ?
                 ORDER BY log_id DESC LIMIT ?"
            }
            (None, None) => {
                "SELECT log_id, sender_role, sent_at, COALESCE(full_text, text), is_text,
                    CASE WHEN full_text IS NULL THEN is_truncated ELSE 0 END,
                    CASE WHEN full_text IS NULL THEN long_text_ref ELSE NULL END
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
                    CASE WHEN full_text IS NULL THEN long_text_ref ELSE NULL END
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
        attachment: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
