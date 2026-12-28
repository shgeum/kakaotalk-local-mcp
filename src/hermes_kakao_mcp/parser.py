from __future__ import annotations

import re
from datetime import date
from typing import Final

from .models import ChatSnapshot, Message

MESSAGE_PATTERN: Final = re.compile(
    r"^\[(.+?)\]\s*\[(?:(오전|오후|AM|PM)\s*)?(\d{1,2}:\d{2})\]\s*(.*)$",
    re.IGNORECASE,
)
HEADER_PATTERNS: Final = (
    re.compile(r"^\[(.+?)\]\s*\[대화상대\s*(\d+)\s*명?\]?$"),
    re.compile(r"^\[(.+?)\]\s*\[(?:Chat participants|Participants)\s*(\d+)\]?$", re.I),
)
KOREAN_DATE_PATTERN: Final = re.compile(
    r"^-*\s*\d{4}년\s*\d{1,2}월\s*\d{1,2}일(?:\s*\S+요일)?\s*-*$"
)
ENGLISH_DATE_PATTERN: Final = re.compile(
    r"^-*\s*(?:(?:\w+\s+)?\d{1,2}\s+\w+\s+\d{4}|\w+\s+\d{1,2},?\s+\d{4})\s*-*$",
    re.I,
)
SELF_CHAT_UI_LINES: Final = {"지난 대화 보기", "View previous chats"}
_MONTH_NAMES: Final = (
    (),
    ("January", "Jan"),
    ("February", "Feb"),
    ("March", "Mar"),
    ("April", "Apr"),
    ("May",),
    ("June", "Jun"),
    ("July", "Jul"),
    ("August", "Aug"),
    ("September", "Sep", "Sept"),
    ("October", "Oct"),
    ("November", "Nov"),
    ("December", "Dec"),
)
MONTHS: Final = {
    name.lower(): index
    for index, names in enumerate(_MONTH_NAMES)
    for name in names
}
WEEKDAYS: Final = {
    "monday", "mon", "tuesday", "tue", "tues", "wednesday", "wed",
    "thursday", "thu", "thur", "thurs", "friday", "fri", "saturday",
    "sat", "sunday", "sun",
}


def _kind(text: str) -> str:
    compact = text.strip()
    if compact in {"사진", "Photo"}:
        return "photo"
    if compact in {"동영상", "Video"}:
        return "video"
    if compact.startswith(("파일:", "File:")):
        return "file"
    return "text"


def _is_date_separator(line: str) -> bool:
    return bool(KOREAN_DATE_PATTERN.match(line) or ENGLISH_DATE_PATTERN.match(line))


def _parse_date_separator(line: str) -> str | None:
    clean = line.strip().strip("-").strip()
    korean = re.search(r"(\d{4})년\s*(\d{1,2})월\s*(\d{1,2})일", clean)
    if korean:
        try:
            return date(*(int(value) for value in korean.groups())).isoformat()
        except ValueError:
            return None

    tokens = [token.strip(",").lower() for token in clean.split()]
    if tokens and tokens[0] in WEEKDAYS:
        tokens = tokens[1:]
    if len(tokens) != 3 or not tokens[2].isdigit():
        return None
    if tokens[0].isdigit() and tokens[1] in MONTHS:
        day, month, year = int(tokens[0]), MONTHS[tokens[1]], int(tokens[2])
    elif tokens[0] in MONTHS and tokens[1].isdigit():
        month, day, year = MONTHS[tokens[0]], int(tokens[1]), int(tokens[2])
    else:
        return None
    try:
        return date(year, month, day).isoformat()
    except ValueError:
        return None


def _parse_headerless_blocks(raw_text: str, sender: str) -> list[Message]:
    normalized = raw_text.replace("\r\n", "\n").replace("\r", "\n")
    messages: list[Message] = []
    lines: list[str] = []
    current_date: str | None = None

    def flush() -> None:
        if lines:
            text = "\n".join(lines).strip()
            messages.append(
                Message(sender=sender, time="", text=text, kind=_kind(text), date=current_date)
            )
            lines.clear()

    for original in normalized.split("\n"):
        line = original.strip()
        if _is_date_separator(line):
            flush()
            current_date = _parse_date_separator(line) or current_date
        elif not line:
            flush()
        elif line not in SELF_CHAT_UI_LINES and not any(
            pattern.match(line) for pattern in HEADER_PATTERNS
        ):
            lines.append(line)
    flush()
    return messages


def parse_chat_text(raw_text: str, *, fallback_sender: str | None = None) -> ChatSnapshot:
    """Parse the text KakaoTalk places on the clipboard after Ctrl+A/Ctrl+C."""
    if not raw_text or not raw_text.strip():
        return ChatSnapshot(room_title=None, member_count=None, messages=())

    room_title: str | None = None
    member_count: int | None = None
    messages: list[Message] = []
    current: dict[str, str] | None = None
    current_date: str | None = None

    def flush() -> None:
        nonlocal current
        if current is None:
            return
        text = current["text"].strip()
        messages.append(
            Message(
                sender=current["sender"].strip(),
                time=current["time"].strip(),
                text=text,
                kind=_kind(text),
                date=current.get("date"),
            )
        )
        current = None

    for original in raw_text.replace("\r\n", "\n").replace("\r", "\n").split("\n"):
        line = original.strip()
        if not line:
            continue
        if _is_date_separator(line):
            flush()
            current_date = _parse_date_separator(line) or current_date
            continue

        header_match = next((pattern.match(line) for pattern in HEADER_PATTERNS if pattern.match(line)), None)
        if header_match:
            room_title = header_match.group(1).strip()
            member_count = int(header_match.group(2))
            continue

        match = MESSAGE_PATTERN.match(line)
        if match:
            flush()
            marker = (match.group(2) or "").upper()
            clock = match.group(3)
            current = {
                "sender": match.group(1),
                "time": f"{marker} {clock}".strip(),
                "text": match.group(4),
            }
            if current_date is not None:
                current["date"] = current_date
        elif current is not None:
            current["text"] += "\n" + line

    flush()
    if not messages and fallback_sender and fallback_sender.strip():
        messages = _parse_headerless_blocks(raw_text, fallback_sender.strip())
    return ChatSnapshot(room_title=room_title, member_count=member_count, messages=tuple(messages))
