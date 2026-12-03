<#
.SYNOPSIS
  Builds GpuTune.exe (the general NVIDIA GPU tuner) into windows\out.
.DESCRIPTION
  Needs Rust with the MSVC target (rustup on PATH, or the private toolchain
  setup-rust.ps1 installs under .toolchains\rust) and Visual Studio 2022
  Build Tools (link.exe). Nothing is installed or run.
#>
param(
    [string]$Out = (Join-Path $PSScriptRoot 'out'),
    [string]$RustRoot = (Join-Path $PSScriptRoot '.toolchains\rust'),
    [switch]$SkipTests
)
$ErrorActionPreference = 'Continue'  # cargo writes progress to stderr; exit codes are checked below
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$private = Join-Path $RustRoot 'cargo\bin\cargo.exe'
if (Test-Path $private) {
    $env:RUSTUP_HOME = Join-Path $RustRoot 'rustup'
    $env:CARGO_HOME = Join-Path $RustRoot 'cargo'
    $env:PATH = (Join-Path $env:CARGO_HOME 'bin') + ';' + $env:PATH
    $cargo = $private
} else {
    $cargo = (Get-Command cargo.exe -ErrorAction SilentlyContinue).Source
    if (-not $cargo) { throw 'Rust not found: install rustup, or run setup-rust.ps1' }
}
$env:CARGO_TARGET_DIR = Join-Path $Out 'cargo-target-gputune'
Push-Location (Join-Path $PSScriptRoot 'gpu-tune')
try {
    & $cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }
    if (-not $SkipTests) {
        & $cargo test --release
        if ($LASTEXITCODE -ne 0) { throw "cargo test failed ($LASTEXITCODE)" }
    }
    Copy-Item (Join-Path $env:CARGO_TARGET_DIR 'release\GpuTune.exe') $Out -Force
} finally { Pop-Location }
Write-Host "GpuTune.exe -> $Out"
