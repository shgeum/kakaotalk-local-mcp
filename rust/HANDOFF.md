# Rust 버전 인수인계

작업을 이어받는 사람이나 코딩 에이전트를 위한 문서입니다. 2026-12-28 기준이며, `main`에 합치기 전에 지웁니다.

## 목표와 결정

- 목표: Python 버전이 느려서, 빠르고 설치가 쉬운 Windows exe 하나로 옮깁니다.
- Rust 버전은 **읽기 전용**입니다. 소유자가 전송 기능을 빼기로 했습니다. 도구는 11개가 아니라 8개입니다.
- Python 코드는 고치지 않습니다. `config.json`, 상태 DB, 도구 이름, 응답 형식은 Python 버전과 같게 유지합니다.
- Google Calendar 서버와 `scripts/kakao_schedule_candidate_trigger.py`는 범위 밖입니다.

## 현재 상태

- 브랜치: `rust-port-step3` (`step1`, `step2`의 커밋을 모두 포함). PR과 GitHub Release는 아직 없습니다.
- 완료: 설정, 파싱, 상태 DB, MCP 서버, Windows 창 연동, watcher, 방 등록 명령, 설치와 제거 스크립트.
- CI: 커밋 `5a331e1`에서 Ubuntu와 Windows 작업 6개가 모두 통과했습니다.
- 실제 PC: `나와의 채팅`에서 두 방식이 같은 내용을 읽었습니다. 열린 방은 1.12초에서 0.62초, 닫힌 방은 2.49초에서 1.39초로 줄었습니다.

## 남은 일

1. **실제 PC에서 확인** (소유자의 Windows PC 필요)
   - `install.ps1`로 설치하고 MCP 클라이언트에서 방 하나를 읽습니다.
   - 서식 있는 텍스트를 복사해 두고 방을 읽은 뒤, 서식까지 그대로 붙는지 봅니다.
   - 함께 쓸 계획이면 Python DB 감시를 켠 상태로도 읽어 봅니다.
2. **`main`으로 PR 만들기.** 루트 `README.md`에 Rust 버전 안내를 한 줄 넣고 이 문서를 지웁니다.
3. **GitHub Release.** 지금 exe는 CI 아티팩트로만 받을 수 있고 보관 기간이 지나면 사라집니다. 공개 배포 전에 정적으로 포함된 Rust 라이브러리들의 라이선스 고지를 묶음에 넣어야 합니다. exe에는 서명이 없습니다.
4. **`watch` 중단 처리.** 읽는 도중 Ctrl+C를 누르면 바로 끝나서 클립보드나 열린 방이 되돌려지지 않을 수 있습니다. Python 버전은 정리한 뒤 끝납니다.

DB 감시(backend watcher)는 옮기지 않았습니다. 작업 중 Claude의 안전장치가 응답을 막아 보류했고, 커밋된 코드는 없습니다. 지금 구성은 Python 버전의 DB 감시를 그대로 함께 쓰는 것입니다(`README.md` 참고). 이 구성을 최종으로 할지는 소유자가 아직 정하지 않았습니다.

## 바꾸면 안 되는 것

- `adapters/win32.rs`의 검색 결과 대기 0.6초. 일찍 누르면 다른 방이 열려 읽음으로 표시될 수 있습니다.
- 의도한 창이 앞에 있을 때만 키를 누르는 규칙, 창 제목이 정확히 맞을 때만 읽는 규칙.
- 되돌릴 수 없는 클립보드(이미지, 파일, 모르는 형식)는 건드리지 않고 멈추는 규칙.
- 테스트에는 만든 데이터만 씁니다. `config.json`, 상태 DB, 로그, 대화 내용은 커밋하지 않습니다(`CONTRIBUTING.md`).

## 코드 위치 (`rust/`)

| 경로 | 내용 |
|---|---|
| `src/main.rs` | CLI 명령 |
| `src/server.rs`, `src/tools.json` | MCP 서버와 도구 정의 |
| `src/service.rs`, `src/state.rs` | 읽기와 감시 규칙, 상태 DB |
| `src/adapters/win32.rs` | 카카오톡 창 조작과 안전 규칙 |
| `src/adapters/win32_desktop.rs` | 실제 Win32 호출 |
| `src/adapters/win32_tests.rs` | 가짜 데스크톱으로 하는 테스트 |
| `scripts/` | 설치와 제거 |

## 검증

```bash
cd rust
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
cd ..
python -m pip install -e ".[dev]"
python tests/compare_rust.py rust/target/release/hermes-kakao-mcp
```

비교 결과는 `0 differences`여야 합니다. Windows 전용 코드와 `tests/test_install.ps1`은 Windows CI에서 검사합니다.
