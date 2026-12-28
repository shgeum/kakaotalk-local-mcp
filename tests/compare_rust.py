"""Drive the Python and Rust MCP servers with the same calls and compare results.

Run: python tests/compare_rust.py rust/target/release/hermes-kakao-mcp
"""

from __future__ import annotations

import inspect
import json
import os
import re
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any

SCHEDULE_TEXT = "9월 3일 오후 2시 조교 회의가 있습니다."
TRANSCRIPTS = {
    "테스트방": (
        "[테스트방] [대화상대 3명]\n--------------- 2026년 8월 20일 목요일 ---------------\n"
        "[상대] [오전 10:00] 안녕 cafe\u0301 \u00a0\n둘째 줄\u001d\n[나] [pm 1:02] \"따옴표\" \\ 😀\n"
        "[영희] [14:03] 사진\n[철수] [오후 3:00] 파일: a.pdf\n"
    ),
    "나": "2026년 8월 20일 목요일\n\n첫 메시지\n둘째 줄\n \n두 번째 메시지\n지난 대화 보기\n",
    "일정방": f"[상대] [10:00] 먼저\n[상대] [10:01] {SCHEDULE_TEXT}",
    "빈방": " \n",
}
CONFIG = {
    "adapter": "mock",
    "send_enabled": True,
    "readback_delay_seconds": 0,
    "state_path": "state/test.sqlite3",
    "rooms": [
        {"id": "self-test", "title": "테스트방", "my_name": "나"},
        {"id": "self-chat", "title": "나", "self_chat": True},
        {
            "id": "schedule",
            "title": "일정방",
            "my_name": "나",
            "schedule_watch_enabled": True,
            "category": "vip_professor",
            "source_label": "교수님 방",
            "source_people": ["가", "나", "가"],
        },
        {"id": "empty", "title": "빈방"},
        {"id": "closed", "title": "없는 방"},
        {"id": "disabled", "title": "꺼진 방", "enabled": False},
    ],
    "mock_transcripts": TRANSCRIPTS,
}
VOLATILE = {"created_at", "expires_at", "operation_id", "confirmation_code", "received_at"}


