use std::collections::BTreeMap;

use chrono::{DateTime, Local, NaiveDate, TimeZone, Utc};
use serde_json::{Map, Value, json};

use crate::VERSION;
use crate::adapters::KakaoAdapter;
use crate::adapters::mock::MockKakaoAdapter;
use crate::adapters::win32::{Timing, native_adapter};
use crate::attachments;
use crate::backend_v2::EphemeralV2Collector;
use crate::config::{AdapterKind, RoomConfig, Settings};
use crate::errors::{Error, Result};
use crate::fingerprint::{message_digest, sha256_hex, snapshot_fingerprint};
use crate::history_cache::HistoryCache;
use crate::models::{ChatSnapshot, Message};
use crate::parser::parse_chat_text;
use crate::schedule_gate::detect_schedule_candidate;
use crate::state::StateStore;

const SNAPSHOT_ATTEMPTS: usize = 5;
const VIP_CATEGORY: &str = "vip_professor";

fn parse_date_bound(value: Option<&str>, field: &str) -> Result<Option<NaiveDate>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| {
        Error::new(
            "invalid_date_range",
            format!("{field} must be a valid date in YYYY-MM-DD format"),
        )
    })?;
    if date.format("%Y-%m-%d").to_string() != value {
        return Err(Error::new(
            "invalid_date_range",
            format!("{field} must be a valid date in YYYY-MM-DD format"),
        ));
    }
    Ok(Some(date))
}

fn local_midnight_epoch(date: NaiveDate) -> Result<i64> {
    let midnight = date
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| Error::new("invalid_date_range", "The date boundary is out of range"))?;
    Local
        .from_local_datetime(&midnight)
        .single()
        .or_else(|| Local.from_local_datetime(&midnight).earliest())
        .or_else(|| Local.from_local_datetime(&midnight).latest())
        .map(|datetime| datetime.timestamp())
        .ok_or_else(|| Error::new("invalid_date_range", "The date boundary is out of range"))
}

fn ok(fields: Map<String, Value>) -> Value {
    let mut result = Map::from_iter([("ok".to_owned(), json!(true))]);
    result.extend(fields);
    Value::Object(result)
}

fn count_by<'a>(values: impl Iterator<Item = &'a str>) -> BTreeMap<&'a str, usize> {
    let mut counts = BTreeMap::new();
    for value in values {
        *counts.entry(value).or_default() += 1;
    }
    counts
}

fn long_message_result(
    room_id: &str,
    log_id: i64,
    record: &crate::backend_v2::BackendRecord,
    text: String,
) -> Value {
    let timestamp =
        DateTime::<Utc>::from_timestamp(record.sent_at, 0).map(|value| value.with_timezone(&Local));
    json!({
        "ok": true,
        "room_id": room_id,
        "log_id": log_id,
        "sender_role": record.sender,
        "date": timestamp.map(|value| value.format("%Y-%m-%d").to_string()),
        "time": timestamp.map(|value| value.format("%H:%M:%S").to_string()),
        "text": text,
        "cached": true,
    })
}

/// Methods take `&mut self`: one caller at a time may drive the KakaoTalk UI.
pub struct KakaoService {
    settings: Settings,
    adapter: Box<dyn KakaoAdapter>,
    state: StateStore,
    history_cache: Option<HistoryCache>,
    backend_reader: Option<EphemeralV2Collector>,
}

impl KakaoService {
    pub fn new(settings: Settings, adapter: Box<dyn KakaoAdapter>) -> Result<Self> {
        let history_cache = if settings.backend_enabled() {
            Some(HistoryCache::open(
                &settings.state_path.with_file_name("chat-history.sqlite3"),
            )?)
        } else {
            None
        };
        Ok(Self {
            state: StateStore::open(&settings.state_path)?,
            settings,
            adapter,
            history_cache,
            backend_reader: None,
        })
    }

