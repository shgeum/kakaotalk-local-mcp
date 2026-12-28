//! Service behavior with scripted adapters, ported from tests/test_service.py.

use std::path::Path;
use std::sync::{Arc, Mutex};

use hermes_kakao_mcp::adapters::KakaoAdapter;
use hermes_kakao_mcp::config::load_settings;
use hermes_kakao_mcp::errors::{Error, Result};
use hermes_kakao_mcp::service::KakaoService;
use serde_json::{Map, Value, json};

const SAMPLE: &str = "[테스트방] [대화상대 2명]\n2026년 8월 20일 목요일\n[상대] [오전 10:00] 안녕\n[나] [오전 10:01] 반가워\n";

#[derive(Clone, Copy, PartialEq)]
enum Send {
    Deliver,
    Ignore,
    Fail,
    Panic,
}

struct Script {
    /// Returned in order; the last one repeats.
    transcripts: Vec<String>,
    send: Send,
    calls: Vec<String>,
}

/// Records every adapter call; the test keeps a handle to the script.
struct ScriptedAdapter(Arc<Mutex<Script>>);

impl KakaoAdapter for ScriptedAdapter {
    fn health(&mut self) -> Result<Map<String, Value>> {
        Ok(Map::new())
    }

    fn begin_room_session(&mut self, title: &str) -> Result<()> {
        self.0.lock().unwrap().calls.push(format!("enter:{title}"));
        Ok(())
    }

    fn end_room_session(&mut self, title: &str) -> Result<()> {
        self.0.lock().unwrap().calls.push(format!("exit:{title}"));
        Ok(())
    }

    fn read_raw(&mut self, title: &str) -> Result<String> {
        let mut script = self.0.lock().unwrap();
        script.calls.push(format!("read:{title}"));
        if script.transcripts.len() > 1 {
            return Ok(script.transcripts.remove(0));
        }
        Ok(script.transcripts[0].clone())
    }

    fn send_text(&mut self, title: &str, text: &str) -> Result<()> {
        let mode = {
            let mut script = self.0.lock().unwrap();
            script.calls.push(format!("send:{title}:{text}"));
            if script.send == Send::Deliver {
                script.transcripts[0].push_str(&format!("[나] [10:05] {text}\n"));
            }
            script.send
        };
        match mode {
            Send::Fail => Err(Error::new(
                "send_unconfirmed",
                "delivery outcome is unknown",
            )),
            Send::Panic => panic!("adapter bug"),
            Send::Deliver | Send::Ignore => Ok(()),
        }
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    service: KakaoService,
    script: Arc<Mutex<Script>>,
}

impl Fixture {
    fn new(extra: Value, transcripts: &[&str], send: Send) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let service_settings = settings(directory.path(), extra);
        let script = Arc::new(Mutex::new(Script {
            transcripts: transcripts.iter().map(|text| (*text).to_owned()).collect(),
            send,
            calls: Vec::new(),
        }));
        let service =
            KakaoService::new(service_settings, Box::new(ScriptedAdapter(script.clone()))).unwrap();
        Self {
            _directory: directory,
            service,
            script,
        }
    }

    fn append(&self, line: &str) {
        let transcript = &mut self.script.lock().unwrap().transcripts[0];
        transcript.push_str(line);
        transcript.push('\n');
    }

    fn sent(&self) -> usize {
        let script = self.script.lock().unwrap();
        let sends = script.calls.iter().filter(|call| call.starts_with("send:"));
        sends.count()
    }

    fn prepare(&mut self, text: &str) -> (String, String) {
        let current = self.service.read_room("self-test", 10).unwrap();
        let fingerprint = current["fingerprint"].as_str().unwrap();
        let prepared = self
            .service
            .prepare_reply("self-test", fingerprint, text, "")
            .unwrap();
        let field = |key: &str| prepared[key].as_str().unwrap().to_owned();
        (field("operation_id"), field("confirmation_code"))
    }
}

fn settings(directory: &Path, extra: Value) -> hermes_kakao_mcp::config::Settings {
    let mut config = json!({
        "adapter": "mock",
        "readback_delay_seconds": 0,
        "state_path": "state.sqlite3",
        "rooms": [{"id": "self-test", "title": "테스트방", "my_name": "나"}],
    });
    let fields = config.as_object_mut().unwrap();
    fields.extend(extra.as_object().unwrap().clone());
    let path = directory.join("config.json");
    std::fs::write(&path, config.to_string()).unwrap();
    load_settings(Some(&path)).unwrap()
}

fn sending() -> Value {
    json!({"send_enabled": true})
}

#[test]
fn first_observe_baselines_without_replay() {
    let mut fixture = Fixture::new(json!({}), &[SAMPLE], Send::Ignore);
    let first = fixture.service.observe_room("self-test").unwrap();
    assert_eq!(first["baseline"], true);
    assert_eq!(first["eligible_new_count"], 0);

    // Own and media messages are observed but never become events.
    fixture.append("[나] [오전 10:02] 내 메시지");
    fixture.append("[상대] [오전 10:03] 사진");
    let second = fixture.service.observe_room("self-test").unwrap();
    assert_eq!(second["eligible_new_count"], 0);

    fixture.append("[상대] [오전 10:04] 9월 3일 오후 2시 조교 회의가 있습니다.");
    let third = fixture.service.observe_room("self-test").unwrap();
    assert_eq!(third["eligible_new_count"], 1);
    assert_eq!(third["schedule_candidate_count"], 0);
    let events = fixture.service.poll_events(None, 20).unwrap();
    assert_eq!(events["event_count"], 1);
    assert_eq!(
        fixture.service.poll_events(None, 20).unwrap()["event_count"],
        0
    );
}

