# CI-equivalent preflight for RustVim.
#
# The workflow's gates are easy to pass on a warm developer machine and still
# fail on a fresh runner. This script reproduces the runner's conditions
# locally, then runs the same gates:
#
#   * a fresh checkout built from tracked files only (no target/, no reference/
#     leftovers), staged on a different drive letter than the temp directory
#     when `subst` can allocate one;
#   * `reference/vim` copied in as `fetch-reference.ps1` would leave it, while
#     the v9.2 reference is deliberately absent (CI never fetches it);
#   * an empty TEMP/TMP outside the checkout;
#   * a PATH without developer tools: no `vim`, no `patch`, no MSYS bin
#     directories;
#   * `--no-fail-fast`, so one run reports every failing test.
#
# Usage:
#   pwsh -NoProfile -File scripts/ci-simulate.ps1
#   pwsh -NoProfile -File scripts/ci-simulate.ps1 -KeepWorkspace   # keep the tree
#   pwsh -NoProfile -File scripts/ci-simulate.ps1 -WithReleasePackage
#
# Exit code is 0 only when every gate passes, so it can gate a push.
param(
    [switch]$KeepWorkspace,
    [switch]$WithReleasePackage,
    # Optional base directory for the staged checkout. Put it on a different
    # drive than %TEMP% to exercise cross-drive path handling.
    [string]$BaseDir
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo
$pwshExe = (Get-Process -Id $PID).Path
if (-not $pwshExe) { $pwshExe = 'pwsh' }

$runId = [guid]::NewGuid().ToString('N').Substring(0, 8)
$tempRoot = Join-Path $env:TEMP "rvim-ci-temp-$runId"
$stageRoot = $null
$crossDrive = $false
if ($BaseDir) {
    $stageRoot = Join-Path $BaseDir "rvim-ci-sim-$runId"
    $crossDrive = (Split-Path -Qualifier $stageRoot) -ne (Split-Path -Qualifier $env:TEMP)
} else {
    # A checkout and a temp directory on different drives is what exposed the
    # cross-drive path bugs; prefer any other writable drive.
    foreach ($candidate in @('D:\', 'E:\', 'F:\', 'G:\')) {
        if (-not (Test-Path -LiteralPath $candidate -PathType Container)) { continue }
        $probe = Join-Path $candidate "rvim-ci-probe-$runId"
        try {
            New-Item -ItemType Directory -Path $probe -ErrorAction Stop | Out-Null
            Remove-Item -LiteralPath $probe -Recurse -Force
            $stageRoot = Join-Path $candidate "rvim-ci-sim-$runId"
            $crossDrive = $true
            break
        } catch {}
    }
}
if (-not $stageRoot) { $stageRoot = Join-Path $env:TEMP "rvim-ci-sim-$runId" }
$work = Join-Path $stageRoot 'src'
$ciTemp = Join-Path $tempRoot 'temp'
$failures = [System.Collections.Generic.List[string]]::new()
$saved = @{
    Location = (Get-Location).Path
    Path     = $env:PATH
    Temp     = $env:TEMP
    Tmp      = $env:TMP
    Target   = $env:CARGO_TARGET_DIR
    RefVim   = $env:RVIM_REFERENCE_VIM
}

function Step([string]$name, [scriptblock]$body) {
    Write-Host "=== $name ===" -ForegroundColor Cyan
    $global:LASTEXITCODE = 0
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    & $body
    $code = $LASTEXITCODE
    $sw.Stop()
    if ($code -eq 0) {
        Write-Host ("PASS  {0}  ({1:N1}s)" -f $name, $sw.Elapsed.TotalSeconds) -ForegroundColor Green
    } else {
        Write-Host ("FAIL  {0}  (exit {1})" -f $name, $code) -ForegroundColor Red
        $script:failures.Add($name)
    }
}

function Get-ExternalCrates {
    $tree = & cargo tree --offline --prefix none 2>&1
    if ($LASTEXITCODE -ne 0) { throw "cargo tree failed: $tree" }
    # unicode-width: CJK cells. memmap2/libc: file mappings above 64 MiB.
    # winapi: Windows GUI only.
    $allowed = @(
        'libc', 'memmap2', 'unicode-width', 'winapi',
        'winapi-i686-pc-windows-gnu', 'winapi-x86_64-pc-windows-gnu'
    )
    $external = $tree |
        Where-Object { $_ -match '^[a-zA-Z0-9_]' } |
        Where-Object { $_ -notmatch '^rvim' } |
        Where-Object { $_ -notmatch '^\(' } |
        Where-Object { $_ -notmatch '^#' } |
        ForEach-Object { ($_ -split ' ')[0] } |
        Sort-Object -Unique |
        Where-Object { $allowed -notcontains $_ }
    return $external
}

function Find-MachinePaths([string]$root) {
    $hits = Get-ChildItem -LiteralPath $root -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -notmatch '\\reference\\|\\target\\' -and $_.Extension -in '.rs', '.ps1', '.md', '.toml' } |
        Select-String -Pattern 'C:[\\/]{1,2}BUILD|D:[\\/]{1,2}a[\\/]'
    return $hits
}

try {
    Write-Host "=== staging a fresh checkout in $work ===" -ForegroundColor Cyan
    New-Item -ItemType Directory -Path $work -Force | Out-Null
    New-Item -ItemType Directory -Path $ciTemp -Force | Out-Null
    # Only tracked files: exactly what a runner's checkout contains.
    $tracked = & git -C $repo ls-files
    if ($LASTEXITCODE -ne 0) { throw 'git ls-files failed; run this from the repository' }
    foreach ($file in $tracked) {
        $destination = Join-Path $work $file
        $parent = Split-Path -Parent $destination
        if (-not (Test-Path -LiteralPath $parent)) {
            New-Item -ItemType Directory -Path $parent -Force | Out-Null
        }
        Copy-Item -LiteralPath (Join-Path $repo $file) -Destination $destination -Force
    }
    $reference = Join-Path $repo 'reference\vim'
    if (Test-Path -LiteralPath $reference) {
        New-Item -ItemType Directory -Path (Join-Path $work 'reference') -Force | Out-Null
        Copy-Item -LiteralPath $reference -Destination (Join-Path $work 'reference\vim') -Recurse -Force
    } else {
        Write-Host 'WARNING: reference/vim missing; runtime tests will skip. Run scripts/fetch-reference.ps1 first.' -ForegroundColor Yellow
    }
    # The v9.2 reference is only fetched by the conformance script, never by CI.
    if (Test-Path -LiteralPath (Join-Path $work 'reference\vim9-v9.2.1398')) {
        Remove-Item -LiteralPath (Join-Path $work 'reference\vim9-v9.2.1398') -Recurse -Force
    }

    $runRoot = $work
    if ($crossDrive) {
        Write-Host "staged on $(Split-Path -Qualifier $work) with temp on $(Split-Path -Qualifier $env:TEMP)" -ForegroundColor Cyan
    } else {
        Write-Host 'note: no writable second drive; cross-drive path handling is NOT exercised (pass -BaseDir on another drive)' -ForegroundColor Yellow
    }

    # Restrict PATH like a runner image: drop developer tool directories (plain
    # `vim`, `patch`, MSYS bin), but keep the compiler toolchain entries
    # (MSVC/Windows SDK) because the runner has them too.
    $devToolDirs = 'w64devkit', '\\Git\\usr\\bin', '\\msys', 'mingw64', 'mingw32', 'Strawberry', 'Python'
    $pathParts = $saved.Path -split ';' | Where-Object {
        $entry = $_
        $entry -and (Test-Path -LiteralPath $entry) -and
        -not ($devToolDirs | Where-Object { $entry -match $_ })
    }
    $env:PATH = ($pathParts -join ';')
    $env:TEMP = $ciTemp
    $env:TMP = $ciTemp
    $env:CARGO_TARGET_DIR = Join-Path $runRoot 'target'
    $env:RVIM_REFERENCE_VIM = $null
    Set-Location $runRoot

    Step 'cargo fetch (offline, warm cache)' {
        & cargo fetch --offline --locked
    }
    if ($WithReleasePackage) {
        Step 'cargo build --release' { & cargo build --release --locked }
    }
    Step 'cargo fmt --check' { & cargo fmt --all -- --check }
    Step 'cargo clippy' { & cargo clippy --offline --all-targets -- -D warnings }
    Step 'cargo test (no fail fast)' { & cargo test --offline --no-fail-fast }
    Step 'dependency allowlist' {
        $external = Get-ExternalCrates
        if ($external) {
            Write-Host ("third-party crates found: " + ($external -join ', ')) -ForegroundColor Red
            $global:LASTEXITCODE = 1
        }
    }
    Step 'no machine-specific paths' {
        $hits = Find-MachinePaths $runRoot
        if ($hits) {
            $hits | ForEach-Object { Write-Host ($_.Path + ':' + $_.LineNumber + ': ' + $_.Line) -ForegroundColor Red }
            $global:LASTEXITCODE = 1
        }
    }
    Step 'coverage --check' { & cargo run --offline -q -p rvim-tools -- coverage --check }
    Step 'coverage --check accepts CRLF checkouts' {
        # The workflow failed once because the runner's checkout converted the
        # generated table to CRLF; keep that regression covered.
        $doc = Join-Path $runRoot 'docs\COVERAGE.md'
        Copy-Item -LiteralPath $doc -Destination "$doc.lf-bak" -Force
        $text = ((Get-Content -LiteralPath $doc -Raw) -replace "`r`n", "`n") -replace "`n", "`r`n"
        [System.IO.File]::WriteAllText($doc, $text, (New-Object System.Text.UTF8Encoding($false)))
        & cargo run --offline -q -p rvim-tools -- coverage --check
        $code = $LASTEXITCODE
        Move-Item -LiteralPath "$doc.lf-bak" -Destination $doc -Force
        $global:LASTEXITCODE = $code
    }
    if ($WithReleasePackage) {
        Step 'package (windows x64)' {
            & $pwshExe -NoProfile -File (Join-Path $runRoot 'scripts\package.ps1') -SkipBuild -Target windows -Architecture x64
        }
        Step 'packaged offline help' {
            $stage = Get-ChildItem -LiteralPath (Join-Path $runRoot 'target\dist') -Directory -Filter 'rvim-*-windows-x64' |
                Select-Object -First 1 -ExpandProperty FullName
            if (-not $stage) { throw 'package staging directory missing' }
            & $pwshExe -NoProfile -File (Join-Path $runRoot 'scripts\test-package.ps1') -PackageRoot $stage
        }
    }
} finally {
    Set-Location $saved.Location
    $env:PATH = $saved.Path
    $env:TEMP = $saved.Temp
    $env:TMP = $saved.Tmp
    if ($null -eq $saved.Target) { Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue } else { $env:CARGO_TARGET_DIR = $saved.Target }
    if ($null -eq $saved.RefVim) { Remove-Item Env:RVIM_REFERENCE_VIM -ErrorAction SilentlyContinue } else { $env:RVIM_REFERENCE_VIM = $saved.RefVim }
    if ($KeepWorkspace) {
        Write-Host "workspace kept: $stageRoot (temp: $tempRoot)" -ForegroundColor Yellow
    } else {
        Remove-Item -LiteralPath $stageRoot -Recurse -Force -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-Host ''
if ($failures.Count -gt 0) {
    Write-Host ("CI SIMULATION FAILED: " + ($failures -join ', ')) -ForegroundColor Red
    exit 1
}
Write-Host 'CI SIMULATION PASSED — same gates, runner-like conditions' -ForegroundColor Green
