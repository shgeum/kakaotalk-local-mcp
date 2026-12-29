//! Service behavior with scripted adapters, ported from tests/test_service.py.

use std::path::Path;
use std::sync::{Arc, Mutex};

use hermes_kakao_mcp::adapters::KakaoAdapter;
use hermes_kakao_mcp::config::load_settings;
use hermes_kakao_mcp::errors::Result;
use hermes_kakao_mcp::service::KakaoService;
use serde_json::{Map, Value, json};

const SAMPLE: &str = "[테스트방] [대화상대 2명]\n2026년 8월 20일 목요일\n[상대] [오전 10:00] 안녕\n[나] [오전 10:01] 반가워\n";

struct Script {
    /// Returned in order; the last one repeats.
    transcripts: Vec<String>,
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
}

struct Fixture {
    _directory: tempfile::TempDir,
    service: KakaoService,
    script: Arc<Mutex<Script>>,
}

impl Fixture {
    fn new(extra: Value, transcripts: &[&str]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let service_settings = settings(directory.path(), extra);
        let script = Arc::new(Mutex::new(Script {
            transcripts: transcripts.iter().map(|text| (*text).to_owned()).collect(),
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
}

fn settings(directory: &Path, extra: Value) -> hermes_kakao_mcp::config::Settings {
    let mut config = json!({
        "adapter": "mock",
        "state_path": "state.sqlite3",
        "rooms": [{"id": "self-test", "title": "테스트방", "my_name": "나"}],
    });
    let fields = config.as_object_mut().unwrap();
    fields.extend(extra.as_object().unwrap().clone());
    let path = directory.join("config.json");
    std::fs::write(&path, config.to_string()).unwrap();
    load_settings(Some(&path)).unwrap()
}

#[test]
fn first_observe_baselines_without_replay() {
    let mut fixture = Fixture::new(json!({}), &[SAMPLE]);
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
    let mut fixture = Fixture::new(json!({}), &[SAMPLE, &stable]);
    let result = fixture
        .service
        .read_room("self-test", Some(1), None, None)
        .unwrap();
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
fn read_room_defaults_to_latest_hundred_and_filters_by_date() {
    let mut transcript = String::from(
        "[테스트방] [대화상대 2명]\n2026년 8월 19일 수요일\n[상대] [오전 10:00] 이전 날짜\n2026년 8월 20일 목요일\n",
    );
    for index in 0..120 {
        transcript.push_str(&format!("[상대] [오전 10:00] 메시지 {index}\n"));
    }
    let mut fixture = Fixture::new(json!({}), &[&transcript]);

    let result = fixture
        .service
        .read_room("self-test", None, None, None)
        .unwrap();
    let date_filtered = fixture
        .service
        .read_room(
            "self-test",
            Some(200),
            Some("2026-08-20"),
            Some("2026-08-20"),
        )
        .unwrap();

    assert_eq!(result["messages"].as_array().unwrap().len(), 100);
    assert_eq!(result["messages"][0]["text"], "메시지 20");
    assert_eq!(result["messages"][99]["text"], "메시지 119");
    assert_eq!(date_filtered["messages"].as_array().unwrap().len(), 120);
    assert_eq!(date_filtered["messages"][0]["text"], "메시지 0");
    assert_eq!(date_filtered["date_range"]["start_date"], "2026-08-20");
}

#[test]
fn read_room_rejects_reversed_date_range_before_reading() {
    let mut fixture = Fixture::new(json!({}), &[SAMPLE]);

    let error = fixture
        .service
        .read_room("self-test", None, Some("2026-08-21"), Some("2026-08-20"))
        .unwrap_err();

    assert_eq!(error.code(), "invalid_date_range");
    assert!(fixture.script.lock().unwrap().calls.is_empty());
}

#[test]
fn unstable_transcript_does_not_advance_state() {
    let (a, b) = ("[상대] [10:00] A", "[상대] [10:01] B");
    let mut fixture = Fixture::new(json!({}), &[a, b, a, b, a, b, b]);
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
    let mut fixture = Fixture::new(rooms, &[SAMPLE]);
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
fn unknown_and_disabled_rooms_are_refused_before_the_adapter() {
    let rooms = json!({"rooms": [{"id": "off", "title": "꺼진 방", "enabled": false}]});
    let mut fixture = Fixture::new(rooms, &[SAMPLE]);
    for room_id in ["off", "not-allowed"] {
        let error = fixture
            .service
            .read_room(room_id, Some(10), None, None)
            .unwrap_err();
        assert_eq!(error.code(), "room_not_allowed");
    }
    assert!(fixture.script.lock().unwrap().calls.is_empty());
}
