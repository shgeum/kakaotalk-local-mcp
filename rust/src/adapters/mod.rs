pub mod mock;
pub mod unavailable;

use serde_json::{Map, Value};

use crate::errors::Result;

/// The only boundary that touches the KakaoTalk application.
pub trait KakaoAdapter: Send {
    /// Return non-sensitive adapter and application health data.
    fn health(&mut self) -> Result<Map<String, Value>>;

    /// Make one room available for a bounded stable-snapshot read.
    ///
    /// Every successful call is paired with one `end_room_session`.
    fn begin_room_session(&mut self, _exact_room_title: &str) -> Result<()> {
        Ok(())
    }

    fn end_room_session(&mut self, _exact_room_title: &str) -> Result<()> {
        Ok(())
    }

    /// Read the visible transcript from one exact room title.
    fn read_raw(&mut self, exact_room_title: &str) -> Result<String>;

    /// Send one text message to one already-open exact room title.
    fn send_text(&mut self, exact_room_title: &str, text: &str) -> Result<()>;
}
