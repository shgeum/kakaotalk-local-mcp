//! Local schedule gate.
//!
//! The gate forwards substantive incoming text from explicitly watched rooms to
//! the scheduling owner. It never turns natural language into a calendar event
//! and never invokes a model.

use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;

use crate::models::Message;
use crate::text::{mask_extra_word_characters, pattern, strip};

static DATE_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\b\d{4}[./-]\s*\d{1,2}[./-]\s*\d{1,2}\b",
        r"\b\d{1,2}\s*월\s*\d{1,2}\s*일?\b",
        r"\b(?:오늘|내일|모레|이번\s*주|다음\s*주)\b",
        r"\b(?:월|화|수|목|금|토|일)요일\b",
    ]
    .map(pattern)
    .into()
});
static TIME_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"\b(?:오전|오후)\s*\d{1,2}\s*시(?:\s*\d{1,2}\s*분)?\b",
        r"\b(?:AM|PM|am|pm)\s*\d{1,2}(?::\d{2})?\b",
        r"\b\d{1,2}:\d{2}\b",
    ]
    .map(pattern)
    .into()
});
const KEYWORDS: [&str; 17] = [
    "회의",
    "수업",
    "세미나",
    "면담",
    "제출",
    "마감",
    "신청",
    "근무",
    "보강",
    "휴강",
    "행사",
    "오리엔테이션",
    "시험",
    "강의",
    "조교",
    "일정",
    "예약",
];
const DEADLINE_KEYWORDS: [&str; 3] = ["마감", "제출", "신청"];
static GREETING_ONLY: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(?:안녕(?:하세요|하십니까)?|반갑습니다|반가워요)[\s!?.~ㅋㅎ]*$"));
static CHOICE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?:또는|혹은|중\s*(?:가능|선택)|가능한\s*시간|참석\s*(?:가능|여부)|신청\s*(?:가능|여부)|원하(?:는|시면))",
    )
});

/// Field names are part of the candidate payload read by the Schedule Manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScheduleSignals {
    pub confidence: &'static str,
    pub date_expressions: Vec<String>,
    pub time_expressions: Vec<String>,
    pub intent_keywords: Vec<&'static str>,
    pub needs_user_choice: bool,
}

fn matches(patterns: &[Regex], text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for pattern in patterns {
        for value in pattern.find_iter(text).map(|part| strip(part.as_str())) {
            if !value.is_empty() && !found.iter().any(|known| known == value) {
                found.push(value.to_owned());
            }
        }
    }
    found
}

/// Return a bounded local schedule signal, or `None` for ordinary chat.
///
/// A candidate is not a calendar decision. Ambiguous time/attendance wording
/// stays `needs_review` so the Schedule Manager can ask the user instead of
/// assuming intent.
pub fn detect_schedule_candidate(message: &Message) -> Option<ScheduleSignals> {
    let text = strip(&message.text);
    if message.kind != "text" || text.is_empty() || GREETING_ONLY.is_match(text) {
        return None;
    }

    let masked = mask_extra_word_characters(text);
    let date_expressions = matches(&DATE_PATTERNS, &masked);
    let time_expressions = matches(&TIME_PATTERNS, &masked);
    let intent_keywords: Vec<&'static str> = KEYWORDS
        .into_iter()
        .filter(|keyword| text.contains(keyword))
        .collect();
    let needs_user_choice = CHOICE.is_match(text) || time_expressions.len() > 1;
    let deadline_like = intent_keywords
        .iter()
        .any(|keyword| DEADLINE_KEYWORDS.contains(keyword));
    let confident = !intent_keywords.is_empty()
        && !needs_user_choice
        && (!time_expressions.is_empty() || deadline_like);
    Some(ScheduleSignals {
        confidence: if confident { "high" } else { "needs_review" },
        date_expressions,
        time_expressions,
        intent_keywords,
        needs_user_choice,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(text: &str) -> Option<ScheduleSignals> {
        detect_schedule_candidate(&Message::text("상대", "", text))
    }

    #[test]
    fn detects_academic_schedule_with_date_time_and_keyword() {
        let result = detect("9월 3일 오후 2시 조교 회의가 301호에서 진행됩니다.").unwrap();
        assert_eq!(result.confidence, "high");
        assert!(result.date_expressions.contains(&"9월 3일".to_owned()));
        assert!(result.time_expressions.contains(&"오후 2시".to_owned()));
        assert!(result.intent_keywords.contains(&"회의"));
    }

    #[test]
    fn marks_choice_or_ambiguous_schedule_for_user_review() {
        let result =
            detect("세미나는 화요일 14시 또는 수요일 16시 중 가능한 시간에 참석해 주세요.")
                .unwrap();
        assert_eq!(result.confidence, "needs_review");
        assert!(result.needs_user_choice);
    }

    #[test]
    fn forwards_substantive_text_without_content_exclusion_list() {
        for text in [
            "[광고] 오늘만 특가 쿠폰",
            "점심 먹었어?",
            "회의록은 나중에 공유할게",
        ] {
            assert_eq!(detect(text).unwrap().confidence, "needs_review");
        }
    }

    #[test]
    fn finds_signals_next_to_emoji_and_combining_marks() {
        let result = detect("❤\u{fe0f}내일❤\u{fe0f} ‼\u{fe0f}10:30\u{308} 회의").unwrap();
        assert_eq!(result.date_expressions, ["내일"]);
        assert_eq!(result.time_expressions, ["10:30"]);
    }

    #[test]
    fn ignores_greeting_only_but_keeps_greeting_with_substantive_body() {
        for text in [
            "안녕",
            "안녕하세요",
            "안녕하세요!",
            "반갑습니다.",
            "반가워요ㅎㅎ",
        ] {
            assert_eq!(detect(text), None);
        }
        let result = detect("안녕하세요. 다음 주 화요일 조교 회의가 있습니다.").unwrap();
        assert!(result.date_expressions.contains(&"다음 주".to_owned()));
        assert!(result.intent_keywords.contains(&"회의"));
    }
}
