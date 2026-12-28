# Remove hermes-kakao-mcp for the current user. Settings and state are kept
# unless -RemoveData is given.
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "hermes-kakao-mcp"),
    [switch]$RemoveData
)

$ErrorActionPreference = "Stop"
$Exe = Join-Path $InstallDir "hermes-kakao-mcp.exe"

$Running = @(Get-Process -Name "hermes-kakao-mcp" -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -eq $Exe })
if ($Running.Count -gt 0) {
    throw "hermes-kakao-mcp is running. Close the MCP client or watcher that uses it, then run this again."
}

$Removed = Test-Path -LiteralPath $Exe
# Only files this program creates, in case the folder holds something else.
$Names = @("hermes-kakao-mcp.exe", "uninstall.ps1")
if ($RemoveData) {
    $Names += @("config.json", "config.json.backup-*", "state\hermes-kakao.sqlite3*")
}
foreach ($Name in $Names) {
    Remove-Item -Path (Join-Path $InstallDir $Name) -Force -ErrorAction SilentlyContinue
}
foreach ($Directory in @((Join-Path $InstallDir "state"), $InstallDir)) {
    if ((Test-Path -LiteralPath $Directory) -and -not (Get-ChildItem -LiteralPath $Directory -Force)) {
        Remove-Item -LiteralPath $Directory
    }
}
if (Test-Path -LiteralPath $Exe) {
    throw "The program file could not be removed: $Exe"
}

[ordered]@{
    ok = $true
    removed = $Removed
    data_kept = Test-Path -LiteralPath (Join-Path $InstallDir "config.json")
} | ConvertTo-Json
