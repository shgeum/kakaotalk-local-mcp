use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::KakaoAdapter;
use crate::errors::{Error, Result};

/// Deterministic adapter used for tests and MCP protocol smoke checks.
pub struct MockKakaoAdapter {
    transcripts: HashMap<String, String>,
}

impl MockKakaoAdapter {
    pub fn new(transcripts: HashMap<String, String>) -> Self {
        Self { transcripts }
    }
}

impl KakaoAdapter for MockKakaoAdapter {
    fn health(&mut self) -> Result<Map<String, Value>> {
        Ok(Map::from_iter([
            ("running".to_owned(), json!(true)),
            ("adapter".to_owned(), json!("mock")),
            ("open_chat_count".to_owned(), json!(self.transcripts.len())),
        ]))
    }

    fn read_raw(&mut self, exact_room_title: &str) -> Result<String> {
        self.transcripts
            .get(exact_room_title)
            .cloned()
            .ok_or_else(|| {
                Error::new(
                    "room_not_open",
                    "Allowed room is not available in the mock adapter",
                )
            })
    }
}
