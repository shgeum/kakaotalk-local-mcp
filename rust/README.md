# KakaoTalk Local MCP, Rust 버전

Python 버전을 Rust exe 하나로 옮기는 작업입니다. 아직 실제 카카오톡에는 연결되지 않으므로, 실사용은 저장소 루트의 Python 버전을 이용해 주세요.

| 단계 | 내용 | 상태 |
|---|---|---|
| 1 | 설정, 메시지 파싱, 상태 DB, MCP 서버와 도구 11개 | 완료 |
| 2 | Windows 창 연동, 승인 후 전송, watcher, 방 등록 명령 | 예정 |
| 3 | backend watcher, 설치 스크립트, exe 배포 | 예정 |

`config.json`과 상태 DB는 Python 버전과 같은 형식을 씁니다. 지금은 `adapter`가 `mock`일 때만 방을 읽을 수 있고, `win32`이면 카카오톡에 접근하는 도구가 `win32_adapter_unavailable` 오류를 돌려줍니다.

## 빌드와 검증

```bash
cd rust
cargo build --release
cargo test
target/release/hermes-kakao-mcp --config config.json validate-config
```

Python 버전과 같은 요청을 보내 응답을 비교하려면 저장소 루트에서 실행합니다.

```bash
python -m pip install -e .
python tests/compare_rust.py rust/target/release/hermes-kakao-mcp
```
