use std::sync::LazyLock;

use chrono::NaiveDate;
use regex::Regex;

use crate::models::{ChatSnapshot, Message};
use crate::text::{normalize_newlines, pattern, pattern_ignore_case, strip};

static MESSAGE: LazyLock<Regex> = LazyLock::new(|| {
    pattern_ignore_case(r"^\[(.+?)\]\s*\[(?:(오전|오후|AM|PM)\s*)?(\d{1,2}:\d{2})\]\s*(.*)$")
});
static HEADERS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        pattern(r"^\[(.+?)\]\s*\[대화상대\s*(\d+)\s*명?\]?$"),
        pattern_ignore_case(r"^\[(.+?)\]\s*\[(?:Chat participants|Participants)\s*(\d+)\]?$"),
    ]
});
static DATES: LazyLock<[Regex; 2]> = LazyLock::new(|| {
    [
        pattern(r"^-*\s*\d{4}년\s*\d{1,2}월\s*\d{1,2}일(?:\s*\S+요일)?\s*-*$"),
        pattern_ignore_case(
            r"^-*\s*(?:(?:\w+\s+)?\d{1,2}\s+\w+\s+\d{4}|\w+\s+\d{1,2},?\s+\d{4})\s*-*$",
        ),
    ]
});
static KOREAN_DATE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"^\s*-*\s*(\d{4})년\s*(\d{1,2})월\s*(\d{1,2})일(?:\s*\S+요일)?\s*-*\s*$")
});
const SELF_CHAT_UI_LINES: [&str; 2] = ["지난 대화 보기", "View previous chats"];

fn kind(text: &str) -> &'static str {
    match strip(text) {
        "사진" | "Photo" => "photo",
        "동영상" | "Video" => "video",
        compact if compact.starts_with("파일:") || compact.starts_with("File:") => "file",
        _ => "text",
    }
}

fn is_date_separator(line: &str) -> bool {
    DATES.iter().any(|date| date.is_match(line))
}

fn parse_date_separator(line: &str) -> Option<String> {
    if let Some(captures) = KOREAN_DATE.captures(line) {
        let year = captures.get(1)?.as_str().parse().ok()?;
        let month = captures.get(2)?.as_str().parse().ok()?;
        let day = captures.get(3)?.as_str().parse().ok()?;
        return NaiveDate::from_ymd_opt(year, month, day)
            .map(|date| date.format("%Y-%m-%d").to_string());
    }

    let clean = strip(line).trim_matches('-').trim();
    [
        "%d %B %Y",
        "%d %b %Y",
        "%B %d %Y",
        "%B %d, %Y",
        "%b %d %Y",
        "%b %d, %Y",
        "%A %d %B %Y",
        "%A %B %d %Y",
    ]
    .iter()
    .find_map(|format| NaiveDate::parse_from_str(clean, format).ok())
    .map(|date| date.format("%Y-%m-%d").to_string())
}

fn finished(sender: &str, time: &str, date: Option<&str>, text: &str) -> Message {
    let text = strip(text);
    Message {
        date: date.map(str::to_owned),
        sender: strip(sender).to_owned(),
        time: strip(time).to_owned(),
        text: text.to_owned(),
        kind: kind(text),
    }
}

fn parse_headerless_blocks(normalized: &str, sender: &str) -> Vec<Message> {
    let mut messages = Vec::new();
    let mut current_lines = Vec::new();
    let mut current_date: Option<String> = None;
    let finish_block = |messages: &mut Vec<Message>, lines: &mut Vec<&str>, date: Option<&str>| {
        if !lines.is_empty() {
            messages.push(finished(sender, "", date, &lines.join("\n")));
            lines.clear();
        }
    };

    for line in normalized.split('\n').map(strip) {
        if is_date_separator(line) {
            finish_block(&mut messages, &mut current_lines, current_date.as_deref());
            current_date = parse_date_separator(line).or(current_date);
        } else if line.is_empty() {
            finish_block(&mut messages, &mut current_lines, current_date.as_deref());
        } else if !SELF_CHAT_UI_LINES.contains(&line)
            && !HEADERS.iter().any(|header| header.is_match(line))
        {
            current_lines.push(line);
        }
    }
    finish_block(&mut messages, &mut current_lines, current_date.as_deref());
    messages
}

