//! Bounded local state for events and schedule candidates.
//!
//! Opaque local room IDs and fail-closed state boundaries were inspired by
//! https://github.com/channprj/kmsg. This module is an original implementation;
//! see THIRD_PARTY_NOTICES.md for attribution details.
//!
//! The schema and stored values are shared with the Python edition, so either
//! one can open a state file written by the other. The `commits` table is only used
//! by the Python edition, because this one cannot send messages.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::{Map, Value, json};

use crate::errors::{Error, Result};
use crate::fingerprint::{snapshot_fingerprint, tail_digests};
use crate::models::Message;
use crate::text::strip;

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS room_state (
        room_id TEXT PRIMARY KEY,
        fingerprint TEXT NOT NULL,
        tail_digests_json TEXT NOT NULL,
        observed_at REAL NOT NULL
    );
    CREATE TABLE IF NOT EXISTS events (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        room_id TEXT NOT NULL,
        fingerprint TEXT NOT NULL,
        payload_json TEXT NOT NULL,
        created_at REAL NOT NULL,
        delivered_at REAL
    );
    CREATE INDEX IF NOT EXISTS idx_events_pending
        ON events(delivered_at, created_at);
    CREATE TABLE IF NOT EXISTS schedule_candidates (
        candidate_id TEXT PRIMARY KEY,
        room_id TEXT NOT NULL,
        source_fingerprint TEXT NOT NULL,
        status TEXT NOT NULL,
        payload_json TEXT NOT NULL,
        calendar_event_id TEXT,
        created_at REAL NOT NULL,
        updated_at REAL NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_schedule_candidates_pending
        ON schedule_candidates(status, created_at);
    CREATE TABLE IF NOT EXISTS backend_room_state (
        room_id TEXT PRIMARY KEY,
        source_hash TEXT NOT NULL,
        last_log_id INTEGER NOT NULL,
        baseline_at REAL NOT NULL,
        observed_at REAL NOT NULL
    );
    CREATE TABLE IF NOT EXISTS backend_collector_status (
        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
        status TEXT NOT NULL,
        mode TEXT NOT NULL,
        watched_room_count INTEGER NOT NULL,
        mapped_room_count INTEGER NOT NULL,
        last_cycle_at REAL NOT NULL,
        error_code TEXT,
        last_candidate_count INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS commits (
        operation_hash TEXT PRIMARY KEY,
        idempotency_hash TEXT NOT NULL UNIQUE,
        room_id TEXT NOT NULL,
        text_hash TEXT NOT NULL,
        status TEXT NOT NULL,
        verified INTEGER NOT NULL,
        committed_at REAL NOT NULL
    );
";
const CANDIDATE_COLUMNS: &str =
    "candidate_id, room_id, source_fingerprint, status, calendar_event_id, payload_json";
const SCHEDULE_CANDIDATE_STATUSES: [&str; 6] = [
    "pending_analysis",
    "needs_user_choice",
    "registered",
    "dismissed",
    "stale",
    "failed",
];
const TERMINAL_STATUSES: [&str; 4] = ["registered", "dismissed", "stale", "failed"];

#[derive(Debug)]
pub struct Observation {
    pub baseline: bool,
    pub fingerprint: String,
    pub new_messages: Vec<Message>,
    pub uncertain_overlap: bool,
}

/// Seconds since the Unix epoch.
fn unix_time() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// Return the safest end index for the longest previous suffix in current.
///
/// The latest occurrence wins when identical digest sequences repeat. That can
/// conservatively miss an ambiguous duplicate, but it avoids replaying an old
/// message as new and accidentally triggering a duplicate reply.
fn longest_tail_overlap_end(previous: &[String], current: &[String]) -> Option<usize> {
    (1..=previous.len().min(current.len()))
        .rev()
        .find_map(|size| {
            let target = &previous[previous.len() - size..];
            current
                .windows(size)
                .rposition(|window| window == target)
                .map(|start| start + size)
        })
}

/// Merge a stored JSON object into a row the way the Python edition does.
fn with_payload(row: Value, payload_json: &str) -> Result<Map<String, Value>> {
    let (Value::Object(mut row), Value::Object(payload)) =
        (row, serde_json::from_str(payload_json)?)
    else {
        return Err(Error::Internal("stored payload is not an object".into()));
    };
    row.extend(payload);
    Ok(row)
}

fn candidate_from_row(row: &Row<'_>) -> rusqlite::Result<(Value, String)> {
    Ok((
        json!({
            "candidate_id": row.get::<_, String>("candidate_id")?,
            "room_id": row.get::<_, String>("room_id")?,
            "source_fingerprint": row.get::<_, String>("source_fingerprint")?,
            "status": row.get::<_, String>("status")?,
            "calendar_event_id": row.get::<_, Option<String>>("calendar_event_id")?,
        }),
        row.get("payload_json")?,
    ))
}

fn find_candidate(connection: &Connection, candidate_id: &str) -> Result<Map<String, Value>> {
    let (row, payload) = connection
        .query_row(
            &format!("SELECT {CANDIDATE_COLUMNS} FROM schedule_candidates WHERE candidate_id = ?"),
            [candidate_id],
            candidate_from_row,
        )
        .optional()?
        .ok_or_else(|| {
            Error::new(
                "schedule_candidate_not_found",
                "schedule candidate was not found",
            )
        })?;
    with_payload(row, &payload)
}

/// Small SQLite state store.
///
/// Transcript history is never persisted. Room state keeps only hashes; event
/// payload text is retained for the configured short window and then purged.
pub struct StateStore {
    connection: Connection,
}

impl StateStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let connection = Connection::open(path)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.execute_batch(SCHEMA)?;
        Ok(Self { connection })
    }

    pub fn backend_collector_status(&self) -> Result<Option<Value>> {
        let status = self
            .connection
            .query_row(
                "SELECT status, mode, watched_room_count, mapped_room_count, last_cycle_at,
                        error_code, last_candidate_count
                 FROM backend_collector_status WHERE singleton = 1",
                [],
                |row| {
                    Ok(json!({
                        "status": row.get::<_, String>(0)?,
                        "mode": row.get::<_, String>(1)?,
                        "watched_room_count": row.get::<_, i64>(2)?,
                        "mapped_room_count": row.get::<_, i64>(3)?,
                        "last_cycle_at": row.get::<_, f64>(4)?,
                        "error_code": row.get::<_, Option<String>>(5)?,
                        "last_candidate_count": row.get::<_, i64>(6)?,
                    }))
                },
            )
            .optional()?;
        Ok(status)
    }

    pub fn backend_cursor(&self, room_id: &str, source_hash: &str) -> Result<Option<i64>> {
        let row = self
            .connection
            .query_row(
                "SELECT source_hash, last_log_id FROM backend_room_state WHERE room_id = ?",
                [room_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        let Some((stored_hash, last_log_id)) = row else {
            return Ok(None);
        };
        if stored_hash != source_hash {
            return Err(Error::new(
                "backend_source_changed",
                "The backend source identity changed; automatic re-baselining was refused",
            ));
        }
        Ok(Some(last_log_id))
    }

    pub fn migrate_backend_source_identity(
        &mut self,
        room_id: &str,
        legacy_source_hash: &str,
        source_hash: &str,
    ) -> Result<bool> {
        if legacy_source_hash.len() != 64 || source_hash.len() != 64 {
            return Err(Error::new(
                "invalid_backend_cursor",
                "backend source identity is invalid",
            ));
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored: Option<String> = transaction
            .query_row(
                "SELECT source_hash FROM backend_room_state WHERE room_id = ?",
                [room_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(stored) = stored else {
            return Ok(false);
        };
        if stored == source_hash {
            return Ok(false);
        }
        if stored != legacy_source_hash {
            return Err(Error::new(
                "backend_source_changed",
                "The backend source identity changed; migration was refused",
            ));
        }
        let updated = transaction.execute(
            "UPDATE backend_room_state SET source_hash = ? WHERE room_id = ? AND source_hash = ?",
            params![source_hash, room_id, legacy_source_hash],
        )?;
        if updated != 1 {
            return Err(Error::new(
                "backend_cursor_race",
                "backend cursor changed concurrently",
            ));
        }
        transaction.commit()?;
        Ok(true)
    }

    pub fn ensure_backend_cursor(
        &mut self,
        room_id: &str,
        source_hash: &str,
        baseline_log_id: i64,
    ) -> Result<(bool, i64)> {
        if baseline_log_id < 0 || source_hash.len() != 64 {
            return Err(Error::new(
                "invalid_backend_cursor",
                "backend cursor input is invalid",
            ));
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored: Option<(String, i64)> = transaction
            .query_row(
                "SELECT source_hash, last_log_id FROM backend_room_state WHERE room_id = ?",
                [room_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((stored_hash, last_log_id)) = stored {
            if stored_hash != source_hash {
                return Err(Error::new(
                    "backend_source_changed",
                    "The backend source identity changed; automatic re-baselining was refused",
                ));
            }
            transaction.commit()?;
            return Ok((false, last_log_id));
        }
        let now = unix_time();
        transaction.execute(
            "INSERT INTO backend_room_state(room_id, source_hash, last_log_id, baseline_at, observed_at)
             VALUES (?, ?, ?, ?, ?)",
            params![room_id, source_hash, baseline_log_id, now, now],
        )?;
        transaction.commit()?;
        Ok((true, baseline_log_id))
    }

    pub fn commit_backend_batch(
        &mut self,
        room_id: &str,
        source_hash: &str,
        expected_log_id: i64,
        observed_through_log_id: i64,
        candidates: &[(String, String, Value)],
    ) -> Result<usize> {
        if observed_through_log_id < expected_log_id {
            return Err(Error::new(
                "invalid_backend_cursor",
                "backend cursor cannot move backwards",
            ));
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored: Option<(String, i64)> = transaction
            .query_row(
                "SELECT source_hash, last_log_id FROM backend_room_state WHERE room_id = ?",
                [room_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if stored
            .as_ref()
            .is_none_or(|(hash, cursor)| hash != source_hash || *cursor != expected_log_id)
        {
            return Err(Error::new(
                "backend_cursor_race",
                "backend cursor is missing, changed, or was advanced concurrently",
            ));
        }
        let now = unix_time();
        let mut created = 0;
        for (candidate_id, source_fingerprint, payload) in candidates {
            created += transaction.execute(
                "INSERT OR IGNORE INTO schedule_candidates(
                     candidate_id, room_id, source_fingerprint, status,
                     payload_json, calendar_event_id, created_at, updated_at
                 ) VALUES (?, ?, ?, 'pending_analysis', ?, NULL, ?, ?)",
                params![
                    candidate_id,
                    room_id,
                    source_fingerprint,
                    payload.to_string(),
                    now,
                    now
                ],
            )?;
        }
        let updated = transaction.execute(
            "UPDATE backend_room_state SET last_log_id = ?, observed_at = ?
             WHERE room_id = ? AND source_hash = ? AND last_log_id = ?",
            params![
                observed_through_log_id,
                now,
                room_id,
                source_hash,
                expected_log_id
            ],
        )?;
        if updated != 1 {
            return Err(Error::new(
                "backend_cursor_race",
                "backend cursor changed concurrently",
            ));
        }
        transaction.commit()?;
        Ok(created)
    }

    pub fn update_backend_collector_status(
        &self,
        status: &str,
        watched_room_count: usize,
        mapped_room_count: usize,
        error_code: Option<&str>,
        last_candidate_count: usize,
    ) -> Result<()> {
        self.connection.execute(
            "INSERT INTO backend_collector_status(
                 singleton, status, mode, watched_room_count, mapped_room_count,
                 last_cycle_at, error_code, last_candidate_count
             ) VALUES (1, ?, 'ram_only_v2', ?, ?, ?, ?, ?)
             ON CONFLICT(singleton) DO UPDATE SET
                 status = excluded.status,
                 watched_room_count = excluded.watched_room_count,
                 mapped_room_count = excluded.mapped_room_count,
                 last_cycle_at = excluded.last_cycle_at,
                 error_code = excluded.error_code,
                 last_candidate_count = excluded.last_candidate_count",
            params![
                status,
                watched_room_count as i64,
                mapped_room_count as i64,
                unix_time(),
                error_code,
                last_candidate_count as i64
            ],
        )?;
        Ok(())
    }

    pub fn update_snapshot(&mut self, room_id: &str, messages: &[Message]) -> Result<Observation> {
        let current_digests = tail_digests(messages);
        let fingerprint = snapshot_fingerprint(room_id, messages);

        // Immediate: another process may observe the same room concurrently.
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous: Option<(String, String)> = transaction
            .query_row(
                "SELECT fingerprint, tail_digests_json FROM room_state WHERE room_id = ?",
                [room_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let baseline = previous.is_none();
        let mut uncertain_overlap = false;
        let mut new_messages = Vec::new();
        if let Some((previous_fingerprint, previous_digests)) = previous
            && previous_fingerprint != fingerprint
            && !messages.is_empty()
        {
            let previous_digests: Vec<String> = serde_json::from_str(&previous_digests)?;
            let start = match longest_tail_overlap_end(&previous_digests, &current_digests) {
                Some(end) => messages.len() - current_digests.len() + end,
                None => {
                    uncertain_overlap = true;
                    messages.len() - 1
                }
            };
            new_messages = messages[start..].to_vec();
        }
        transaction.execute(
            "INSERT INTO room_state(room_id, fingerprint, tail_digests_json, observed_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(room_id) DO UPDATE SET
                 fingerprint = excluded.fingerprint,
                 tail_digests_json = excluded.tail_digests_json,
                 observed_at = excluded.observed_at",
            params![
                room_id,
                fingerprint,
                serde_json::to_string(&current_digests)?,
                unix_time()
            ],
        )?;
        transaction.commit()?;

        Ok(Observation {
            baseline,
            fingerprint,
            new_messages,
            uncertain_overlap,
        })
    }

    pub fn append_event(
        &self,
        room_id: &str,
        fingerprint: &str,
        messages: &[Message],
        uncertain_overlap: bool,
    ) -> Result<i64> {
        let payload = json!({"messages": messages, "uncertain_overlap": uncertain_overlap});
        self.connection.execute(
            "INSERT INTO events(room_id, fingerprint, payload_json, created_at)
             VALUES (?, ?, ?, ?)",
            params![room_id, fingerprint, payload.to_string(), unix_time()],
        )?;
        Ok(self.connection.last_insert_rowid())
    }

    pub fn poll_events(
        &self,
        room_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Map<String, Value>>> {
        let events = self.pending_events(room_id, limit)?;
        for event in &events {
            self.mark_event_delivered(event["event_id"].as_i64().unwrap_or_default())?;
        }
        Ok(events)
    }

    pub fn pending_events(
        &self,
        room_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Map<String, Value>>> {
        let mut statement = self.connection.prepare(
            "SELECT id, room_id, fingerprint, created_at, payload_json FROM events
             WHERE delivered_at IS NULL AND (?1 IS NULL OR room_id = ?1)
             ORDER BY id LIMIT ?2",
        )?;
        let rows = statement.query_map(params![room_id, limit.clamp(1, 100)], |row| {
            Ok((
                json!({
                    "event_id": row.get::<_, i64>(0)?,
                    "room_id": row.get::<_, String>(1)?,
                    "fingerprint": row.get::<_, String>(2)?,
                    "created_at": row.get::<_, f64>(3)?,
                }),
                row.get::<_, String>(4)?,
            ))
        })?;
        rows.map(|row| {
            let (event, payload) = row?;
            with_payload(event, &payload)
        })
        .collect()
    }

    pub fn mark_event_delivered(&self, event_id: i64) -> Result<bool> {
        let changed = self.connection.execute(
            "UPDATE events SET delivered_at = ? WHERE id = ? AND delivered_at IS NULL",
            params![unix_time(), event_id],
        )?;
        Ok(changed == 1)
    }

    pub fn purge_events(&self, retention_minutes: i64) -> Result<usize> {
        let cutoff = unix_time() - retention_minutes as f64 * 60.0;
        Ok(self
            .connection
            .execute("DELETE FROM events WHERE created_at < ?", [cutoff])?)
    }

    /// Insert one idempotent, bounded schedule candidate.
    ///
    /// The caller owns candidate-id construction. A duplicate source must be a
    /// no-op so watcher restarts cannot produce duplicate calendar work.
    pub fn append_schedule_candidate(
        &self,
        candidate_id: &str,
        room_id: &str,
        source_fingerprint: &str,
        payload: &Value,
    ) -> Result<bool> {
        let now = unix_time();
        let inserted = self.connection.execute(
            "INSERT OR IGNORE INTO schedule_candidates(
                 candidate_id, room_id, source_fingerprint, status,
                 payload_json, calendar_event_id, created_at, updated_at
             ) VALUES (?, ?, ?, 'pending_analysis', ?, NULL, ?, ?)",
            params![
                candidate_id,
                room_id,
                source_fingerprint,
                payload.to_string(),
                now,
                now
            ],
        )?;
        Ok(inserted == 1)
    }

    /// Return only candidates awaiting first scheduling analysis.
    ///
    /// `needs_user_choice` has already been surfaced to the user and must not
    /// be consumed again by a periodic worker; terminal records stay available
    /// only by id for audit/readback until retention purges them.
    pub fn pending_schedule_candidates(&self, limit: i64) -> Result<Vec<Map<String, Value>>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {CANDIDATE_COLUMNS} FROM schedule_candidates
             WHERE status = 'pending_analysis'
             ORDER BY created_at, candidate_id LIMIT ?"
        ))?;
        let rows = statement.query_map([limit.clamp(1, 100)], candidate_from_row)?;
        rows.map(|row| {
            let (candidate, payload) = row?;
            with_payload(candidate, &payload)
        })
        .collect()
    }

    /// Count first-pass candidates of the given rooms without decoding payloads.
    pub fn pending_schedule_candidate_count<'a>(
        &self,
        room_ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<i64> {
        let mut statement = self.connection.prepare(
            "SELECT COUNT(*) FROM schedule_candidates
             WHERE status = 'pending_analysis' AND room_id = ?",
        )?;
        let mut total = 0;
        for room_id in room_ids {
            total += statement.query_row([room_id], |row| row.get::<_, i64>(0))?;
        }
        Ok(total)
    }

    pub fn get_schedule_candidate(&self, candidate_id: &str) -> Result<Map<String, Value>> {
        find_candidate(&self.connection, candidate_id)
    }

    pub fn update_schedule_candidate(
        &mut self,
        candidate_id: &str,
        status: &str,
        calendar_event_id: &str,
    ) -> Result<Map<String, Value>> {
        if !SCHEDULE_CANDIDATE_STATUSES.contains(&status) {
            return Err(Error::new(
                "invalid_schedule_candidate_status",
                "invalid schedule candidate status",
            ));
        }
        if status == "registered" && strip(calendar_event_id).is_empty() {
            return Err(Error::new(
                "calendar_readback_required",
                "registered schedule candidates require a calendar event readback id",
            ));
        }

        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = find_candidate(&transaction, candidate_id)?;
        let current = existing["status"].as_str().unwrap_or_default();
        if TERMINAL_STATUSES.contains(&current) {
            return Err(Error::new(
                "schedule_candidate_terminal",
                "schedule candidate is already terminal and cannot change",
            ));
        }
        let allowed = match current {
            "pending_analysis" => status != "pending_analysis",
            "needs_user_choice" => TERMINAL_STATUSES.contains(&status),
            _ => false,
        };
        if !allowed {
            return Err(Error::new(
                "invalid_schedule_candidate_transition",
                "invalid schedule candidate status transition",
            ));
        }
        let calendar_event_id = (!calendar_event_id.is_empty()).then(|| strip(calendar_event_id));
        transaction.execute(
            "UPDATE schedule_candidates
             SET status = ?, calendar_event_id = ?, updated_at = ?
             WHERE candidate_id = ?",
            params![status, calendar_event_id, unix_time(), candidate_id],
        )?;
        let updated = find_candidate(&transaction, candidate_id)?;
        transaction.commit()?;
        Ok(updated)
    }

    pub fn purge_terminal_schedule_candidates(&self, retention_minutes: i64) -> Result<usize> {
        let cutoff = unix_time() - retention_minutes as f64 * 60.0;
        Ok(self.connection.execute(
            "DELETE FROM schedule_candidates
             WHERE status IN ('registered', 'dismissed', 'stale', 'failed') AND updated_at < ?",
            [cutoff],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, StateStore) {
        let directory = tempfile::tempdir().unwrap();
        let state = StateStore::open(&directory.path().join("nested/state.sqlite3")).unwrap();
        (directory, state)
    }

    fn message(sender: &str, time: &str, text: &str) -> Message {
        Message::text(sender, time, text)
    }

    fn texts(observation: &Observation) -> Vec<&str> {
        observation
            .new_messages
            .iter()
            .map(|message| message.text.as_str())
            .collect()
    }

    #[test]
    fn snapshot_baseline_then_only_appended_messages() {
        let (_directory, mut state) = store();
        let mut messages = vec![message("A", "10:00", "one"), message("B", "10:01", "two")];
        let baseline = state.update_snapshot("room-a", &messages).unwrap();
        assert!(baseline.baseline && baseline.new_messages.is_empty());

        messages.push(message("A", "10:02", "three"));
        let observed = state.update_snapshot("room-a", &messages).unwrap();
        assert!(!observed.baseline);
        assert_eq!(texts(&observed), ["three"]);
    }

    #[test]
    fn snapshot_uses_longest_tail_overlap_when_last_message_repeats() {
        let (_directory, mut state) = store();
        let first = [
            message("A", "10:00", "one"),
            message("B", "10:01", "two"),
            message("C", "10:02", "repeat"),
        ];
        state.update_snapshot("room-a", &first).unwrap();
        let second = [
            first[1].clone(),
            first[2].clone(),
            message("D", "10:03", "new-before-repeat"),
            first[2].clone(),
            message("E", "10:04", "new-after-repeat"),
        ];
        let observed = state.update_snapshot("room-a", &second).unwrap();
        assert_eq!(
            texts(&observed),
            ["new-before-repeat", "repeat", "new-after-repeat"]
        );
        assert!(!observed.uncertain_overlap);
    }

    #[test]
    fn overlap_is_mapped_back_when_transcript_exceeds_the_tail() {
        let (_directory, mut state) = store();
        let mut messages: Vec<Message> = (0..30)
            .map(|index| message("A", "10:00", &format!("message {index}")))
            .collect();
        state.update_snapshot("room-a", &messages).unwrap();
        messages.push(message("A", "10:01", "latest"));
        let observed = state.update_snapshot("room-a", &messages).unwrap();
        assert_eq!(texts(&observed), ["latest"]);

        let unrelated = [message("B", "11:00", "x"), message("B", "11:01", "y")];
        let observed = state.update_snapshot("room-a", &unrelated).unwrap();
        assert!(observed.uncertain_overlap);
        assert_eq!(texts(&observed), ["y"]);
    }

    #[test]
    fn room_state_persists_only_digests_not_transcript() {
        let (_directory, mut state) = store();
        state
            .update_snapshot("room-a", &[message("A", "10:00", "sensitive text")])
            .unwrap();
        let stored: String = state
            .connection
            .query_row("SELECT tail_digests_json FROM room_state", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(!stored.contains("sensitive text"));
        let digests: Vec<String> = serde_json::from_str(&stored).unwrap();
        assert_eq!(digests[0].len(), 64);
    }

    #[test]
    fn events_are_at_most_once_per_poll() {
        let (_directory, state) = store();
        let event_id = state
            .append_event("room-a", "f", &[message("A", "10:00", "hello")], false)
            .unwrap();
        assert!(state.poll_events(Some("room-b"), 20).unwrap().is_empty());
        let first = state.poll_events(None, 20).unwrap();
        assert_eq!(first[0]["event_id"], event_id);
        assert_eq!(first[0]["messages"][0]["text"], "hello");
        assert!(state.poll_events(None, 20).unwrap().is_empty());
    }

    #[test]
    fn schedule_candidate_queue_is_idempotent() {
        let (_directory, state) = store();
        let payload = json!({"context": [{"text": "9월 3일 회의"}]});
        let append = || {
            state
                .append_schedule_candidate("candidate-a", "room-a", "a", &payload)
                .unwrap()
        };
        assert!(append());
        assert!(!append());
        assert_eq!(
            Value::from(state.pending_schedule_candidates(20).unwrap()),
            json!([{
                "candidate_id": "candidate-a",
                "room_id": "room-a",
                "source_fingerprint": "a",
                "status": "pending_analysis",
                "calendar_event_id": null,
                "context": [{"text": "9월 3일 회의"}],
            }])
        );
        assert_eq!(
            state.pending_schedule_candidate_count(["room-a"]).unwrap(),
            1
        );
        assert_eq!(state.pending_schedule_candidate_count([]).unwrap(), 0);
    }

    #[test]
    fn schedule_candidate_transitions_are_guarded() {
        let (_directory, mut state) = store();
        state
            .append_schedule_candidate("candidate-a", "room-a", "a", &json!({}))
            .unwrap();
        let mut update = |status: &str, event: &str| {
            state
                .update_schedule_candidate("candidate-a", status, event)
                .map(|candidate| candidate["status"].clone())
                .map_err(|error| error.code())
        };
        assert_eq!(
            update("pending_analysis", ""),
            Err("invalid_schedule_candidate_transition")
        );
        assert_eq!(
            update("needs_user_choice", ""),
            Ok(json!("needs_user_choice"))
        );
        assert_eq!(
            update("needs_user_choice", ""),
            Err("invalid_schedule_candidate_transition")
        );
        assert_eq!(update("registered", " "), Err("calendar_readback_required"));
        assert_eq!(update("registered", "event-123"), Ok(json!("registered")));
        assert_eq!(update("dismissed", ""), Err("schedule_candidate_terminal"));
        assert_eq!(
            update("not-a-status", ""),
            Err("invalid_schedule_candidate_status")
        );
    }

    #[test]
    fn terminal_schedule_candidate_purge_keeps_pending_work() {
        let (_directory, mut state) = store();
        for candidate_id in ["terminal", "pending"] {
            state
                .append_schedule_candidate(candidate_id, "room-a", "a", &json!({}))
                .unwrap();
        }
        state
            .update_schedule_candidate("terminal", "registered", "calendar-id")
            .unwrap();
        state
            .connection
            .execute("UPDATE schedule_candidates SET updated_at = 0", [])
            .unwrap();
        assert_eq!(state.purge_terminal_schedule_candidates(60).unwrap(), 1);
        assert_eq!(
            state.pending_schedule_candidates(20).unwrap()[0]["candidate_id"],
            "pending"
        );
    }

    #[test]
    fn backend_cursor_baseline_commit_and_source_guard_are_atomic() {
        let (_directory, mut state) = store();
        let source_hash = "a".repeat(64);
        let other_hash = "b".repeat(64);
        assert_eq!(state.backend_cursor("room-a", &source_hash).unwrap(), None);
        assert_eq!(
            state
                .ensure_backend_cursor("room-a", &source_hash, 10)
                .unwrap(),
            (true, 10)
        );
        assert_eq!(
            state.backend_cursor("room-a", &source_hash).unwrap(),
            Some(10)
        );
        assert_eq!(
            state
                .backend_cursor("room-a", &other_hash)
                .unwrap_err()
                .code(),
            "backend_source_changed"
        );
        let candidates = vec![(
            "candidate-a".to_owned(),
            "f".repeat(64),
            json!({"context": [{"text": "9월 3일 회의"}]}),
        )];
        assert_eq!(
            state
                .commit_backend_batch("room-a", &source_hash, 10, 12, &candidates)
                .unwrap(),
            1
        );
        assert_eq!(
            state.backend_cursor("room-a", &source_hash).unwrap(),
            Some(12)
        );
        assert_eq!(
            state
                .commit_backend_batch("room-a", &source_hash, 10, 13, &candidates)
                .unwrap_err()
                .code(),
            "backend_cursor_race"
        );
        assert_eq!(state.pending_schedule_candidates(20).unwrap().len(), 1);
    }

    #[test]
    fn backend_cursor_identity_migration_preserves_position() {
        let (_directory, mut state) = store();
        let legacy_hash = "a".repeat(64);
        let current_hash = "b".repeat(64);
        state
            .ensure_backend_cursor("room-a", &legacy_hash, 42)
            .unwrap();
        assert!(
            state
                .migrate_backend_source_identity("room-a", &legacy_hash, &current_hash)
                .unwrap()
        );
        assert_eq!(
            state.backend_cursor("room-a", &current_hash).unwrap(),
            Some(42)
        );
    }
}
