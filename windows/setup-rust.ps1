<#
.SYNOPSIS
  Installs a private Rust toolchain under .toolchains\rust (next to this script) for build.ps1.
  Does not change PATH, the registry, or anything outside that folder.
#>
param([string]$RustRoot = (Join-Path $PSScriptRoot '.toolchains\rust'))
$ErrorActionPreference = 'Stop'
$env:RUSTUP_HOME = Join-Path $RustRoot 'rustup'
$env:CARGO_HOME = Join-Path $RustRoot 'cargo'
New-Item -ItemType Directory -Force -Path $RustRoot | Out-Null
$init = Join-Path $RustRoot 'rustup-init.exe'
if (-not (Test-Path $init)) {
    Invoke-WebRequest -UseBasicParsing -Uri 'https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe' -OutFile $init
}
& $init -y --no-modify-path --profile minimal --default-toolchain 1.100.0 --default-host x86_64-pc-windows-msvc
if ($LASTEXITCODE -ne 0) { throw "rustup-init failed with exit code $LASTEXITCODE" }
& (Join-Path $env:CARGO_HOME 'bin\rustc.exe') --version