    pub fn from_settings(settings: Settings) -> Result<Self> {
        let adapter: Box<dyn KakaoAdapter> = match settings.adapter {
            AdapterKind::Mock => Box::new(MockKakaoAdapter::new(settings.mock_transcripts.clone())),
            AdapterKind::Win32 => Box::new(native_adapter(Timing::FAST)?),
        };
        Self::new(settings, adapter)
    }

    fn room(&self, room_id: &str) -> Result<RoomConfig> {
        self.settings
            .enabled_rooms()
            .find(|room| room.room_id == room_id)
            .cloned()
            .ok_or_else(|| {
                Error::new(
                    "room_not_allowed",
                    "Room id is not present and enabled in the local allowlist",
                )
            })
    }

    fn schedule_room(&self, room_id: &str) -> Result<RoomConfig> {
        let room = self.room(room_id)?;
        if !room.schedule_watch_enabled {
            return Err(Error::new(
                "schedule_watch_disabled",
                "Schedule candidate room is no longer enabled for scheduling",
            ));
        }
        Ok(room)
    }

    /// Return a transcript only after two consecutive parsed tails agree.
    ///
    /// KakaoTalk virtualizes long transcripts, so the first Ctrl+A/C result can
    /// be a stale partial window. A non-convergent view must not move a room
    /// baseline or generate an event.
    fn snapshot(&mut self, room: &RoomConfig) -> Result<(ChatSnapshot, String)> {
        self.adapter.begin_room_session(&room.title)?;
        let result = self.stable_snapshot(room);
        let closed = self.adapter.end_room_session(&room.title);
        let snapshot = result?;
        closed?;
        Ok(snapshot)
    }

    fn stable_snapshot(&mut self, room: &RoomConfig) -> Result<(ChatSnapshot, String)> {
        let fallback_sender = room.self_chat.then_some(room.my_name.as_str());
        let mut previous_fingerprint = None;
        let mut last_message_count = 0;
        for _ in 0..SNAPSHOT_ATTEMPTS {
            let raw = self.adapter.read_raw(&room.title)?;
            let snapshot = parse_chat_text(&raw, fallback_sender);
            let fingerprint = snapshot_fingerprint(&room.room_id, &snapshot.messages);
            if previous_fingerprint.as_ref() == Some(&fingerprint) {
                return Ok((snapshot, fingerprint));
            }
            last_message_count = snapshot.messages.len();
            previous_fingerprint = Some(fingerprint);
        }
        Err(Error::new(
            "snapshot_unstable",
            "KakaoTalk transcript did not stabilize after bounded consecutive reads",
        )
        .with_detail("attempts", SNAPSHOT_ATTEMPTS)
        .with_detail("last_message_count", last_message_count))
    }

    pub fn health(&mut self) -> Result<Value> {
        let adapter_health = self.adapter.health()?;
        let backend_status = self.state.backend_collector_status()?;
        let rooms: Vec<&RoomConfig> = self.settings.enabled_rooms().collect();
        let mut aliases = BTreeMap::<_, usize>::new();
        for room in rooms.iter().filter(|room| !room.source_label.is_empty()) {
            *aliases
                .entry((&room.category, &room.source_label, &room.source_people))
                .or_default() += 1;
        }
        let aliases: Vec<Value> = aliases
            .into_iter()
            .map(|((category, label, people), count)| {
                json!({
                    "source_class": category,
                    "source_label": label,
                    "source_people": people,
                    "room_count": count,
                })
            })
            .collect();
        let mut result = json!({
            "ok": true,
            "service": "hermes-kakao-mcp",
            "version": VERSION,
            "send_enabled": false,
            "auto_reply_enabled": self.settings.auto_reply_enabled,
            "schedule_automation_enabled": self.settings.schedule_automation_enabled,
            "allowed_room_count": rooms.len(),
            "room_category_counts": count_by(rooms.iter().map(|room| room.category.as_str())),
            "tracking_policy_counts":
                count_by(rooms.iter().map(|room| room.tracking_policy.as_str())),
            "approved_source_aliases": aliases,
            "backend_collector_enabled": self.settings.backend_enabled(),
            "backend_collector": backend_status,
        });
        if let Value::Object(fields) = &mut result {
            fields.extend(adapter_health);
        }
        Ok(result)
    }

