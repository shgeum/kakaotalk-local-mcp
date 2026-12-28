# Install or update hermes-kakao-mcp.exe for the current user, without admin rights.
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "hermes-kakao-mcp"),
    # Start from an existing config.json. Ignored when one is already installed.
    [string]$ImportConfig,
    # Share the config.json of a Python installation, where it is, instead of a copy.
    [string]$UseConfig
)

$ErrorActionPreference = "Stop"
$Exe = Join-Path $InstallDir "hermes-kakao-mcp.exe"
$Config = if ($UseConfig) {
    (Resolve-Path -LiteralPath $UseConfig).ProviderPath
} else {
    Join-Path $InstallDir "config.json"
}

$Running = @(Get-Process -Name "hermes-kakao-mcp" -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -eq $Exe })
if ($Running.Count -gt 0) {
    throw "hermes-kakao-mcp is running. Close the MCP client or watcher that uses it, then run this again."
}

New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
foreach ($File in @("hermes-kakao-mcp.exe", "uninstall.ps1")) {
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot $File) -Destination $InstallDir -Force
    # Downloaded files are marked as coming from the internet, which blocks scripts.
    Unblock-File -LiteralPath (Join-Path $InstallDir $File)
}

$ConfigCreated = -not (Test-Path -LiteralPath $Config)
if ($ConfigCreated) {
    if ($ImportConfig) {
        Copy-Item -LiteralPath $ImportConfig -Destination $Config
    } else {
        '{"adapter": "win32", "rooms": []}' | Set-Content -LiteralPath $Config -Encoding ascii
    }
}

$Report = & $Exe --config $Config validate-config
if ($LASTEXITCODE -ne 0) {
    throw "The program is installed, but its config.json is not valid: $Report"
}

$Client = [ordered]@{
    mcpServers = [ordered]@{
        "kakaotalk-local" = [ordered]@{
            command = $Exe
            args = @("--config", $Config, "serve")
        }
    }
}
[ordered]@{
    ok = $true
    exe = $Exe
    config = $Config
    config_created = $ConfigCreated
    mcp_client_config = $Client
} | ConvertTo-Json -Depth 6
