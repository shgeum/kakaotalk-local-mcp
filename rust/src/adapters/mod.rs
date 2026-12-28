pub mod desktop;
pub mod mock;
pub mod win32;
#[cfg(windows)]
mod win32_desktop;

use serde_json::{Map, Value};

use crate::errors::{Error, Result};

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

    /// Like `begin_room_session`, but use only a window that is already open.
    fn enter_open_room(&mut self, _exact_room_title: &str) -> Result<()> {
        Err(Error::new(
            "room_not_open",
            "This adapter cannot tell whether the room is open",
        ))
    }

    fn end_room_session(&mut self, _exact_room_title: &str) -> Result<()> {
        Ok(())
    }

    /// Read the visible transcript from one exact room title.
    fn read_raw(&mut self, exact_room_title: &str) -> Result<String>;
}