    pub fn allowed_rooms(&self) -> Result<Value> {
        let backend = self
            .settings
            .backend_collector
            .as_ref()
            .filter(|backend| backend.enabled);
        let rooms: Vec<Value> = self
            .settings
            .enabled_rooms()
            .map(|room| {
                json!({
                    "room_id": room.room_id,
                    "enabled": room.enabled,
                    "watch_ready": !room.my_name.is_empty(),
                    "category": room.category,
                    "tracking_policy": room.tracking_policy,
                    "schedule_watch_enabled": room.schedule_watch_enabled,
                    "backend_watch_enabled":
                        backend.is_some_and(|backend| backend.room_ids.contains(&room.room_id)),
                })
            })
            .collect();
        Ok(json!({"ok": true, "rooms": rooms, "send_enabled": false}))
    }

    pub fn read_room(
        &mut self,
        room_id: &str,
        max_messages: Option<i64>,
        start_date: Option<&str>,
        end_date: Option<&str>,
    ) -> Result<Value> {
        let room = self.room(room_id)?;
        let start = parse_date_bound(start_date, "start_date")?;
        let end = parse_date_bound(end_date, "end_date")?;
        if start.zip(end).is_some_and(|(start, end)| start > end) {
            return Err(Error::new(
                "invalid_date_range",
                "start_date must be on or before end_date",
            ));
        }
        if self.is_backend_room(room_id) {
            return self.read_database_room(&room, max_messages, start, end, start_date, end_date);
        }
        let (snapshot, fingerprint) = self.snapshot(&room)?;
        let mut messages: Vec<&Message> = snapshot
            .messages
            .iter()
            .filter(|message| {
                if start.is_none() && end.is_none() {
                    return true;
                }
                let Some(date) = message
                    .date
                    .as_deref()
                    .and_then(|value| NaiveDate::parse_from_str(value, "%Y-%m-%d").ok())
                else {
                    return false;
                };
                start.is_none_or(|bound| date >= bound) && end.is_none_or(|bound| date <= bound)
            })
            .collect();
        let limit = max_messages.unwrap_or(100).max(1);
        let first = messages
            .len()
            .saturating_sub(usize::try_from(limit).unwrap_or(usize::MAX));
        messages = messages.split_off(first);
        Ok(json!({
            "ok": true,
            "room_id": room_id,
            "fingerprint": fingerprint,
            "member_count": snapshot.member_count,
            "date_range": {"start_date": start_date, "end_date": end_date},
            "messages": messages,
        }))
    }

    fn is_backend_room(&self, room_id: &str) -> bool {
        self.settings
            .backend_collector
            .as_ref()
            .filter(|backend| backend.enabled)
            .is_some_and(|backend| backend.room_ids.iter().any(|id| id == room_id))
    }

