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

try {
    $First = Install
    Assert ($First.ok -and $First.config_created) "a first install creates config.json"
    $Server = $First.mcp_client_config.mcpServers."kakaotalk-local"
    Assert ((Test-Path -LiteralPath $Server.command) -and $Server.args[2] -eq "serve") "the client config points at the exe"

    $Marked = '{"adapter": "win32", "rooms": [{"id": "keep", "title": "keep"}]}'
    $Marked | Set-Content -LiteralPath $First.config -Encoding ascii
    $Second = Install
    Assert (-not $Second.config_created) "an update does not replace config.json"
    Assert ((Get-Content -Raw -LiteralPath $First.config).Trim() -eq $Marked) "an update keeps the rooms"

    $Info = New-Object Diagnostics.ProcessStartInfo
    $Info.FileName = $Server.command
    $Info.Arguments = '--config "' + $First.config + '" serve'
    $Info.UseShellExecute = $false
    $Info.RedirectStandardInput = $true
    $Process = [Diagnostics.Process]::Start($Info)
    $Refused = $false
    try { Install | Out-Null } catch { $Refused = $_.Exception.Message -like "*is running*" }
    $Process.StandardInput.Close()
    Assert $Refused "an update is refused while the server runs"
    Assert ($Process.WaitForExit(10000)) "the server stops when its client disconnects"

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
