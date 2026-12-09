#!/usr/bin/env pwsh
param(
    # Skip the ignored integration tests: they move the real default recording
    # device and master volume. CI and the push hook run with this switch, so
    # an unattended gate can never touch the machine's audio.
    [switch]$GateOnly,
    # Inner loop only: formatting and tests, no clippy or doctest compile.
    # Never the gate: a fast run is local feedback, CI still runs -GateOnly.
    [switch]$Fast,
    # Test-name substring for -Fast runs (e.g. -TestFilter wheel). A filter
    # that matches no test fails the run instead of passing green.
    [string]$TestFilter
)
$ErrorActionPreference = "Stop"
if ($Fast -and $GateOnly) { throw "-Fast and -GateOnly are mutually exclusive (inner loop vs full gate)" }
if ($TestFilter -and -not $Fast) { throw "-TestFilter requires -Fast: a filtered run is never the gate" }
Write-Host "== Audio Switcher Smoke =="

# 1. formatting first: it is the cheapest check and the only one whose failure a
#    later step can be blamed for (rustfmt is the single formatter; drift is a
#    review cost).
Write-Host "[1] cargo fmt --all -- --check"
cargo fmt --all -- --check
if ($LASTEXITCODE -ne 0) { throw "formatting drifted; run cargo fmt --all" }

# 2. the DPI manifest as checked in (build.rs embeds it; package.ps1 scans the
#    packaged exe for the same string).
Write-Host "[2] checking manifest PerMonitorV2"
if (!(Select-String -Path "audio-switcher.manifest" -Pattern "PerMonitorV2")) { throw "DPI manifest missing" }

# 3. unit tests. This compiles the lib, the bin and every test target, so it
#    replaces a separate `cargo build`. The fast tier compiles only the lib and
#    test targets (no doctests) and optionally filters by test name.
if ($Fast -and $TestFilter) {
    Write-Host "[3] cargo test --lib --tests $TestFilter (fast)"
    $output = @(cargo test --lib --tests $TestFilter 2>&1)
    $code = $LASTEXITCODE
    $output | ForEach-Object { Write-Host $_ }
    if ($code -ne 0) { throw "tests failed" }
    $ran = 0
    foreach ($line in $output) {
        if ("$line" -match 'running (\d+) tests') { $ran += [int]$Matches[1] }
    }
    if ($ran -eq 0) { throw "test filter '$TestFilter' matched no tests" }
} elseif ($Fast) {
    Write-Host "[3] cargo test --lib --tests (fast)"
    cargo test --lib --tests
    if ($LASTEXITCODE -ne 0) { throw "tests failed" }
} else {
    Write-Host "[3] cargo test"
    cargo test
    if ($LASTEXITCODE -ne 0) { throw "tests failed" }
}

# 4. the ignored integration tests: skipped by the unattended gate, fatal when
#    run explicitly (a failure there is a real failure).
if ($GateOnly -or $Fast) {
    Write-Host "[4] skipped: the ignored tests move real audio devices (only a bare run includes them)"
} else {
    Write-Host "[4] cargo test -- --ignored (integration)"
    cargo test -- --ignored
    if ($LASTEXITCODE -ne 0) { throw "integration tests failed" }
}

# 5. clippy (respects Cargo.toml lints; -D warnings so style/perf warnings cannot
#    accumulate silently: the Cargo.toml groups emit warnings, not errors).
#    The fast tier skips it: clippy re-checks every target under a second
#    driver, which is the gate's job, not the inner loop's.
if ($Fast) {
    Write-Host "[5] skipped (-Fast): clippy runs in the full gate"
} else {
    Write-Host "[5] cargo clippy --all-targets -- -D warnings"
    cargo clippy --all-targets -- -D warnings
    if ($LASTEXITCODE -ne 0) { throw "clippy failed" }
}
Write-Host "Smoke PASSED"
