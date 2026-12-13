# Re-emit cargo-test failures as GitHub workflow annotations.
#
# Job logs on this repository need a signed-in session, but annotations are
# readable through the public checks API, so a red CI run stays diagnosable.
# Called from the workflow's test steps with the captured test output.
param([string]$Path = 'test-output.txt')

$ErrorActionPreference = 'Stop'
if (-not (Test-Path -LiteralPath $Path)) {
    Write-Host "::error title=test-output-missing::expected $Path"
    exit 0
}
$lines = Get-Content -LiteralPath $Path
$failing = @()
for ($i = 0; $i -lt $lines.Count; $i++) {
    if ($lines[$i] -notmatch '^---- (.+) stdout ----$') { continue }
    $name = $Matches[1]
    $failing += $name
    # The panic/assertion text follows the header; keep it short enough that
    # every annotation fits the API limits.
    $body = @()
    for ($j = $i + 1; $j -lt $lines.Count -and $body.Count -lt 4; $j++) {
        if ($lines[$j] -match '^\s*$') { break }
        $body += $lines[$j].Trim()
    }
    Write-Host ("::error title=$name::" + ($body -join ' | '))
}
if ($failing.Count -eq 0) {
    # Not a per-test failure (compile error, harness failure): attach the tail.
    $tail = ($lines | Select-Object -Last 40) -join [Environment]::NewLine
    Write-Host ("::error title=test-run-failed::" + $tail)
} else {
    Write-Host ("::notice::failing tests: " + ($failing -join ', '))
}
