use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::VERSION;
use crate::adapters::{KakaoAdapter, mock::MockKakaoAdapter, unavailable::UnavailableAdapter};
use crate::config::{AdapterKind, RoomConfig, Settings};
use crate::errors::{Error, Result};
use crate::fingerprint::{message_digest, snapshot_fingerprint, text_hash};
use crate::models::{ChatSnapshot, Message};
use crate::operations::{OperationStore, opaque_hash};
use crate::parser::parse_chat_text;
use crate::schedule_gate::detect_schedule_candidate;
use crate::state::StateStore;
use crate::text::strip;

const SNAPSHOT_ATTEMPTS: usize = 5;
const VIP_CATEGORY: &str = "vip_professor";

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

fn stale_draft(message: &str, current_fingerprint: String) -> Error {
    Error::new("stale_draft", message).with_detail("current_fingerprint", current_fingerprint)
}

/// Methods take `&mut self`: one caller at a time may drive the KakaoTalk UI.
pub struct KakaoService {
    settings: Settings,
    adapter: Box<dyn KakaoAdapter>,
    state: StateStore,
    operations: OperationStore,
}

impl KakaoService {
    pub fn new(settings: Settings, adapter: Box<dyn KakaoAdapter>) -> Result<Self> {
        Ok(Self {
            state: StateStore::open(&settings.state_path)?,
            operations: OperationStore::new(settings.operation_ttl_seconds as f64),
            settings,
            adapter,
        })
    }

    pub fn from_settings(settings: Settings) -> Result<Self> {
        let adapter: Box<dyn KakaoAdapter> = match settings.adapter {
            AdapterKind::Mock => Box::new(MockKakaoAdapter::new(settings.mock_transcripts.clone())),
            AdapterKind::Win32 => Box::new(UnavailableAdapter),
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
    /// baseline, generate an event, or authorize a reply.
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
            "send_enabled": self.settings.send_enabled,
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
        Ok(json!({"ok": true, "rooms": rooms, "send_enabled": self.settings.send_enabled}))
    }

    pub fn read_room(&mut self, room_id: &str, max_messages: i64) -> Result<Value> {
        let room = self.room(room_id)?;
        let (snapshot, fingerprint) = self.snapshot(&room)?;
        let limit = max_messages.clamp(1, 50) as usize;
        let start = snapshot.messages.len().saturating_sub(limit);
        Ok(json!({
            "ok": true,
            "room_id": room_id,
            "fingerprint": fingerprint,
            "member_count": snapshot.member_count,
            "messages": &snapshot.messages[start..],
        }))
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
            let candidate_id = opaque_hash(&format!(
                "schedule:{}:{fingerprint}:{}",
                room.room_id,
                message_digest(message)
            ));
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

    pub fn prepare_reply(
        &mut self,
        room_id: &str,
        expected_fingerprint: &str,
        text: &str,
        idempotency_key: &str,
    ) -> Result<Value> {
        let room = self.room(room_id)?;
        let text = strip(text);
        if text.is_empty() {
            return Err(Error::new("empty_message", "Reply text cannot be empty"));
        }
        let max_chars = self.settings.max_message_chars;
        if text.chars().count() as i64 > max_chars {
            return Err(Error::new(
                "message_too_long",
                "Reply exceeds the configured character limit",
            )
            .with_detail("max_chars", max_chars));
        }
        if expected_fingerprint.len() != 64
            || !expected_fingerprint
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(Error::new(
                "invalid_fingerprint",
                "Expected fingerprint must be a SHA-256 hex string",
            ));
        }

        let (_, current_fingerprint) = self.snapshot(&room)?;
        if current_fingerprint != expected_fingerprint {
            return Err(stale_draft(
                "Room transcript changed before reply preparation",
                current_fingerprint,
            ));
        }

        let idempotency_key = match strip(idempotency_key) {
            "" => format!("{room_id}:{expected_fingerprint}:{}", text_hash(text)),
            key => key.to_owned(),
        };
        if idempotency_key.chars().count() > 256 {
            return Err(Error::new(
                "invalid_idempotency_key",
                "Idempotency key is too long",
            ));
        }
        if let Some(previous) = self
            .state
            .committed_for_idempotency(&opaque_hash(&idempotency_key))?
        {
            return Err(Error::new(
                "already_committed",
                "This idempotency key was already committed; no new operation was created",
            )
            .with_detail("status", previous.status));
        }

        let operation =
            self.operations
                .prepare(room_id, expected_fingerprint, text, &idempotency_key)?;
        let mut fields =
            Map::from_iter([("send_enabled".to_owned(), json!(self.settings.send_enabled))]);
        fields.extend(operation.public());
        Ok(ok(fields))
    }

    pub fn commit_reply(&mut self, operation_id: &str, confirmation_code: &str) -> Result<Value> {
        if !self.settings.send_enabled {
            return Err(Error::new(
                "sending_disabled",
                "Sending is disabled in local configuration; no KakaoTalk input occurred",
            ));
        }

        let operation = self
            .operations
            .require_for_commit(operation_id, confirmation_code)?;
        let operation_hash = opaque_hash(&operation.operation_id);
        if let Some(previous) = self.state.committed_operation(&operation_hash)? {
            return Ok(json!({
                "ok": true,
                "status": previous.status,
                "verified": previous.verified,
                "already_committed": true,
                "retry_allowed": false,
            }));
        }

        let room = self.room(&operation.room_id)?;
        let (_, current_fingerprint) = self.snapshot(&room)?;
        if current_fingerprint != operation.expected_fingerprint {
            self.operations.mark(operation_id, "stale");
            return Err(stale_draft(
                "Room transcript changed after preparation; no message was sent",
                current_fingerprint,
            ));
        }

        // Terminal before any input happens, so that not even a panic inside the
        // adapter leaves an operation that could be sent a second time.
        self.operations.mark(operation_id, "send_unknown");
        if let Err(error) = self.adapter.send_text(&room.title, &operation.text) {
            self.state.record_commit(
                &operation_hash,
                &operation.idempotency_hash,
                &operation.room_id,
                &operation.text_hash,
                "send_unknown",
                false,
            )?;
            return Err(match error {
                Error::Bridge(_) => error,
                Error::Internal(_) => Error::new(
                    "send_unknown",
                    "KakaoTalk delivery outcome is unknown; do not retry this operation",
                ),
            });
        }
        self.operations.mark(operation_id, "sent_pending_readback");
        std::thread::sleep(Duration::from_secs_f64(
            self.settings.readback_delay_seconds,
        ));

        let verified = self
            .snapshot(&room)
            .is_ok_and(|(readback, readback_fingerprint)| {
                readback_fingerprint != current_fingerprint
                    && readback.messages.last().is_some_and(|latest| {
                        text_hash(&latest.text) == operation.text_hash
                            && (room.my_name.is_empty() || latest.sender == room.my_name)
                    })
            });
        let status = if verified {
            "sent_verified"
        } else {
            "sent_unverified"
        };
        self.operations.mark(operation_id, status);
        self.state.record_commit(
            &operation_hash,
            &operation.idempotency_hash,
            &operation.room_id,
            &operation.text_hash,
            status,
            verified,
        )?;
        Ok(json!({
            "ok": true,
            "status": status,
            "verified": verified,
            "already_committed": false,
            "retry_allowed": false,
        }))
    }

    pub fn operation_status(&mut self, operation_id: &str) -> Result<Value> {
        Ok(ok(self.operations.status(operation_id)?))
    }
}
