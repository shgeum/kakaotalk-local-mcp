# KakaoTalk Local MCP, Rust 버전

Windows x64에서 Python 설치 없이 exe 하나로 실행합니다. MCP 도구는 8개이며 카카오톡 메시지는 **읽기 전용**입니다. 채팅방을 열면 메시지가 읽음으로 표시될 수 있습니다.

`config.json`과 상태 DB는 Python 버전과 같은 형식을 씁니다. `send_enabled`는 값이 올바른지만 확인하고 사용하지 않습니다.

backend watcher(DB 감시)는 이 버전에 없습니다. 필요하면 [Python 버전과 함께](#python-버전의-db-감시와-함께-쓰기) 사용해 주세요.

## 설치

Windows x64용 ZIP 파일을 풀고 그 폴더에서 PowerShell을 열어 실행합니다. 관리자 권한은 필요 없습니다. 실행 파일에는 코드 서명이 없습니다.

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

`%LOCALAPPDATA%\hermes-kakao-mcp`에 설치하고, 설정이 없으면 방이 없는 `config.json`을 만듭니다. 쓰던 설정이 있으면 `-ImportConfig C:\경로\config.json`을 붙입니다. 끝나면 나오는 `mcp_client_config`의 내용을 MCP 클라이언트 설정에 넣습니다.

업데이트할 때는 MCP 클라이언트를 닫고 새 폴더에서 같은 명령을 실행합니다. 설정과 상태는 그대로 남습니다.

제거할 때는 다음을 실행합니다. 설정과 상태까지 지우려면 `-RemoveData`를 붙입니다.

```powershell
powershell -ExecutionPolicy Bypass -File "$env:LOCALAPPDATA\hermes-kakao-mcp\uninstall.ps1"
```

## 방 추가하기

추가할 방만 별도 창으로 열어 둔 채 실행합니다. `--room-id`는 MCP에서 부를 별칭이고, 영문 소문자로 시작하는 이름을 권장합니다. 실행한 뒤 MCP 클라이언트를 다시 시작합니다.

```powershell
$dir = "$env:LOCALAPPDATA\hermes-kakao-mcp"
& "$dir\hermes-kakao-mcp.exe" --config "$dir\config.json" adopt-open-room --room-id family
```

새 메시지 감시도 쓰려면 카카오톡에 보이는 내 이름을 `--my-name`으로 함께 적습니다. `-UseConfig`로 설치했다면 `--config`에 그 파일의 경로를 적습니다.

## 새 메시지 감시하기

아래 명령은 `family` 방만 감시합니다. 첫 실행에서는 현재 대화의 지문을 기준으로 저장하고 이후 새 메시지만 처리합니다. 한 번만 확인하려면 `--once`를 붙입니다.

```powershell
$dir = "$env:LOCALAPPDATA\hermes-kakao-mcp"
& "$dir\hermes-kakao-mcp.exe" --config "$dir\config.json" watch --room family
```

`Ctrl+C`를 누르면 대기 중에는 바로 종료합니다. 방을 읽는 중이면 현재 방의 클립보드와 창을 복구한 뒤 다음 방으로 넘어가지 않고 종료합니다. 종료 코드는 `130`입니다. 작업 관리자에서 강제로 종료하면 복구하지 못할 수 있습니다.

## Python 버전의 DB 감시와 함께 쓰기

채팅방 읽기와 MCP 서버는 Rust exe가, DB 감시는 Python 버전이 맡습니다. 두 프로그램이 같은 `config.json`과 상태 DB를 씁니다.

1. 저장소 폴더의 `config.json`을 복사하지 말고 그대로 가리키게 설치합니다. 복사하면 상태 DB가 따로 생겨 DB 감시가 찾은 일정 후보가 보이지 않습니다.

   ```powershell
   powershell -ExecutionPolicy Bypass -File .\install.ps1 -UseConfig C:\경로\kakaotalk-local-mcp\config.json
   ```

2. MCP 클라이언트에는 Rust exe만 등록합니다. 기존 Python 서버 항목은 지웁니다.
3. DB 감시는 저장소의 `scripts\install-backend-watcher-task.ps1`로 설치하고 제거합니다. 이 폴더의 설치와 제거 스크립트는 Python 버전을 건드리지 않습니다.

- `config.json`을 바꾼 뒤에는 두 프로그램을 모두 다시 시작합니다.
- DB 감시가 맡은 방에는 `kakao_observe_room`이나 `watch`를 쓰지 않습니다. 같은 메시지가 일정 후보로 두 번 등록될 수 있습니다.
- DB 감시는 시작할 때 카카오톡 창을 잠깐 엽니다. 그 순간에 Rust로 읽으면 실패할 수 있으며, 잠시 뒤 다시 읽으면 됩니다.

## PC에서 확인하기

카카오톡에 로그인한 상태에서 PowerShell을 열고 exe가 있는 폴더에서 실행합니다. `나와의 채팅`으로 확인하는 것을 권장합니다. 읽는 동안에는 카카오톡 창이 잠깐 앞으로 나오므로 키보드와 마우스를 쓰지 말아 주세요. 닫힌 방을 읽으면 창이 잠깐 열려 메시지가 읽음으로 표시됩니다.

1. 기존 설정을 덮어쓰지 않도록 별도 테스트 설정을 만듭니다.

   ```powershell
   $testDir = New-Item -ItemType Directory -Path (Join-Path $env:TEMP ("kakao-" + [guid]::NewGuid()))
   $testConfig = Join-Path $testDir.FullName "config.json"
   '{"adapter": "win32", "rooms": []}' | Set-Content -Encoding ascii $testConfig
   ```

2. `나와의 채팅`을 별도 창으로 하나만 열고 등록합니다. 방 제목은 출력하지 않습니다.

   ```powershell
   .\hermes-kakao-mcp.exe --config $testConfig adopt-open-room --room-id self-test --self-chat
   ```

3. 서식이 있는 텍스트를 복사해 둔 뒤 속도와 결과를 확인합니다. 메시지 내용은 출력하지 않습니다.

   ```powershell
   .\hermes-kakao-mcp.exe --config $testConfig measure-room --room-id self-test
   ```

4. 채팅창을 닫고 3번을 한 번 더 실행합니다. 이번에는 방을 검색해서 여는 과정까지 확인합니다.

`same_result`가 `true`이고 `errors`가 모두 비어 있으면 정상입니다. `fast`는 새 대기 방식, `careful`은 Python 버전과 같은 대기 시간입니다. 복사해 둔 텍스트와 서식이 그대로 붙여넣어지는지도 확인해 주세요. 검사가 끝나면 방 제목이 들어 있는 테스트 폴더(`$testDir.FullName`)를 삭제하세요.

## 클립보드

읽는 동안 클립보드를 잠시 빌려 쓰고 원래대로 되돌립니다. Python 버전은 일반 텍스트만 되돌릴 수 있어서 서식이 있으면 `clipboard_complex`로 멈춥니다. Rust 버전은 브라우저나 터미널에서 복사한 서식 있는 텍스트도 서식까지 되돌립니다. 이미지, 파일, 또는 안전하게 되돌릴 수 없는 형식이 있으면 건드리지 않고 똑같이 멈추며, 오류의 `formats`에 그 형식의 이름만 표시합니다.

## 대기 시간

- 카카오톡의 상태를 볼 수 있는 단계는 준비되는 즉시 넘어가고, 볼 수 없는 단계만 짧게 기다립니다.
- 빈 내용이 복사되면 Python 버전의 대기 시간으로 한 번 더 읽습니다.
- 검색 결과가 나오기를 기다리는 0.6초는 줄이지 않았습니다. 너무 일찍 누르면 다른 방이 열려 읽음으로 표시될 수 있습니다.

## 빌드와 검증

```bash
cd rust
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
```

실제 Windows 클립보드를 비우는 테스트는 기본 검사에서 제외합니다. Windows CI에서는 일회용 환경에서 따로 실행합니다.

Python 버전과 같은 요청을 보내 응답을 비교하려면 저장소 루트에서 실행합니다.

```bash
python -m pip install -e ".[dev]"
python tests/compare_rust.py rust/target/release/hermes-kakao-mcp.exe
```

### Windows 배포용 묶음 만들기

Windows x64 MSVC 도구 모음과 PowerShell 7.3 이상에서 저장소 루트를 기준으로 실행합니다. `rust/release`가 이미 있으면 `-Destination`으로 새 폴더를 지정하세요.

```powershell
rustup component add rust-docs
pwsh -File .\rust\scripts\package.ps1
```

배포할 때는 생성된 폴더 전체를 압축합니다. `RUST-LICENSES.txt`에는 Windows 의존성과 SQLite의 고지가, `COPYRIGHT-library.html`에는 빌드에 사용한 Rust 표준 라이브러리의 고지가 들어 있습니다.
