use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    pub date: Option<String>,
    pub sender: String,
    pub time: String,
    pub text: String,
    pub kind: &'static str,
}

impl Message {
    pub fn text(
        sender: impl Into<String>,
        time: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            date: None,
            sender: sender.into(),
            time: time.into(),
            text: text.into(),
            kind: "text",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatSnapshot {
    pub room_title: Option<String>,
    pub member_count: Option<u64>,
    pub messages: Vec<Message>,
}
