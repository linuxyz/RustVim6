# CI gate for RustVim. Runs every check the milestone plan requires and fails
# on the first regression:
#   1. formatting         cargo fmt --all -- --check
#   2. lints              cargo clippy --offline --all-targets (zero warnings)
#   3. tests              cargo test --offline
#   4. dependencies       cargo tree (workspace crates, unicode-width, memmap2, winapi)
#   5. coverage tables    cargo run -p rvim-tools -- coverage --check
#   6. batch smoke        scripts/smoke.ps1
#
# Usage:  pwsh -File scripts/ci.ps1 [-SkipSmoke] [-AllowlistOnly]
param(
    [switch]$SkipSmoke,
    [switch]$AllowlistOnly
)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

function Invoke-Gate([string]$name, [scriptblock]$body) {
    Write-Host "=== $name ===" -ForegroundColor Cyan
    & $body
    if ($LASTEXITCODE -ne 0) {
        Write-Host "GATE FAILED: $name (exit $LASTEXITCODE)" -ForegroundColor Red
        exit $LASTEXITCODE
    }
}

# The Vim baseline (reference/vim, ~57 MB) is not versioned: the runtime-script
# tests, the coverage corpus and two smoke scenarios need it. Fetch it once.
if (-not $AllowlistOnly -and -not (Test-Path 'reference/vim/runtime/filetype.vim')) {
    Write-Host '=== fetch reference/vim (not versioned) ===' -ForegroundColor Cyan
    pwsh -NoProfile -File scripts/fetch-reference.ps1
    if ($LASTEXITCODE -ne 0) {
        Write-Host 'cannot fetch reference/vim; see docs/ARCH.md section 8' -ForegroundColor Red
        exit 1
    }
}

# Populate the registry cache first. Later steps stay offline, but a clean
# runner does not have memmap2/libc until this fetch.
Invoke-Gate 'cargo fetch' { cargo fetch --locked }

function Test-DependencyAllowlist {
    $tree = cargo tree --offline --prefix none 2>&1
    if ($LASTEXITCODE -ne 0) {
        $tree | Write-Host
        exit 1
    }
    $external = $tree | Where-Object { $_ -match '^[a-zA-Z0-9_]' } |
        Where-Object { $_ -notmatch '^rvim' } |
        Where-Object { $_ -notmatch '^\(' } |
        Where-Object { $_ -notmatch '^#' } |
        ForEach-Object { ($_ -split ' ')[0] } |
        Sort-Object -Unique
    # unicode-width: CJK cells. memmap2/libc: file mappings above 64 MiB.
    # winapi: Windows GUI only.
    $allowed = @(
        'libc',
        'memmap2',
        'unicode-width',
        'winapi',
        'winapi-i686-pc-windows-gnu',
        'winapi-x86_64-pc-windows-gnu'
    )
    $external = $external | Where-Object { $allowed -notcontains $_ }
    if ($external) {
        Write-Host "third-party crates found: $($external -join ', ')" -ForegroundColor Red
        exit 1
    }
}

# Tests and scripts must not embed this machine's checkout path. A hard-coded
# absolute path passed locally and made the first real CI test run fail.
function Test-NoMachinePaths {
    $hits = git grep -n -E 'C:[\\/]{1,2}BUILD|D:[\\/]{1,2}a[\\/]' -- '*.rs' '*.ps1' '*.md' '*.toml' 2>&1
    $code = $LASTEXITCODE
    if ($code -eq 0) {
        Write-Host 'machine-specific path found in tracked files:' -ForegroundColor Red
        $hits | Write-Host
        exit 1
    }
    if ($code -ne 1) {
        Write-Host "git grep failed (exit $code): $hits" -ForegroundColor Red
        exit 1
    }
    # git grep exits 1 when nothing matched: that is the success case here, and
    # the caller must not see it as a failing command.
    $global:LASTEXITCODE = 0
}

if ($AllowlistOnly) {
    Invoke-Gate 'dependency allowlist' { Test-DependencyAllowlist }
    Invoke-Gate 'no machine-specific paths' { Test-NoMachinePaths }
    Write-Host 'ALLOWLIST PASSED' -ForegroundColor Green
    exit 0
}

Invoke-Gate 'cargo fmt --check' { cargo fmt --all -- --check }
Invoke-Gate 'cargo clippy' { cargo clippy --offline --all-targets -- -D warnings }
Invoke-Gate 'cargo test' { cargo test --offline }

Invoke-Gate 'dependency allowlist' { Test-DependencyAllowlist }
Invoke-Gate 'no machine-specific paths' { Test-NoMachinePaths }

Invoke-Gate 'coverage tables up to date' { cargo run --offline -q -p rvim-tools -- coverage --check }

if (-not $SkipSmoke) {
    Invoke-Gate 'batch smoke scenarios' { pwsh -NoProfile -File scripts/smoke.ps1 }
}

Write-Host 'ALL GATES PASSED' -ForegroundColor Green
