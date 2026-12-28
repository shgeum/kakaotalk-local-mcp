# Install, reinstall and uninstall a release folder in a temporary directory.
# Run: powershell -File tests/test_install.ps1 <release folder>
param([Parameter(Mandatory)][string]$Release)

$ErrorActionPreference = "Stop"
# Spaces and non-ASCII names occur in real user folders.
$Name = "kakao test " + [char]0xD55C + [char]0xAE00 + " " + [guid]::NewGuid()
$Target = Join-Path ([IO.Path]::GetTempPath()) $Name

function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw "FAILED: $Message" }
    Write-Host "ok: $Message"
}
function Install([string]$ImportConfig) {
    & (Join-Path $Release "install.ps1") -InstallDir $Target -ImportConfig $ImportConfig |
        Out-String | ConvertFrom-Json
}
function Invoke-McpRequest([string]$Request) {
    $Process.StandardInput.WriteLine($Request)
    $Line = $Process.StandardOutput.ReadLineAsync()
    if (-not $Line.Wait(10000) -or -not $Line.Result) { throw "No MCP response" }
    $Response = $Line.Result | ConvertFrom-Json
    if ($Response.error) { throw "MCP request failed" }
    $Response.result
}

try {
    $Licenses = Get-Content -LiteralPath (Join-Path $Release "RUST-LICENSES.txt") -Raw
    Assert ($Licenses -match "===== rmcp " -and $Licenses -match "===== ctrlc " -and
        $Licenses -match "--- SQLite " -and $Licenses -match "LICENSE-UNICODE") "the release includes dependency notices"
    Assert ((Get-Item -LiteralPath (Join-Path $Release "COPYRIGHT-library.html")).Length -gt 0) "the Rust standard library notices are included"

    $First = Install
    Assert ($First.ok -and $First.config_created) "a first install creates config.json"
    $Server = $First.mcp_client_config.mcpServers."kakaotalk-local"
    Assert ((Test-Path -LiteralPath $Server.command) -and $Server.args[2] -eq "serve") "the client config points at the exe"

    $Marked = '{"adapter":"mock","rooms":[{"id":"keep","title":"Demo"}],"mock_transcripts":{"Demo":"[Guest] [10:00] Hello"}}'
    $Marked | Set-Content -LiteralPath $First.config -Encoding ascii
    $Second = Install
    Assert (-not $Second.config_created) "an update does not replace config.json"
    Assert ((Get-Content -Raw -LiteralPath $First.config).Trim() -eq $Marked) "an update keeps the rooms"

    $Info = New-Object Diagnostics.ProcessStartInfo
    $Info.FileName = $Server.command
    $Info.Arguments = '--config "' + $First.config + '" serve'
    $Info.UseShellExecute = $false
    $Info.RedirectStandardInput = $true
    $Info.RedirectStandardOutput = $true
    $Info.StandardOutputEncoding = [Text.Encoding]::UTF8
    $Process = [Diagnostics.Process]::Start($Info)
    try {
        $Init = Invoke-McpRequest '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"install-test","version":"1"}}}'
        Assert ($Init.protocolVersion -eq "2025-06-18") "the installed server initializes"
        $Process.StandardInput.WriteLine('{"jsonrpc":"2.0","method":"notifications/initialized"}')
        $List = Invoke-McpRequest '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}'
        Assert ($List.tools.Count -eq 8 -and -not ($List.tools.name -match "reply|operation_status")) "only the eight read-only tools are listed"
        $Read = Invoke-McpRequest '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"kakao_read_room","arguments":{"room_id":"keep"}}}'
        Assert ($Read.structuredContent.ok -and $Read.structuredContent.messages[0].text -eq "Hello") "the installed server reads a synthetic room"
        $Refused = $false
        try { Install | Out-Null } catch { $Refused = $_.Exception.Message -like "*is running*" }
        Assert $Refused "an update is refused while the server runs"
    } finally {
        $Process.StandardInput.Close()
        if (-not $Process.WaitForExit(10000)) {
            $Process.Kill()
            throw "The test server did not stop"
        }
    }
    Assert ($Process.ExitCode -eq 0) "the server stops cleanly when its client disconnects"

    "mine" | Set-Content -LiteralPath (Join-Path $Target "notes.txt")
    $Kept = & (Join-Path $Target "uninstall.ps1") -InstallDir $Target | Out-String | ConvertFrom-Json
    Assert ($Kept.removed -and $Kept.data_kept) "uninstalling keeps the settings"
    & (Join-Path $Release "uninstall.ps1") -InstallDir $Target -RemoveData | Out-Null
    Assert (-not (Test-Path -LiteralPath $First.config)) "-RemoveData removes the settings"
    Assert (Test-Path -LiteralPath (Join-Path $Target "notes.txt")) "unrelated files are never removed"

    $Source = Join-Path $Target "source.json"
    $Marked | Set-Content -LiteralPath $Source -Encoding ascii
    $Imported = Install $Source
    Assert ((Get-Content -Raw -LiteralPath $Imported.config).Trim() -eq $Marked) "an existing config.json can be imported"

    $Shared = & (Join-Path $Release "install.ps1") -InstallDir $Target -UseConfig $Source |
        Out-String | ConvertFrom-Json
    Assert (-not $Shared.config_created -and $Shared.config -eq $Source) "a Python config.json can be shared in place"
    Assert ($Shared.mcp_client_config.mcpServers."kakaotalk-local".args[1] -eq $Source) "the client config points at the shared config.json"
} finally {
    Remove-Item -LiteralPath $Target -Recurse -Force -ErrorAction SilentlyContinue
}
