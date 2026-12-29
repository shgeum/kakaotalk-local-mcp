//! RAM-only KakaoTalk database watcher.

use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::adapters::win32::{Timing, native_adapter};
use crate::attachments;
use crate::backend_v2::{BackendRecord, EphemeralV2Collector, OTHER_SENDER};
use crate::config::Settings;
use crate::errors::{Error, Result};
use crate::models::Message;
use crate::schedule_gate::detect_schedule_candidate;
use crate::state::StateStore;
use crate::watcher::Stop;

fn opaque_hash(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn iso_timestamp(timestamp: i64) -> String {
    DateTime::<Utc>::from_timestamp(timestamp, 0)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::AutoSi, false))
        .unwrap_or_else(|| Utc::now().to_rfc3339_opts(SecondsFormat::AutoSi, false))
}

fn candidate_context(records: &[BackendRecord], source_index: usize) -> Vec<Value> {
    let start = source_index.saturating_sub(3);
    records[start..=source_index]
        .iter()
        .map(|record| json!({"sender_role": record.sender, "text": record.text}))
        .collect()
}

/// The part of a batch to keep for the local reader: nothing unless the room was chosen,
/// and never the context rows from before the cursor.
fn handoff<'a>(
    handoff_room_ids: &[String],
    room_id: &str,
    records: &'a [BackendRecord],
    cursor: i64,
) -> &'a [BackendRecord] {
    if !handoff_room_ids.iter().any(|id| id == room_id) {
        return &[];
    }
    let first_new = records
        .iter()
        .position(|record| record.log_id > cursor)
        .unwrap_or(records.len());
    &records[first_new..]
}

struct BackendIngestionRunner<'a> {
    settings: &'a Settings,
    collector: &'a mut EphemeralV2Collector,
    state: &'a mut StateStore,
}

impl BackendIngestionRunner<'_> {
    fn observe_room(&mut self, room_id: &str) -> Result<Value> {
        let (source_hash, legacy_source_hash) = self.collector.source_identity(room_id)?;
        self.state
            .migrate_backend_source_identity(room_id, &legacy_source_hash, &source_hash)?;
        let cursor = self.state.backend_cursor(room_id, &source_hash)?;
        if cursor.is_none() {
            let (source_hash, maximum) = self.collector.baseline(room_id)?;
            let (baseline, _) = self
                .state
                .ensure_backend_cursor(room_id, &source_hash, maximum)?;
            return Ok(json!({
                "ok": true,
                "room_id": room_id,
                "baseline": baseline,
                "observed_new_count": 0,
                "schedule_candidate_count": 0,
            }));
        }
        let cursor = cursor.unwrap();
        let backend = self.settings.backend_collector.as_ref().ok_or_else(|| {
            Error::new(
                "backend_disabled",
                "The RAM-only backend collector is disabled",
            )
        })?;
        let (records, observed_through) =
            self.collector
                .read_since(room_id, cursor, backend.max_batch_rows)?;
        if observed_through == cursor {
            return Ok(json!({
                "ok": true,
                "room_id": room_id,
                "baseline": false,
                "observed_new_count": 0,
                "schedule_candidate_count": 0,
            }));
        }

        let room = self
            .settings
            .rooms
            .iter()
            .find(|room| room.room_id == room_id)
            .ok_or_else(|| {
                Error::new(
                    "backend_room_not_allowed",
                    "The backend room is not allowlisted",
                )
            })?;
        let mut candidates = Vec::new();
        let mut new_text_count = 0;
        let texts = records
            .iter()
            .filter(|record| record.is_text)
            .cloned()
            .collect::<Vec<_>>();
        for (index, record) in texts.iter().enumerate() {
            if record.log_id <= cursor {
                continue;
            }
            new_text_count += 1;
            if record.sender != OTHER_SENDER || !room.schedule_watch_enabled {
                continue;
            }
            let Some(signals) = detect_schedule_candidate(&Message::text(
                record.sender,
                iso_timestamp(record.sent_at),
                record.text.clone(),
            )) else {
                continue;
            };
            let source_fingerprint =
                opaque_hash(&format!("backend-source:{source_hash}:{}", record.log_id));
            let candidate_id = opaque_hash(&format!(
                "backend-schedule:{room_id}:{source_hash}:{}",
                record.log_id
            ));
            let priority = if room.category == "vip_professor" {
                "vip"
            } else {
                "normal"
            };
            let payload = json!({
                "source": "kakao_backend",
                "source_class": room.category,
                "priority": priority,
                "source_label": room.source_label,
                "source_people": room.source_people,
                "received_at": iso_timestamp(record.sent_at),
                "context": candidate_context(&texts, index),
                "signals": signals,
            });
            candidates.push((candidate_id, source_fingerprint, payload));
        }
        let mut records = records;
        if !backend
            .attachment_text_room_ids
            .iter()
            .any(|id| id == room_id)
        {
            for record in &mut records {
                record.attachment = None;
            }
        }
        let created = self.state.commit_backend_batch(
            room_id,
            &source_hash,
            cursor,
            observed_through,
            &candidates,
            handoff(&backend.handoff_room_ids, room_id, &records, cursor),
        )?;
        self.state.purge_terminal_schedule_candidates(
            self.settings.schedule_candidate_retention_minutes,
        )?;
        Ok(json!({
            "ok": true,
            "room_id": room_id,
            "baseline": false,
            "observed_new_count": new_text_count,
            "schedule_candidate_count": created,
        }))
    }
}