class Server:
    def __init__(self, command: list[str], config: Path) -> None:
        self.process = subprocess.Popen(
            command,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env={**os.environ, "HERMES_KAKAO_CONFIG": str(config), "PYTHONUTF8": "1"},
        )
        self.next_id = 0
        self.initialized = self.request(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "compare", "version": "1"},
            },
        )
        self._write({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _write(self, message: dict[str, Any]) -> None:
        assert self.process.stdin
        self.process.stdin.write(json.dumps(message).encode() + b"\n")
        self.process.stdin.flush()

    def request(self, method: str, params: dict[str, Any]) -> dict[str, Any]:
        assert self.process.stdout
        self.next_id += 1
        self._write({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params})
        return json.loads(self.process.stdout.readline())["result"]

    def call(self, name: str, **arguments: Any) -> dict[str, Any]:
        return self.request("tools/call", {"name": name, "arguments": arguments})

    def close(self) -> None:
        assert self.process.stdin
        self.process.stdin.close()
        self.process.wait(timeout=10)


def append_outside(state: Path) -> None:
    """Rewind two rooms so the unchanged mock transcripts yield new messages."""
    with sqlite3.connect(state) as connection:
        for room_id in ("self-test", "schedule"):
            (stored,) = connection.execute(
                "SELECT tail_digests_json FROM room_state WHERE room_id = ?", (room_id,)
            ).fetchone()
            connection.execute(
                "UPDATE room_state SET fingerprint = 'old', tail_digests_json = ? WHERE room_id = ?",
                (json.dumps(json.loads(stored)[:-1] if room_id == "schedule" else []), room_id),
            )
    connection.close()


def listed_tools(server: Server) -> list[dict[str, Any]]:
    """Python before 3.13 keeps docstring indentation in the descriptions."""
    tools = server.request("tools/list", {})["tools"]
    return [{**tool, "description": inspect.cleandoc(tool["description"])} for tool in tools]


def scenario(server: Server, state: Path) -> list[tuple[str, dict[str, Any]]]:
    results: list[tuple[str, dict[str, Any]]] = []

    def call(name: str, **arguments: Any) -> dict[str, Any]:
        result = server.call(name, **arguments)
        results.append((f"{name} {arguments}", result))
        return result.get("structuredContent", {})

    call("kakao_health")
    call("kakao_allowed_rooms")
    for room_id in ("self-test", "self-chat", "schedule", "empty", "closed", "disabled", "Nope"):
        call("kakao_read_room", room_id=room_id)
        call("kakao_observe_room", room_id=room_id)
    call("kakao_read_room", room_id="self-test", max_messages="2")
    call("kakao_read_room", room_id="self-test", max_messages=-5)
    append_outside(state)
    call("kakao_observe_room", room_id="self-test")
    call("kakao_observe_room", room_id="schedule")
    call("kakao_poll_events", room_id="schedule", limit=1)
    call("kakao_poll_events", room_id=None)
    call("kakao_poll_events")
    call("kakao_poll_events", room_id="disabled")
    candidates = call("kakao_poll_schedule_candidates")["candidates"]
    candidate_id = candidates[0]["candidate_id"]
    call("kakao_get_schedule_candidate", candidate_id="missing")
    for status, event in (("bogus", ""), ("registered", ""), ("needs_user_choice", ""),
                          ("needs_user_choice", ""), ("registered", " event-1 "), ("stale", "")):
        call(
            "kakao_update_schedule_candidate",
            candidate_id=candidate_id,
            status=status,
            calendar_event_id=event,
        )
    call("kakao_get_schedule_candidate", candidate_id=candidate_id)

    fingerprint = call("kakao_read_room", room_id="self-test")["fingerprint"]
    call("kakao_prepare_reply", room_id="self-test", expected_fingerprint="0" * 64, text="x")
    call("kakao_prepare_reply", room_id="self-test", expected_fingerprint="xyz", text="x")
    call("kakao_prepare_reply", room_id="self-test", expected_fingerprint=fingerprint, text=" ")
    call("kakao_prepare_reply", room_id="self-test", expected_fingerprint=fingerprint, text="가" * 501)
    prepared = call(
        "kakao_prepare_reply",
        room_id="self-test",
        expected_fingerprint=fingerprint,
        text=" 좋아요 ",
        idempotency_key="key-1",
    )
    operation = prepared["operation_id"]
    call("kakao_operation_status", operation_id=operation)
    call("kakao_commit_reply", operation_id=operation, confirmation_code="WRONG")
    call("kakao_commit_reply", operation_id="missing", confirmation_code="WRONG")
    for _ in range(2):
        call(
            "kakao_commit_reply",
            operation_id=operation,
            confirmation_code=prepared["confirmation_code"].lower(),
        )
    call("kakao_operation_status", operation_id=operation)
    fingerprint = server.call("kakao_read_room", room_id="self-test")["structuredContent"]["fingerprint"]
    call(
        "kakao_prepare_reply",
        room_id="self-test",
        expected_fingerprint=fingerprint,
        text="다시",
        idempotency_key="key-1",
    )
    call("kakao_health")
    call("kakao_read_room")
    call("kakao_read_room", room_id=5)
    call("kakao_read_room", room_id="self-test", max_messages="x")
    call("unknown_tool")
    return results


def comparable(label: str, result: dict[str, Any]) -> Any:
    """Mask per-run values; argument errors only need to agree on being errors."""
    text = result["content"][0]["text"]
    if result.get("isError"):
        return "isError", text.split("\n")[0]
    if json.loads(text) != result["structuredContent"]:
        raise SystemExit(f"text and structured content differ: {label}")

    def mask(value: Any) -> Any:
        if isinstance(value, dict):
            # Key order is compared too.
            return [(key, "*" if key in VOLATILE else mask(item)) for key, item in value.items()]
        return [mask(item) for item in value] if isinstance(value, list) else value

    masked_text = re.sub(rf'("(?:{"|".join(VOLATILE)})": )("[^"]*"|[\d.]+)', r"\1*", text)
    return mask(result["structuredContent"]), masked_text


def comparable_label(label: str) -> str:
    return re.sub(r"'(operation_id|confirmation_code)': '[^']*'", r"'\1': '*'", label)


def startup_seconds(command: list[str], config: Path) -> float:
    samples = []
    for _ in range(5):
        started = time.perf_counter()
        server = Server(command, config)
        server.call("kakao_health")
        samples.append(time.perf_counter() - started)
        server.close()
    return sorted(samples)[2]


def main() -> int:
    commands = {
        "python": [sys.executable, "-m", "hermes_kakao_mcp.server"],
        "rust": [str(Path(sys.argv[1]).resolve()), "serve"],
    }
    outputs, listings, states = {}, {}, {}
    with tempfile.TemporaryDirectory(prefix="hermes-kakao-compare-") as directory:
        for edition, command in commands.items():
            root = Path(directory) / edition
            root.mkdir()
            config = root / "config.json"
            config.write_text(json.dumps(CONFIG, ensure_ascii=False), encoding="utf-8")
            states[edition] = root / "state" / "test.sqlite3"
            server = Server(command, config)
            listings[edition] = (
                listed_tools(server),
                server.initialized["instructions"],
                server.initialized["protocolVersion"],
            )
            outputs[edition] = scenario(server, states[edition])
            server.close()

        failures = int(listings["python"] != listings["rust"])
        if failures:
            print("DIFF tools/list or initialize")
        for (label, left), (_, right) in zip(outputs["python"], outputs["rust"], strict=True):
            if comparable(label, left) != comparable(label, right):
                failures += 1
                print(f"DIFF {comparable_label(label)}\n  python: {left}\n  rust:   {right}")

        # Each edition must be able to continue from the other's state file.
        for reader, writer in (("python", "rust"), ("rust", "python")):
            root = Path(directory) / f"{reader}-reads-{writer}"
            root.mkdir()
            config = root / "config.json"
            shared = {**CONFIG, "state_path": str(states[writer])}
            config.write_text(json.dumps(shared, ensure_ascii=False), encoding="utf-8")
            server = Server(commands[reader], config)
            observed = server.call("kakao_observe_room", room_id="schedule")["structuredContent"]
            server.close()
            if observed["baseline"] or observed["eligible_new_count"]:
                failures += 1
                print(f"DIFF {reader} could not continue the {writer} state: {observed}")

        print(f"{len(outputs['rust'])} calls compared, {failures} differences")
        for edition, command in commands.items():
            seconds = startup_seconds(command, Path(directory) / edition / "config.json")
            print(f"{edition}: start to first answer {seconds * 1000:.0f} ms (median of 5)")
    return int(failures > 0)


if __name__ == "__main__":
    raise SystemExit(main())