#[test]
fn snapshot_waits_for_two_matching_reads_in_one_session() {
    let stable = format!("{SAMPLE}[상대] [오전 10:02] 늦게 렌더된 메시지\n");
    let mut fixture = Fixture::new(json!({}), &[SAMPLE, &stable], Send::Ignore);
    let result = fixture.service.read_room("self-test", 1).unwrap();
    assert_eq!(result["messages"][0]["text"], "늦게 렌더된 메시지");
    assert_eq!(
        fixture.script.lock().unwrap().calls,
        [
            "enter:테스트방",
            "read:테스트방",
            "read:테스트방",
            "read:테스트방",
            "exit:테스트방"
        ]
    );
}

#[test]
fn unstable_transcript_does_not_advance_state() {
    let (a, b) = ("[상대] [10:00] A", "[상대] [10:01] B");
    let mut fixture = Fixture::new(json!({}), &[a, b, a, b, a, b, b], Send::Ignore);
    let error = fixture.service.observe_room("self-test").unwrap_err();
    assert_eq!(error.code(), "snapshot_unstable");
    assert_eq!(error.to_json()["details"]["attempts"], 5);
    let calls = fixture.script.lock().unwrap().calls.clone();
    assert_eq!(calls.last().unwrap(), "exit:테스트방");
    // The next stable read is still the first baseline.
    assert_eq!(
        fixture.service.observe_room("self-test").unwrap()["baseline"],
        true
    );
}

#[test]
fn schedule_watch_enqueues_only_new_candidates() {
    let rooms = json!({"rooms": [{
        "id": "self-test", "title": "테스트방", "my_name": "나",
        "category": "vip_professor", "schedule_watch_enabled": true,
        "source_label": "Professor room", "source_people": ["Professor A"],
    }]});
    let mut fixture = Fixture::new(rooms, &[SAMPLE], Send::Ignore);
    let baseline = fixture.service.observe_room("self-test").unwrap();
    assert_eq!(baseline["schedule_candidate_count"], 0);

    fixture.append("[상대] [오전 10:02] 9월 3일 오후 2시 조교 회의가 있습니다.");
    let observed = fixture.service.observe_room("self-test").unwrap();
    assert_eq!(observed["schedule_candidate_count"], 1);
    let polled = fixture.service.poll_schedule_candidates(20).unwrap();
    let candidate = &polled["candidates"][0];
    assert_eq!(candidate["signals"]["confidence"], "high");
    assert_eq!(candidate["priority"], "vip");
    assert_eq!(candidate["context"].as_array().unwrap().len(), 3);
    assert_eq!(candidate["context"][1]["sender_role"], "self");
    let counts = fixture.service.schedule_candidate_count().unwrap();
    assert_eq!(counts["vip_pending_analysis_count"], 1);
}

#[test]
fn commit_sends_exactly_once() {
    let mut fixture = Fixture::new(sending(), &[SAMPLE], Send::Deliver);
    let (id, code) = fixture.prepare("테스트 답장");
    let committed = fixture.service.commit_reply(&id, &code).unwrap();
    assert_eq!(committed["status"], "sent_verified");
    let duplicate = fixture.service.commit_reply(&id, &code).unwrap();
    assert_eq!(duplicate["already_committed"], true);
    assert_eq!(fixture.sent(), 1);
}

#[test]
fn commit_is_blocked_when_sending_is_disabled() {
    let mut fixture = Fixture::new(json!({}), &[SAMPLE], Send::Deliver);
    let (id, code) = fixture.prepare("초안");
    let error = fixture.service.commit_reply(&id, &code).unwrap_err();
    assert_eq!(error.code(), "sending_disabled");
    assert_eq!(fixture.sent(), 0);
}

#[test]
fn stale_commit_does_not_send() {
    let mut fixture = Fixture::new(sending(), &[SAMPLE], Send::Deliver);
    let (id, code) = fixture.prepare("오래된 답장");
    fixture.append("[상대] [오전 10:03] 추가 메시지");
    let error = fixture.service.commit_reply(&id, &code).unwrap_err();
    assert_eq!(error.code(), "stale_draft");
    assert_eq!(fixture.sent(), 0);
}

#[test]
fn readback_requires_a_transcript_change() {
    let mut fixture = Fixture::new(sending(), &[SAMPLE], Send::Ignore);
    let (id, code) = fixture.prepare("반가워");
    let result = fixture.service.commit_reply(&id, &code).unwrap();
    assert_eq!(result["status"], "sent_unverified");
}

#[test]
fn failed_send_is_terminal() {
    for mode in [Send::Fail, Send::Panic] {
        let mut fixture = Fixture::new(sending(), &[SAMPLE], mode);
        let (id, code) = fixture.prepare("한 번만");
        let service = &mut fixture.service;
        let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            service.commit_reply(&id, &code)
        }));
        assert!(first.map_or(true, |result| result.is_err()));
        let status = fixture.service.operation_status(&id).unwrap();
        assert_eq!(status["status"], "send_unknown");
        let retry = fixture.service.commit_reply(&id, &code).unwrap_err();
        assert_eq!(retry.code(), "operation_not_pending");
        assert_eq!(fixture.sent(), 1);
    }
}

#[test]
fn unknown_and_disabled_rooms_are_refused_before_the_adapter() {
    let rooms = json!({"rooms": [{"id": "off", "title": "꺼진 방", "enabled": false}]});
    let mut fixture = Fixture::new(rooms, &[SAMPLE], Send::Ignore);
    for room_id in ["off", "not-allowed"] {
        let error = fixture.service.read_room(room_id, 10).unwrap_err();
        assert_eq!(error.code(), "room_not_allowed");
    }
    assert!(fixture.script.lock().unwrap().calls.is_empty());
}
