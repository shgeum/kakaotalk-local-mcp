//! No-AI KakaoTalk change watcher.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::Settings;
use crate::errors::{Error, Result};
use crate::service::KakaoService;
use crate::webhook::deliver_event;

/// A stop request stays set, including when it arrives just before the wait.
#[derive(Default)]
pub struct Stop {
    requested: Mutex<bool>,
    wake: Condvar,
}

impl Stop {
    pub fn request(&self) {
        *self.requested.lock().unwrap() = true;
        self.wake.notify_all();
    }

    pub fn requested(&self) -> bool {
        *self.requested.lock().unwrap()
    }

    pub(crate) fn wait(&self, interval: Duration) -> bool {
        let (requested, _) = self
            .wake
            .wait_timeout_while(self.requested.lock().unwrap(), interval, |stop| !*stop)
            .unwrap();
        *requested
    }
}

/// Stop at the first failure; undelivered events stay queued for the next cycle.
fn deliver_pending(
    service: &KakaoService,
    settings: &Settings,
    stop: &Stop,
) -> Result<Option<Value>> {
    let Some(webhook) = &settings.webhook else {
        return Ok(None);
    };
    let secret = std::env::var(&webhook.secret_env).unwrap_or_default();
    if secret.is_empty() {
        return Ok(Some(json!({
            "enabled": true, "delivered": 0, "error": "webhook_secret_missing",
        })));
    }
    let mut delivered = Vec::new();
    for event in service.pending_events()? {
        if stop.requested() {
            break;
        }
        if let Err(error) = deliver_event(webhook, &event, &secret) {
            return Ok(Some(json!({
                "enabled": true, "delivered": delivered.len(), "error": error.code(),
            })));
        }
        let event_id = event["event_id"].as_i64().unwrap_or_default();
        if service.mark_event_delivered(event_id)? {
            delivered.push(event_id);
        }
    }
    Ok(Some(json!({
        "enabled": true, "delivered": delivered.len(), "event_ids": delivered,
    })))
}

fn select_rooms(settings: &Settings, requested: Vec<String>) -> Result<Vec<String>> {
    let ready = || {
        settings
            .enabled_rooms()
            .filter(|room| !room.my_name.is_empty())
            .map(|room| &room.room_id)
    };
    if requested.is_empty() {
        let all: Vec<String> = ready().cloned().collect();
        return if all.is_empty() {
            Err(Error::new(
                "no_watch_ready_rooms",
                "No watch-ready allowed rooms are configured",
            ))
        } else {
            Ok(all)
        };
    }
    match requested
        .iter()
        .find(|&id| !ready().any(|room_id| room_id == id))
    {
        Some(room_id) => Err(Error::new(
            "room_not_watch_ready",
            format!("Room is not watch-ready: {room_id}"),
        )),
        None => Ok(requested),
    }
}

/// Observe the rooms once or forever, reporting one JSON line per cycle.
/// Returns whether every room could be observed in the last cycle.
pub fn run(
    settings: Settings,
    room_ids: Vec<String>,
    once: bool,
    stop: &Stop,
    report: impl FnMut(&Value),
) -> Result<bool> {
    let selected = select_rooms(&settings, room_ids)?;
    let mut service = KakaoService::from_settings(settings.clone())?;
    run_cycles(&settings, &mut service, &selected, once, stop, report)
}

pub(crate) fn run_cycles(
    settings: &Settings,
    service: &mut KakaoService,
    selected: &[String],
    once: bool,
    stop: &Stop,
    mut report: impl FnMut(&Value),
) -> Result<bool> {
    loop {
        let mut observed = Vec::new();
        for room_id in selected {
            // Never interrupt an observation between opening a room and
            // putting back the clipboard, window and previous foreground.
            if stop.requested() {
                break;
            }
            observed.push(match service.observe_room(room_id) {
                Ok(result) => result,
                Err(error @ Error::Bridge(_)) => {
                    let mut result = error.to_json();
                    result["room_id"] = json!(room_id);
                    result
                }
                Err(error) => return Err(error),
            });
        }
        if observed.is_empty() {
            return Ok(false);
        }
        let all_ok =
            observed.len() == selected.len() && observed.iter().all(|result| result["ok"] == true);
        let mut output = json!({"observed": observed});
        if !stop.requested()
            && let Some(delivery) = deliver_pending(service, settings, stop)?
        {
            output["webhook"] = delivery;
        }
        report(&output);
        if once || stop.wait(Duration::from_secs_f64(settings.watch_interval_seconds)) {
            return Ok(all_ok);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_settings;

    fn settings(directory: &tempfile::TempDir) -> Settings {
        let path = directory.path().join("config.json");
        let config = json!({
            "adapter": "mock",
            "rooms": [
                {"id": "ready", "title": "가", "my_name": "나"},
                {"id": "closed", "title": "없는 방", "my_name": "나"},
                {"id": "unnamed", "title": "다"},
            ],
            "mock_transcripts": {"가": "[상대] [10:00] 안녕", "다": "x"},
            "webhook": {"url": "http://127.0.0.1:1/", "secret_env": "HERMES_TEST_UNSET_SECRET"},
        });
        std::fs::write(&path, config.to_string()).unwrap();
        load_settings(Some(&path)).unwrap()
    }

    #[test]
    fn one_cycle_reports_every_room() {
        let directory = tempfile::tempdir().unwrap();
        let settings = settings(&directory);
        let mut reports = Vec::new();
        let stop = Stop::default();
        let all_ok = run(settings.clone(), Vec::new(), true, &stop, |report| {
            reports.push(report.clone());
        });
        assert!(!all_ok.unwrap());
        assert_eq!(reports[0]["observed"][0]["baseline"], true);
        assert_eq!(reports[0]["observed"][1]["error"], "room_not_open");
        assert_eq!(reports[0]["observed"][1]["room_id"], "closed");
        assert_eq!(reports[0]["webhook"]["error"], "webhook_secret_missing");
        assert!(run(settings, vec!["ready".to_owned()], true, &stop, |_| {}).unwrap());
    }

    #[test]
    fn stop_before_first_room_does_no_work() {
        let directory = tempfile::tempdir().unwrap();
        let stop = Stop::default();
        stop.request();
        stop.request();
        let result = run(settings(&directory), Vec::new(), false, &stop, |_| {
            panic!("must not start a cycle");
        });
        assert!(!result.unwrap());
    }

    #[test]
    fn stop_wakes_the_interval_wait() {
        let stop = Stop::default();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                stop.request();
            });
            let started = std::time::Instant::now();
            assert!(stop.wait(Duration::from_secs(5)));
            assert!(started.elapsed() < Duration::from_secs(3));
        });
    }

    #[test]
    fn rooms_without_my_name_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        for room_id in ["unnamed", "missing"] {
            let result = run(
                settings(&directory),
                vec![room_id.to_owned()],
                true,
                &Stop::default(),
                |_| {},
            );
            assert_eq!(result.unwrap_err().code(), "room_not_watch_ready");
        }
    }
}