    fn ensure_backend_history_cache(&mut self) -> Result<()> {
        let selected_room_ids = self
            .settings
            .backend_collector
            .as_ref()
            .filter(|backend| backend.enabled)
            .map(|backend| backend.room_ids.clone())
            .ok_or_else(|| {
                Error::new(
                    "backend_disabled",
                    "The local database history reader is not enabled",
                )
            })?;
        if self.backend_reader.is_none() {
            let mut reader = EphemeralV2Collector::new(self.settings.clone());
            reader.bootstrap(self.adapter.as_mut())?;
            self.backend_reader = Some(reader);
        }
        let reader = self.backend_reader.as_ref().ok_or_else(|| {
            Error::new(
                "backend_not_ready",
                "The local database reader is not ready",
            )
        })?;
        let cache = self.history_cache.as_mut().ok_or_else(|| {
            Error::new(
                "history_cache_unavailable",
                "The local history cache is not ready",
            )
        })?;
        for room_id in selected_room_ids {
            let (source_hash, _) = reader.source_identity(&room_id)?;
            let progress = cache.ensure_room(&room_id, &source_hash)?;
            let scan = reader.scan_to_current(
                &room_id,
                progress.last_log_id,
                1_000,
                |records, through| cache.store_page(&room_id, &source_hash, records, through),
            );
            if let Err(error) = scan {
                if error.code() != "backend_cursor_ahead" {
                    return Err(error);
                }
                cache.reset_room(&room_id, &source_hash)?;
                reader.scan_to_current(&room_id, 0, 1_000, |records, through| {
                    cache.store_page(&room_id, &source_hash, records, through)
                })?;
            }
            cache.mark_initial_scan_complete(&room_id, &source_hash)?;
        }
        Ok(())
    }