/// Parse the text KakaoTalk places on the clipboard after Ctrl+A/Ctrl+C.
pub fn parse_chat_text(raw_text: &str, fallback_sender: Option<&str>) -> ChatSnapshot {
    let mut snapshot = ChatSnapshot::default();
    if strip(raw_text).is_empty() {
        return snapshot;
    }

    let normalized = normalize_newlines(raw_text);
    let mut current_date: Option<String> = None;
    let mut current: Option<(String, String, Option<String>, String)> = None;
    for line in normalized.split('\n').map(strip) {
        if line.is_empty() {
            continue;
        }
        if is_date_separator(line) {
            if let Some((sender, time, date, text)) = current.take() {
                snapshot
                    .messages
                    .push(finished(&sender, &time, date.as_deref(), &text));
            }
            current_date = parse_date_separator(line).or(current_date);
            continue;
        }
        if let Some(header) = HEADERS.iter().find_map(|header| header.captures(line)) {
            snapshot.room_title = Some(strip(&header[1]).to_owned());
            snapshot.member_count = header[2].parse().ok();
            continue;
        }
        if let Some(found) = MESSAGE.captures(line) {
            if let Some((sender, time, date, text)) = current.take() {
                snapshot
                    .messages
                    .push(finished(&sender, &time, date.as_deref(), &text));
            }
            let marker = found
                .get(2)
                .map_or(String::new(), |marker| marker.as_str().to_uppercase());
            current = Some((
                found[1].to_owned(),
                format!("{marker} {}", &found[3]),
                current_date.clone(),
                found[4].to_owned(),
            ));
        } else if let Some((_, _, _, text)) = &mut current {
            text.push('\n');
            text.push_str(line);
        }
    }
    if let Some((sender, time, date, text)) = current {
        snapshot
            .messages
            .push(finished(&sender, &time, date.as_deref(), &text));
    }

    let fallback_sender = strip(fallback_sender.unwrap_or_default());
    if snapshot.messages.is_empty() && !fallback_sender.is_empty() {
        snapshot.messages = parse_headerless_blocks(&normalized, fallback_sender);
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(snapshot: &ChatSnapshot) -> Vec<&str> {
        snapshot
            .messages
            .iter()
            .map(|message| message.text.as_str())
            .collect()
    }

    #[test]
    fn parse_korean_multiline_and_media() {
        let raw = "[테스트방] [대화상대 3명]\n--------------- 2026년 8월 20일 목요일 ---------------\n[철수] [오전 10:00] 첫 줄\n둘째 줄\n[영희] [오후 1:02] 사진\n";
        let snapshot = parse_chat_text(raw, None);
        assert_eq!(snapshot.room_title.as_deref(), Some("테스트방"));
        assert_eq!(snapshot.member_count, Some(3));
        assert_eq!(snapshot.messages[0].text, "첫 줄\n둘째 줄");
        assert_eq!(snapshot.messages[0].date.as_deref(), Some("2026-08-20"));
        assert_eq!(snapshot.messages[1].kind, "photo");
    }

    #[test]
    fn parse_english_24_hour_and_ampm() {
        let raw = "[Room] [Participants 2]\n20 August 2026\n[Alice] [14:03] hello\n[Bob] [pm 2:04] Video\n";
        let snapshot = parse_chat_text(raw, None);
        assert_eq!(snapshot.messages.len(), 2);
        assert_eq!(snapshot.messages[0].time, "14:03");
        assert_eq!(snapshot.messages[1].time, "PM 2:04");
        assert_eq!(snapshot.messages[1].kind, "video");
        assert_eq!(snapshot.messages[0].date.as_deref(), Some("2026-08-20"));
    }

    #[test]
    fn empty_transcript() {
        assert_eq!(parse_chat_text("  \n", None), ChatSnapshot::default());
    }

    #[test]
    fn headerless_self_chat_requires_explicit_sender_fallback() {
        let raw = "2026년 8월 20일 목요일\n\n첫 메시지\n둘째 줄\n\n두 번째 메시지\n";
        assert!(parse_chat_text(raw, None).messages.is_empty());

        let snapshot = parse_chat_text(raw, Some("나"));
        assert_eq!(texts(&snapshot), ["첫 메시지\n둘째 줄", "두 번째 메시지"]);
        assert!(
            snapshot
                .messages
                .iter()
                .all(|message| message.date.as_deref() == Some("2026-08-20"))
        );
        assert!(
            snapshot
                .messages
                .iter()
                .all(|message| message.sender == "나" && message.time.is_empty())
        );
    }
}
