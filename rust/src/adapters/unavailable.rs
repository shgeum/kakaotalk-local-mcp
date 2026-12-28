use serde_json::{Map, Value};

use super::KakaoAdapter;
use crate::errors::{Error, Result};

/// Stands in for the Win32 adapter until it is ported.
///
/// Tools that only use local state keep working; anything that would touch
/// KakaoTalk fails closed.
pub struct UnavailableAdapter;

fn unavailable<T>() -> Result<T> {
    Err(Error::new(
        "win32_adapter_unavailable",
        "This Rust build cannot access KakaoTalk yet; use the Python edition for the win32 adapter",
    ))
}

impl KakaoAdapter for UnavailableAdapter {
    fn health(&mut self) -> Result<Map<String, Value>> {
        unavailable()
    }

    fn read_raw(&mut self, _exact_room_title: &str) -> Result<String> {
        unavailable()
    }

    fn send_text(&mut self, _exact_room_title: &str, _text: &str) -> Result<()> {
        unavailable()
    }
}
