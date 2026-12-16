# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

#Requires -Version 7.6

# Run from the repository root: pwsh -NoProfile -File .\scripts\test-release-crate.ps1
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$releaseScript = Join-Path $PSScriptRoot 'release-crate.ps1'
$tokens = $null
$parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($releaseScript, [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count -ne 0) { throw ($parseErrors -join "`n") }
$function = $ast.Find({
    param($node)
    $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $node.Name -eq 'Update-WorkspaceDependencyVersions'
}, $true)
if ($null -eq $function) { throw 'Missing workspace dependency version updater' }
. ([scriptblock]::Create($function.Extent.Text))
$dependencies = @'
[workspace.metadata.release-history]
previous = { package = "sample", version = "0.1.0" }
sample = { version = "=0.1.0" }
[workspace.dependencies]
sample = { path = "crates/sample", version = "=0.1.0" }
renamed = { package = "sample", path = "crates/sample", version = "=0.1.0" }
reordered = { version = "0.1.0", package = "sample", path = "crates/sample" }
"quoted-alias" = { package = "sample", version = "=0.1.0" }
'literal-alias' = { version = '0.1.0', package = 'sample' }
literal-package = { package = 'sample', version = '=0.1.0' }
quoted-package-key = { "package" = "sample", version = "=0.1.0" }
literal-package-key = { 'package' = 'sample', version = '0.1.0' }
quoted-version-key = { package = "sample", "version" = "0.1.0" }
literal-version-key = { package = 'sample', 'version' = '=0.1.0' }
other = { package = "elsewhere", version = "=0.1.0" }
"quoted-other" = { package = 'elsewhere', version = "=0.1.0" }
quoted-other-key = { "package" = "elsewhere", "version" = "=0.1.0" }
not-sample = { version = "=0.1.0" }
[workspace.metadata.dependencies]
previous = { package = "sample", version = "0.1.0" }
sample = { version = "=0.1.0" }
'@
$expectedDependencies = @'
[workspace.metadata.release-history]
previous = { package = "sample", version = "0.1.0" }
sample = { version = "=0.1.0" }
[workspace.dependencies]
sample = { path = "crates/sample", version = "=0.2.0" }
renamed = { package = "sample", path = "crates/sample", version = "=0.2.0" }
reordered = { version = "0.2.0", package = "sample", path = "crates/sample" }
"quoted-alias" = { package = "sample", version = "=0.2.0" }
'literal-alias' = { version = '0.2.0', package = 'sample' }
literal-package = { package = 'sample', version = '=0.2.0' }
quoted-package-key = { "package" = "sample", version = "=0.2.0" }
literal-package-key = { 'package' = 'sample', version = '0.2.0' }
quoted-version-key = { package = "sample", "version" = "0.2.0" }
literal-version-key = { package = 'sample', 'version' = '=0.2.0' }
other = { package = "elsewhere", version = "=0.1.0" }
"quoted-other" = { package = 'elsewhere', version = "=0.1.0" }
quoted-other-key = { "package" = "elsewhere", "version" = "=0.1.0" }
not-sample = { version = "=0.1.0" }
[workspace.metadata.dependencies]
previous = { package = "sample", version = "0.1.0" }
sample = { version = "=0.1.0" }
'@
$actualDependencies = Update-WorkspaceDependencyVersions -Content $dependencies -CrateName sample -Version 0.2.0
if ($actualDependencies -cne $expectedDependencies) {
    throw "Workspace dependency updates changed pins, unrelated entries, or missed aliases: $actualDependencies"
}
foreach ($header in @('[workspace.dependencies]', '[ "workspace" . ''dependencies'' ]')) {
    foreach ($key in @('"sample"', "'sample'")) {
        $dependency = "$header`n$key = { version = `"=0.1.0`" }"
        $expectedDependency = "$header`n$key = { version = `"=0.2.0`" }"
        if ((Update-WorkspaceDependencyVersions -Content $dependency -CrateName sample -Version 0.2.0) -cne $expectedDependency) {
            throw "Workspace dependency update missed the quoted crate key $key under $header"
        }
    }
}
foreach ($key in @('sample', '"sample"', "'sample'")) {
    foreach ($packageKey in @('package', '"package"', "'package'")) {
        $dependency = "[workspace.dependencies]`n$key = { $packageKey = `"other-runtime`", version = `"=0.1.0`" }"
        if ((Update-WorkspaceDependencyVersions -Content $dependency -CrateName sample -Version 0.2.0) -cne $dependency) {
            throw "Workspace dependency update changed another package through the crate key $key and override $packageKey"
        }
    }
}
foreach ($field in @(
    "path = 'crates/package=sample'",
    'path = "crates/package=sample"',
    'path = ''crates/, package="sample", version="=9.9.9"''',
    'path = "crates/package=\"sample\""'
)) {
    foreach ($case in @(
        @{ Key = 'sample'; Package = ''; Version = '0.2.0' },
        @{ Key = 'alias'; Package = ''; Version = '0.1.0' },
        @{ Key = 'alias'; Package = ', package = "sample"'; Version = '0.2.0' },
        @{ Key = 'sample'; Package = ', package = "elsewhere"'; Version = '0.1.0' }
    )) {
        $dependency = "[workspace.dependencies]`n$($case.Key) = { $field$($case.Package), version = `"=0.1.0`" }"
        $expectedDependency = "[workspace.dependencies]`n$($case.Key) = { $field$($case.Package), version = `"=$($case.Version)`" }"
        if ((Update-WorkspaceDependencyVersions -Content $dependency -CrateName sample -Version 0.2.0) -cne $expectedDependency) {
            throw "Workspace dependency update confused a quoted value with a field: $dependency"
        }
    }
}
$fixture = Join-Path ([System.IO.Path]::GetTempPath()) "ox-release-test-$([guid]::NewGuid())"

function Invoke-FixtureGit {
    param([Parameter(ValueFromRemainingArguments)][string[]]$Arguments)
    & git @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "Fixture git command failed: git $Arguments"
    }
}

function Assert-Contains {
    param([string]$Content, [string]$Expected)
    if (-not $Content.Contains($Expected)) {
        throw "Expected generated notes to contain '$Expected'."
    }
}

$null = New-Item -ItemType Directory -Path (Join-Path $fixture 'crates\sample')
Push-Location $fixture
try {
    Invoke-FixtureGit init --quiet
    Invoke-FixtureGit config user.name 'Release test'
    Invoke-FixtureGit config user.email 'release-test@example.invalid'
    Invoke-FixtureGit config commit.gpgsign false
    Invoke-FixtureGit config core.autocrlf false
    Invoke-FixtureGit remote add origin https://github.com/microsoft/ox-tools.git
    # The manifest stays ahead of the tagged releases to detect unintended version changes.
    # A non-semantic tag must not bound the first release; commits beyond a later tag must stay out.
    '[workspace]' | Set-Content Cargo.toml
    "[package]`nname = `"sample`"`nversion = `"2.0.0`"" | Set-Content crates\sample\Cargo.toml
    'README must not change' | Set-Content crates\sample\README.md
    'initial source' | Set-Content crates\sample\source.rs
    Invoke-FixtureGit add .
    Invoke-FixtureGit commit --quiet -m 'feat(sample): initial history'
    Invoke-FixtureGit tag sample-vpreview
    'first release source' | Add-Content crates\sample\source.rs
    Invoke-FixtureGit commit --quiet -am 'fix(sample): first release fix'
    Invoke-FixtureGit tag sample-v1.0.0

    $preserved = @('Cargo.toml', 'crates\sample\Cargo.toml', 'crates\sample\README.md')
    $before = @($preserved | ForEach-Object { (Get-FileHash $_).Hash })
    & $releaseScript sample -BackfillVersion 1.0.0
    $first = Get-Content crates\sample\CHANGELOG.md -Raw
    Assert-Contains $first '## [1.0.0]'
    Assert-Contains $first 'initial history'
    Assert-Contains $first 'first release fix'

    & $releaseScript sample -BackfillVersion 1.0.0
    if ((Get-Content crates\sample\CHANGELOG.md -Raw) -cne $first) {
        throw 'First-tag backfill is not byte-stable.'
    }

    'second release source' | Add-Content crates\sample\source.rs
    Invoke-FixtureGit commit --quiet -am 'feat(sample): second release feature'
    Invoke-FixtureGit tag sample-v1.1.0
    'future source' | Add-Content crates\sample\source.rs
    Invoke-FixtureGit commit --quiet -am 'fix(sample): future change'

    & $releaseScript sample -BackfillVersion 1.1.0
    $notes = Get-Content crates\sample\CHANGELOG.md -Raw
    $second = ($notes -split '(?m)^## \[1\.0\.0\]')[0]
    Assert-Contains $second 'second release feature'
    foreach ($excluded in 'initial history', 'first release fix', 'future change') {
        if ($second.Contains($excluded)) {
            throw "Later backfill included out-of-range commit '$excluded'."
        }
    }
    & $releaseScript sample -BackfillVersion 1.0.0
    if ((Get-Content crates\sample\CHANGELOG.md -Raw) -cne $notes) {
        throw 'First-tag reconstruction changed after adding later releases.'
    }
    $after = @($preserved | ForEach-Object { (Get-FileHash $_).Hash })
    if (Compare-Object $before $after) {
        throw 'Backfill changed a manifest or README.'
    }

    $singleFolder = Join-Path $fixture 'crates/single'
    $singleSrc = Join-Path $singleFolder 'src'
    $null = New-Item -ItemType Directory -Path $singleSrc -Force
    $neighbor = 'other = { version  = "9.0.0",  default-features = false } # preserve spacing'
    "[workspace]`nmembers = [`"crates/single`"]`n[workspace.dependencies]`nsingle = { path = `"crates/single`", version = `"=0.1.0`" }`n$neighbor" |
        Set-Content Cargo.toml
    "[package]`nname = `"single`"`nversion = `"0.1.0`"`nedition = `"2024`"" | Set-Content (Join-Path $singleFolder 'Cargo.toml')
    'pub fn value() -> u8 { 1 }' | Set-Content (Join-Path $singleSrc 'lib.rs')
    'Single release fixture' | Set-Content (Join-Path $singleFolder 'README.md')
    Invoke-FixtureGit add .
    Invoke-FixtureGit commit --quiet -m 'feat(single): initial release'
    Invoke-FixtureGit tag single-v0.1.0
    'release preparation marker' | Add-Content (Join-Path $singleSrc 'lib.rs')
    Invoke-FixtureGit commit --quiet -am 'chore(single): prepare 0.1.1 release'
    'breaking release marker' | Add-Content (Join-Path $singleSrc 'lib.rs')
    Invoke-FixtureGit commit --quiet -am 'chore(single)!: prepare breaking release'
    'branch merge marker' | Add-Content (Join-Path $singleSrc 'lib.rs')
    Invoke-FixtureGit commit --quiet -am 'Merge remote-tracking branch origin/main into feature'
    'pub fn value() -> u8 { 2 }' | Set-Content (Join-Path $singleSrc 'lib.rs')
    Invoke-FixtureGit add .
    Invoke-FixtureGit commit --quiet -m 'fix(single): sole unreleased change'
    & $releaseScript single -Version 0.2.0
    $singleNotes = Get-Content (Join-Path $singleFolder 'CHANGELOG.md') -Raw
    Assert-Contains $singleNotes 'sole unreleased change'
    Assert-Contains $singleNotes 'prepare breaking release'
    foreach ($excluded in 'prepare 0.1.1 release', 'Merge remote-tracking branch') {
        if ($singleNotes.Contains($excluded)) {
            throw "Generated notes included release-maintenance history '$excluded'."
        }
    }
    $manifest = Get-Content Cargo.toml -Raw
    Assert-Contains $manifest 'single = { path = "crates/single", version = "=0.2.0" }'
    Assert-Contains $manifest $neighbor
    $manifest.Replace('version = "=0.2.0"', 'version = "0.2.0"') | Set-Content Cargo.toml -NoNewline

    $fakeBin = Join-Path $fixture 'fake-bin'
    $null = New-Item -ItemType Directory -Path $fakeBin
    $realCargo = (Get-Command cargo -CommandType Application -ErrorAction Stop | Select-Object -First 1).Source
    $escapedCargo = $realCargo.Replace("'", "''")
    @"
if (`$args[0] -in @('metadata', 'doc2readme')) {
    [Console]::Error.WriteLine('intentional optional command failure')
    exit 23
}
& '$escapedCargo' @args
exit `$LASTEXITCODE
"@ | Set-Content (Join-Path $fakeBin 'cargo.ps1')
    "exit 0" | Set-Content (Join-Path $fakeBin 'cargo-doc2readme.ps1')
    'release readme template' | Set-Content (Join-Path $fixture 'crates/README.j2')
    $priorPath = $env:PATH
    try {
        $env:PATH = "$fakeBin$([IO.Path]::PathSeparator)$priorPath"
        $bestEffortOutput = & $releaseScript single -Version 0.3.0 *>&1 | Out-String
    } finally {
        $env:PATH = $priorPath
    }
    Assert-Contains $bestEffortOutput "Failed to generate README"
    Assert-Contains $bestEffortOutput "Failed to run 'cargo metadata'"
    $manifest = Get-Content Cargo.toml -Raw
    Assert-Contains $manifest 'single = { path = "crates/single", version = "0.3.0" }'
    Assert-Contains $manifest $neighbor
    Write-Host 'Release checks passed (backfill bounds, single-result handling, native failures and pinned dependencies).'
}
finally {
    Pop-Location
    Remove-Item -LiteralPath $fixture -Recurse -Force
}
