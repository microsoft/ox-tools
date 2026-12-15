# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

#Requires -Version 7.4

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Set-StrictMode -Version Latest

foreach ($tool in @('rustc', 'just')) {
    $null = Get-Command $tool -CommandType Application -ErrorAction Stop
}
$justVersion = & just --version
if ($justVersion -notmatch '^just (\d+\.\d+\.\d+)' -or [version]$Matches[1] -lt [version]'1.53.0') {
    throw "Requires just 1.53.0 or newer; found $justVersion"
}

$fixture = Join-Path ([System.IO.Path]::GetTempPath()) ('anvil O''Brien & $diff ' + [guid]::NewGuid().ToString('N'))
$null = New-Item -ItemType Directory -Path $fixture
try {
    $suffix = if ($IsWindows) { '.exe' } else { '' }
    $binary = Join-Path $fixture "mutants-diff-system-test$suffix"
    & rustc --edition 2024 --crate-name anvil_mutants_diff_system_test `
        (Join-Path $PSScriptRoot 'anvil-system-tests/mutants_diff.rs') -o $binary
    & $binary $fixture
} finally {
    Remove-Item -LiteralPath $fixture -Recurse -Force
}

Write-Output 'PASS: mutation recipe system tests'
