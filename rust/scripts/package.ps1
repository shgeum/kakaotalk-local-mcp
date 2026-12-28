#Requires -Version 7.3
# Assemble the Windows x64 distribution from the same locked build used by CI.
param([string]$Destination = (Join-Path $PSScriptRoot "..\release"))

$ErrorActionPreference = "Stop"
$Target = "x86_64-pc-windows-msvc"
$OutputDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Destination)
if (Test-Path -LiteralPath $OutputDir) {
    throw "Choose a new -Destination to avoid packaging unrelated files."
}

Push-Location (Join-Path $PSScriptRoot "..")
try {
    $Compiler = rustc -vV
    if ($LASTEXITCODE -or "host: $Target" -notin $Compiler) {
        throw "Use the Windows x64 MSVC Rust toolchain."
    }
    $Sysroot = rustc --print sysroot
    $StdNotice = Join-Path $Sysroot "share/doc/rust/COPYRIGHT-library.html"
    if (-not (Test-Path -LiteralPath $StdNotice -PathType Leaf)) {
        throw "Install the standard library notices with rustup component add rust-docs."
    }
    # Strip local paths from panic locations too. Append to the target flags
    # in .cargo/config.toml so the static C runtime stays enabled.
    $CargoHome = $env:CARGO_HOME ?? (Join-Path $HOME ".cargo")
    $Flags = @(
        "--remap-path-prefix=$HOME=/user"
        "--remap-path-prefix=$CargoHome=/cargo"
        "--remap-path-prefix=$Sysroot=/rust"
        "--remap-path-prefix=$PWD=/source"
    ) | ConvertTo-Json -AsArray -Compress
    cargo build --locked --release --config "target.$Target.rustflags=$Flags"
    if ($LASTEXITCODE) { throw "Release build failed." }

    # metadata includes dev/build dependencies. Select the normal dependency
    # tree for this platform, keeping different versions of a crate separate.
    $Metadata = cargo metadata --locked --format-version 1 --filter-platform $Target |
        ConvertFrom-Json -AsHashtable
    if ($LASTEXITCODE) { throw "Cannot read cargo metadata." }
    $Tree = cargo tree --locked --target $Target --edges normal --prefix none --format "{p}"
    if ($LASTEXITCODE -or $Tree.Count -lt 2) { throw "Cannot read the dependency tree." }
    $Dependencies = $Tree | Select-Object -Skip 1 | ForEach-Object {
        if ($_ -notmatch '^(\S+) v(\S+)') { throw "Unexpected cargo tree entry: $_" }
        "$($Matches[1]) $($Matches[2])"
    } | Sort-Object -Unique

    # Exact versions, so that an update is reviewed again.
    $WithoutFile = "adobe-cmap-parser 0.4.1", "pdf-extract 0.12.1", "type1-encoding-parser 0.1.1"

    $Notices = [Text.StringBuilder]::new()
    [void]$Notices.AppendLine("Windows dependencies ($Target) - $($Compiler[0])")
    [void]$Notices.AppendLine("For the Rust standard library see COPYRIGHT-library.html.")
    foreach ($Id in $Dependencies) {
        $Packages = @($Metadata.packages | Where-Object { "$($_.name) $($_.version)" -ceq $Id })
        if ($Packages.Count -ne 1) { throw "Cannot identify a unique package for $Id." }
        $Package = $Packages[0]
        $Root = Split-Path -LiteralPath $Package.manifest_path
        $Files = Get-ChildItem -LiteralPath $Root -File | Where-Object {
            $_.Name -match '^(LICENSE|LICENCE|COPYRIGHT|COPYING|NOTICE|UNLICENSE)([._-]|$)'
        } | Sort-Object Name
        if (-not $Files -and $Id -cin $WithoutFile -and $Package.license -ceq "MIT") {
            $Files = Get-Item -LiteralPath (Join-Path $PSScriptRoot "licenses-mit.txt")
        } elseif (-not ($Files.Name -match '^(LICEN[CS]E|COPYING|UNLICENSE)') -or -not $Package.license) {
            throw "Review missing license information for $Id."
        }
        [void]$Notices.AppendLine("`n===== $Id ($($Package.license)) =====")
        foreach ($File in $Files) {
            $Body = Get-Content -LiteralPath $File.FullName -Raw -Encoding utf8
            if ([string]::IsNullOrWhiteSpace($Body)) { throw "Empty notice in $Id." }
            [void]$Notices.AppendLine("`n--- $($File.Name) ---`n$Body")
        }
        if ($Package.name -eq "libsqlite3-sys") {
            # The bundled SQLite C library has its own notice in sqlite3.h.
            $Header = Get-Content -LiteralPath (Join-Path $Root "sqlite3/sqlite3.h") -Raw
            if ($Header -notmatch '(?s)\A(/\*.*?disclaims copyright.*?\*/).*?#define SQLITE_VERSION\s+"([^"]+)"') {
                throw "Review the bundled SQLite notice."
            }
            [void]$Notices.AppendLine("`n--- SQLite $($Matches[2]) ---`n$($Matches[1])")
        }
    }

    $Exe = Join-Path $Metadata.target_directory "release/hermes-kakao-mcp.exe"
    New-Item -ItemType Directory -Path $OutputDir | Out-Null
    Copy-Item -LiteralPath $Exe, "scripts/install.ps1", "scripts/uninstall.ps1",
        "README.md", "../LICENSE", "../THIRD_PARTY_NOTICES.md", $StdNotice -Destination $OutputDir
    Set-Content -LiteralPath (Join-Path $OutputDir "RUST-LICENSES.txt") -Value $Notices.ToString() -Encoding utf8
    Write-Host "Packaged $($Dependencies.Count) dependency notices and the Rust standard library notices."
} finally {
    Pop-Location
}