fn report_error(
    state: &StateStore,
    watched_room_count: usize,
    mapped_room_count: usize,
    error: &Error,
    report: &mut impl FnMut(&Value),
) -> Result<()> {
    state.update_backend_collector_status(
        "retrying",
        watched_room_count,
        mapped_room_count,
        Some(error.code()),
        0,
    )?;
    report(&json!({"ok": false, "status": "retrying", "error": error.code()}));
    Ok(())
}

fn purge_handoff(settings: &Settings, state: &StateStore) -> Result<()> {
    if let Some(backend) = &settings.backend_collector {
        state
            .purge_backend_messages(&backend.handoff_room_ids, backend.handoff_retention_minutes)?;
        state.purge_attachments(
            &backend.attachment_text_room_ids,
            backend.handoff_retention_minutes,
        )?;
    }
    Ok(())
}

fn run_cycle(
    settings: &Settings,
    collector: &mut EphemeralV2Collector,
    state: &mut StateStore,
    room_ids: &[String],
) -> Result<Vec<Value>> {
    purge_handoff(settings, state)?;
    let mut runner = BackendIngestionRunner {
        settings,
        collector,
        state,
    };
    room_ids
        .iter()
        .map(|room_id| runner.observe_room(room_id))
        .collect()
}

pub fn run(
    settings: Settings,
    once: bool,
    stop: &Stop,
    mut report: impl FnMut(&Value),
) -> Result<bool> {
    if settings.adapter != crate::config::AdapterKind::Win32 {
        return Err(Error::new(
            "windows_required",
            "The v2 backend collector requires the win32 adapter",
        ));
    }
    if settings.auto_reply_enabled {
        return Err(Error::new(
            "backend_requires_manual_send",
            "The backend collector requires auto-reply to remain disabled",
        ));
    }
    let backend = settings
        .backend_collector
        .as_ref()
        .filter(|backend| backend.enabled)
        .ok_or_else(|| {
            Error::new(
                "backend_disabled",
                "The RAM-only backend collector is disabled",
            )
        })?;
    if backend.room_ids.is_empty() {
        return Err(Error::new(
            "backend_rooms_empty",
            "No backend rooms were selected",
        ));
    }
    let watched_room_count = backend.room_ids.len();
    let retry_delay = Duration::from_secs_f64(backend.bootstrap_retry_seconds);
    let watch_delay = Duration::from_secs_f64(settings.watch_interval_seconds);
    let mut adapter = native_adapter(Timing::FAST)?;
    let mut collector = EphemeralV2Collector::new(settings.clone());
    let mut state = StateStore::open(&settings.state_path)?;
    let mut all_ok = true;
    let _reader = (!once && !backend.attachment_text_room_ids.is_empty())
        .then(|| attachments::Reader::start(settings.state_path.clone()));

    loop {
        if stop.requested() {
            break;
        }
        // Also while KakaoTalk is closed and no cycle can run.
        purge_handoff(&settings, &state)?;
        state.update_backend_collector_status("bootstrapping", watched_room_count, 0, None, 0)?;
        let bootstrap = match collector.bootstrap(&mut adapter) {
            Ok(result) => result,
            Err(error) => {
                all_ok = false;
                report_error(
                    &state,
                    watched_room_count,
                    collector.room_count(),
                    &error,
                    &mut report,
                )?;
                collector.close();
                if once {
                    return Ok(false);
                }
                if stop.wait(retry_delay) {
                    break;
                }
                continue;
            }
        };
        let first_results =
            match run_cycle(&settings, &mut collector, &mut state, &backend.room_ids) {
                Ok(results) => results,
                Err(error) => {
                    all_ok = false;
                    report_error(
                        &state,
                        watched_room_count,
                        collector.room_count(),
                        &error,
                        &mut report,
                    )?;
                    collector.close();
                    if once {
                        return Ok(false);
                    }
                    if stop.wait(retry_delay) {
                        break;
                    }
                    continue;
                }
            };
        let baseline_room_count = first_results
            .iter()
            .filter(|result| result["baseline"] == true)
            .count();
        let candidate_count = first_results
            .iter()
            .map(|result| {
                result["schedule_candidate_count"]
                    .as_u64()
                    .unwrap_or_default() as usize
            })
            .sum::<usize>();
        state.update_backend_collector_status(
            "running",
            watched_room_count,
            collector.room_count(),
            None,
            candidate_count,
        )?;
        report(&json!({
            "ok": true,
            "mode": "ram_only_v2",
            "bootstrap": bootstrap,
            "baseline_room_count": baseline_room_count,
            "watched_room_count": watched_room_count,
            "schedule_candidate_count": candidate_count,
            "send_enabled": false,
            "auto_reply_enabled": settings.auto_reply_enabled,
            "attachment_text_room_count": backend.attachment_text_room_ids.len(),
            "photo_text_available": crate::extract::photo_text_available(),
        }));
        if once {
            attachments::read_due(&mut state, stop)?;
            return Ok(true);
        }

        let mut heartbeat_at = Instant::now();
        let mut first_cycle = true;
        let mut retry = false;
        while !stop.requested() {
            let changed = if first_cycle {
                first_cycle = false;
                backend.room_ids.clone()
            } else {
                match collector.changed_room_ids() {
                    Ok(changed) => changed,
                    Err(error) => {
                        all_ok = false;
                        report_error(
                            &state,
                            watched_room_count,
                            collector.room_count(),
                            &error,
                            &mut report,
                        )?;
                        retry = true;
                        break;
                    }
                }
            };
            let cycle_results = match run_cycle(&settings, &mut collector, &mut state, &changed) {
                Ok(results) => results,
                Err(error) => {
                    all_ok = false;
                    report_error(
                        &state,
                        watched_room_count,
                        collector.room_count(),
                        &error,
                        &mut report,
                    )?;
                    retry = true;
                    break;
                }
            };
            let cycle_candidate_count = cycle_results
                .iter()
                .map(|result| {
                    result["schedule_candidate_count"]
                        .as_u64()
                        .unwrap_or_default() as usize
                })
                .sum::<usize>();
            if cycle_candidate_count > 0 || heartbeat_at.elapsed() >= Duration::from_secs(60) {
                state.update_backend_collector_status(
                    "running",
                    watched_room_count,
                    collector.room_count(),
                    None,
                    cycle_candidate_count,
                )?;
                heartbeat_at = Instant::now();
            }
            if cycle_candidate_count > 0 {
                report(&json!({
                    "ok": true,
                    "status": "candidate_created",
                    "observed_room_count": cycle_results.len(),
                    "schedule_candidate_count": cycle_candidate_count,
                }));
            }
            if stop.wait(watch_delay) {
                break;
            }
        }
        if stop.requested() {
            state.update_backend_collector_status(
                "stopped",
                watched_room_count,
                collector.room_count(),
                None,
                0,
            )?;
            return Ok(all_ok);
        }
        if retry {
            collector.close();
            if stop.wait(retry_delay) {
                break;
            }
        }
    }
    state.update_backend_collector_status(
        "stopped",
        watched_room_count,
        collector.room_count(),
        None,
        0,
    )?;
    Ok(all_ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RoomConfig;

    #[test]
    fn only_new_messages_of_chosen_rooms_are_handed_off() {
        let records = (8..12)
            .map(|log_id| BackendRecord {
                log_id,
                sender: "self",
                sent_at: 1_700_000_000,
                text: format!("메시지 {log_id}"),
                is_text: true,
                is_cut: false,
                long_text_ref: None,
                attachment: None,
            })
            .collect::<Vec<_>>();
        let ids = |records: &[BackendRecord]| {
            records
                .iter()
                .map(|record| record.log_id)
                .collect::<Vec<_>>()
        };
        let chosen = ["room-a".to_owned()];
        // 8 and 9 are context from before the cursor.
        assert_eq!(ids(handoff(&chosen, "room-a", &records, 9)), [10, 11]);
        assert!(handoff(&chosen, "room-b", &records, 9).is_empty());
        assert!(handoff(&[], "room-a", &records, 9).is_empty());
        assert!(handoff(&chosen, "room-a", &records, 11).is_empty());
    }

    #[test]
    fn timestamp_and_context_are_bounded_and_stable() {
        let records = (0..6)
            .map(|index| BackendRecord {
                log_id: index,
                sender: if index % 2 == 0 { "other" } else { "self" },
                sent_at: 1_700_000_000 + index,
                text: format!("메시지 {index}"),
                is_text: true,
                is_cut: false,
                long_text_ref: None,
                attachment: None,
            })
            .collect::<Vec<_>>();
        let context = candidate_context(&records, 5);
        assert_eq!(context.len(), 4);
        assert_eq!(context[0]["text"], "메시지 2");
        assert!(iso_timestamp(records[0].sent_at).ends_with("+00:00"));
    }

    #[test]
    fn candidate_payload_keeps_existing_room_metadata_contract() {
        let room = RoomConfig {
            room_id: "self-test".to_owned(),
            title: "테스트방".to_owned(),
            my_name: String::new(),
            enabled: true,
            self_chat: false,
            schedule_watch_enabled: true,
            category: "vip_professor".to_owned(),
            tracking_policy: "schedule".to_owned(),
            source_label: "담당 교수 방".to_owned(),
            source_people: vec!["교수 A".to_owned()],
        };
        let message = Message::text(OTHER_SENDER, "", "9월 3일 오후 2시 조교 회의가 있습니다.");
        let signals = detect_schedule_candidate(&message).unwrap();
        let payload = json!({
            "source": "kakao_backend",
            "source_class": room.category,
            "priority": "vip",
            "source_label": room.source_label,
            "source_people": room.source_people,
            "signals": signals,
        });
        assert_eq!(payload["source"], "kakao_backend");
        assert_eq!(payload["priority"], "vip");
        assert!(payload["signals"]["date_expressions"].as_array().is_some());
    }
}