    fn read_database_room(
        &mut self,
        room: &RoomConfig,
        max_messages: Option<i64>,
        start: Option<NaiveDate>,
        end: Option<NaiveDate>,
        start_date: Option<&str>,
        end_date: Option<&str>,
    ) -> Result<Value> {
        self.ensure_backend_history_cache()?;
        let reader = self.backend_reader.as_ref().ok_or_else(|| {
            Error::new(
                "backend_not_ready",
                "The local database reader is not ready",
            )
        })?;
        let (source_hash, _) = reader.source_identity(&room.room_id)?;
        let start_at = start.map(local_midnight_epoch).transpose()?;
        let end_before = end
            .and_then(|date| date.succ_opt())
            .map(local_midnight_epoch)
            .transpose()?;
        let cache = self.history_cache.as_ref().ok_or_else(|| {
            Error::new(
                "history_cache_unavailable",
                "The local history cache is not ready",
            )
        })?;
        let records = cache.history(
            &room.room_id,
            &source_hash,
            start_at,
            end_before,
            max_messages.unwrap_or(100).max(1),
        )?;
        let messages: Vec<Message> = records
            .iter()
            .map(|record| {
                let timestamp = DateTime::<Utc>::from_timestamp(record.sent_at, 0)
                    .map(|value| value.with_timezone(&Local));
                Message {
                    date: timestamp.map(|value| value.format("%Y-%m-%d").to_string()),
                    sender: if record.sender == crate::backend_v2::SELF_SENDER {
                        if room.my_name.is_empty() {
                            "self".to_owned()
                        } else {
                            room.my_name.clone()
                        }
                    } else {
                        "other".to_owned()
                    },
                    time: timestamp
                        .map(|value| value.format("%H:%M:%S").to_string())
                        .unwrap_or_default(),
                    text: record.text.clone(),
                    kind: if record.is_text { "text" } else { "attachment" },
                }
            })
            .collect();
        let fingerprint = snapshot_fingerprint(&room.room_id, &messages);
        let result_messages = records
            .iter()
            .zip(&messages)
            .map(|(record, message)| {
                json!({
                    "log_id": record.log_id,
                    "date": message.date,
                    "sender": message.sender,
                    "sender_role": record.sender,
                    "time": message.time,
                    "text": message.text,
                    "kind": message.kind,
                    "is_truncated": record.is_cut,
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "ok": true,
            "room_id": room.room_id,
            "read_source": "local_database_cache",
            "fingerprint": fingerprint,
            "member_count": null,
            "date_range": {"start_date": start_date, "end_date": end_date},
            "messages": result_messages,
        }))
    }

    pub fn read_long_message(&mut self, room_id: &str, log_id: i64) -> Result<Value> {
        self.room(room_id)?;
        if !self.is_backend_room(room_id) {
            return Err(Error::new(
                "backend_room_not_enabled",
                "Long-message detail requires a room enabled for local database reading",
            ));
        }
        self.ensure_backend_history_cache()?;
        let source_hash = self
            .backend_reader
            .as_ref()
            .ok_or_else(|| {
                Error::new(
                    "backend_not_ready",
                    "The local database reader is not ready",
                )
            })?
            .source_identity(room_id)?
            .0;
        let cache = self.history_cache.as_ref().ok_or_else(|| {
            Error::new(
                "history_cache_unavailable",
                "The local history cache is not ready",
            )
        })?;
        let record = cache
            .message(room_id, &source_hash, log_id)?
            .ok_or_else(|| Error::new("message_not_found", "No cached message has that log_id"))?;
        if let Some(text) = cache.full_text(room_id, &source_hash, log_id)? {
            return Ok(long_message_result(room_id, log_id, &record, text));
        }
        if !record.is_cut {
            return Err(Error::new(
                "message_not_truncated",
                "The requested message is not marked as a long message",
            ));
        }
        let reference = record.long_text_ref.as_deref().ok_or_else(|| {
            Error::new(
                "long_message_reference_missing",
                "The local database does not contain a long-message reference",
            )
        })?;
        let text = attachments::read_long_text(reference)?;
        self.history_cache
            .as_mut()
            .ok_or_else(|| {
                Error::new(
                    "history_cache_unavailable",
                    "The local history cache is not ready",
                )
            })?
            .store_long_text(room_id, &source_hash, log_id, &text)?;
        Ok(long_message_result(room_id, log_id, &record, text))
    }

    /// The source message and up to three before it, with senders reduced to roles.
    fn schedule_context(room: &RoomConfig, messages: &[Message], source: &Message) -> Vec<Value> {
        let source_index = messages
            .iter()
            .rposition(|message| message == source)
            .unwrap_or(messages.len().saturating_sub(1));
        messages
            .iter()
            .take(source_index + 1)
            .skip(source_index.saturating_sub(3))
            .map(|message| {
                let from_self = !room.my_name.is_empty() && message.sender == room.my_name;
                json!({
                    "sender_role": if from_self { "self" } else { "other" },
                    "text": message.text,
                })
            })
            .collect()
    }

    fn enqueue_schedule_candidates(
        &self,
        room: &RoomConfig,
        snapshot: &ChatSnapshot,
        fingerprint: &str,
        messages: &[Message],
    ) -> Result<usize> {
        if !room.schedule_watch_enabled {
            return Ok(0);
        }
        let mut created = 0;
        for message in messages {
            let Some(signals) = detect_schedule_candidate(message) else {
                continue;
            };
            let candidate_id = sha256_hex(
                format!(
                    "schedule:{}:{fingerprint}:{}",
                    room.room_id,
                    message_digest(message)
                )
                .as_bytes(),
            );
            let payload = json!({
                "source": "kakao",
                "source_class": room.category,
                "priority": if room.category == VIP_CATEGORY { "vip" } else { "normal" },
                "source_label": room.source_label,
                "source_people": room.source_people,
                "received_at":
                    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string(),
                "context": Self::schedule_context(room, &snapshot.messages, message),
                "signals": signals,
            });
            if self.state.append_schedule_candidate(
                &candidate_id,
                &room.room_id,
                fingerprint,
                &payload,
            )? {
                created += 1;
            }
        }
        Ok(created)
    }

    pub fn observe_room(&mut self, room_id: &str) -> Result<Value> {
        let room = self.room(room_id)?;
        if room.my_name.is_empty() {
            return Err(Error::new(
                "my_name_required",
                "my_name is required for watcher self-message filtering",
            ));
        }
        let (snapshot, _) = self.snapshot(&room)?;
        let observation = self.state.update_snapshot(room_id, &snapshot.messages)?;
        let eligible: Vec<Message> = observation
            .new_messages
            .into_iter()
            .filter(|message| message.kind == "text" && message.sender != room.my_name)
            .collect();
        let event_id = if eligible.is_empty() {
            None
        } else {
            Some(self.state.append_event(
                room_id,
                &observation.fingerprint,
                &eligible,
                observation.uncertain_overlap,
            )?)
        };
        let schedule_candidate_count = self.enqueue_schedule_candidates(
            &room,
            &snapshot,
            &observation.fingerprint,
            &eligible,
        )?;
        self.state
            .purge_events(self.settings.event_retention_minutes)?;
        self.state.purge_terminal_schedule_candidates(
            self.settings.schedule_candidate_retention_minutes,
        )?;
        Ok(json!({
            "ok": true,
            "room_id": room_id,
            "baseline": observation.baseline,
            "fingerprint": observation.fingerprint,
            "eligible_new_count": eligible.len(),
            "event_id": event_id,
            "uncertain_overlap": observation.uncertain_overlap,
            "schedule_candidate_count": schedule_candidate_count,
        }))
    }

    pub fn poll_events(&self, room_id: Option<&str>, limit: i64) -> Result<Value> {
        if let Some(room_id) = room_id {
            self.room(room_id)?;
        }
        let mut events = self.state.poll_events(room_id, limit)?;
        events.retain(|event| {
            self.settings
                .enabled_rooms()
                .any(|room| event["room_id"] == room.room_id)
        });
        Ok(json!({"ok": true, "event_count": events.len(), "events": events}))
    }

    /// Events that no webhook or poll has delivered yet.
    pub fn pending_events(&self) -> Result<Vec<Map<String, Value>>> {
        self.state.pending_events(None, 20)
    }

    pub fn mark_event_delivered(&self, event_id: i64) -> Result<bool> {
        self.state.mark_event_delivered(event_id)
    }

    pub fn poll_schedule_candidates(&self, limit: i64) -> Result<Value> {
        let mut candidates = self.state.pending_schedule_candidates(limit)?;
        candidates.retain(|candidate| {
            self.settings
                .enabled_rooms()
                .any(|room| room.schedule_watch_enabled && candidate["room_id"] == room.room_id)
        });
        Ok(json!({"ok": true, "candidate_count": candidates.len(), "candidates": candidates}))
    }

    /// Return an allowlisted pending count without exposing candidate content.
    pub fn schedule_candidate_count(&self) -> Result<Value> {
        let watched = || {
            self.settings
                .enabled_rooms()
                .filter(|room| room.schedule_watch_enabled)
        };
        let vip = watched().filter(|room| room.category == VIP_CATEGORY);
        Ok(json!({
            "ok": true,
            "pending_analysis_count": self.state.pending_schedule_candidate_count(
                watched().map(|room| room.room_id.as_str()))?,
            "vip_pending_analysis_count": self.state.pending_schedule_candidate_count(
                vip.map(|room| room.room_id.as_str()))?,
            "schedule_automation_enabled": self.settings.schedule_automation_enabled,
            "auto_reply_enabled": self.settings.auto_reply_enabled,
        }))
    }

    pub fn backend_status(&self) -> Result<Value> {
        Ok(json!({"ok": true, "backend_collector": self.state.backend_collector_status()?}))
    }

    /// Read one allowlisted candidate, including a user-choice hold.
    ///
    /// This is deliberately id-addressed rather than a broad status search so
    /// the scheduling owner can resume one Telegram question without gaining
    /// general room/transcript access.
    pub fn get_schedule_candidate(&self, candidate_id: &str) -> Result<Value> {
        let candidate = self.state.get_schedule_candidate(candidate_id)?;
        self.schedule_room(candidate["room_id"].as_str().unwrap_or_default())?;
        Ok(ok(candidate))
    }

    pub fn update_schedule_candidate(
        &mut self,
        candidate_id: &str,
        status: &str,
        calendar_event_id: &str,
    ) -> Result<Value> {
        self.get_schedule_candidate(candidate_id)?;
        Ok(ok(self.state.update_schedule_candidate(
            candidate_id,
            status,
            calendar_event_id,
        )?))
    }
}
