# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

[CmdletBinding(DefaultParameterSetName = 'Prepare')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Prepare')]
    [string] $Workspace,
    [Parameter(Mandatory, ParameterSetName = 'Replay')]
    [string] $SessionPath,
    [Parameter(Mandatory)]
    [string] $OutputDirectory,
    [ValidateRange(1, 100)]
    [int] $Samples = 20,
    [ValidateRange(1, 10)]
    [int] $Harnesses = 3,
    [ValidateRange(1, 120)]
    [int] $PrepareMinutes = 70
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$OutputDirectory = [IO.Path]::GetFullPath($OutputDirectory)
$null = New-Item -ItemType Directory -Force -Path $OutputDirectory
$measurements = Join-Path $OutputDirectory 'launches.jsonl'
if (Test-Path -LiteralPath $measurements) { throw "Refusing to overwrite existing measurements: $measurements" }

function Convert-NativeString($Value) {
    if ($IsWindows -and $Value.Contains('Windows')) {
        return -join ($Value.Windows | ForEach-Object { [char] $_ })
    }
    if (-not $IsWindows -and $Value.Contains('Unix')) {
        return [Text.UTF8Encoding]::new($false, $true).GetString([byte[]] $Value.Unix)
    }
    throw 'The prepared environment does not match this operating system.'
}

if ($PSCmdlet.ParameterSetName -eq 'Prepare') {
    $Workspace = (Resolve-Path -LiteralPath $Workspace).Path
    $cache = Join-Path $Workspace 'target/cargo-gamma/cache'
    function Find-PreparedSession {
        if (Test-Path -LiteralPath $cache) {
            Get-ChildItem -LiteralPath $cache -Directory | ForEach-Object {
                $candidate = Join-Path $_.FullName 'testing-session.json'
                if (Test-Path -LiteralPath $candidate) { $candidate }
            }
        }
    }
    if (@(Find-PreparedSession).Count -ne 0) { throw 'Preparation requires a fresh Gamma cache, not a previous campaign.' }
    $start = [Diagnostics.ProcessStartInfo]::new((Get-Command cargo-gamma -CommandType Application).Source)
    $start.WorkingDirectory = $Workspace
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    # Keep the complete mutation population and all test targets. Listing rather than
    # executing tests also bounds the brief interval between publication and cancellation.
    foreach ($argument in @('gamma', 'run', '--workspace', '--no-baseline', '--leak-dirs',
            '--jobs', '1', '--progress', 'always', '--', '--list')) {
        $start.ArgumentList.Add($argument)
    }
    $campaign = [Diagnostics.Process]::new()
    $campaign.StartInfo = $start
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $stdout = $null
    $stderr = $null
    try {
        if (-not $campaign.Start()) { throw 'Could not start Gamma preparation.' }
        $stdout = $campaign.StandardOutput.ReadToEndAsync()
        $stderr = $campaign.StandardError.ReadToEndAsync()
        while ($true) {
            $sessions = @(Find-PreparedSession)
            if ($sessions.Count -gt 1) { throw 'Preparation produced more than one session.' }
            if ($sessions.Count -eq 1) { $SessionPath = $sessions[0]; break }
            if ($campaign.HasExited) { throw "Gamma exited before publishing its prepared session (exit $($campaign.ExitCode))." }
            if ($timer.Elapsed.TotalMinutes -ge $PrepareMinutes) { throw "Gamma preparation exceeded $PrepareMinutes minutes." }
            Start-Sleep -Seconds 2
        }
    }
    finally {
        # This handle owns only the diagnostic campaign and its descendants.
        if ($null -ne $stdout) {
            if (-not $campaign.HasExited) { $campaign.Kill($true) }
            if (-not $campaign.WaitForExit(30000)) { throw 'The diagnostic campaign did not terminate.' }
            $stdout.GetAwaiter().GetResult() | Set-Content (Join-Path $OutputDirectory 'prepare.stdout.log')
            $stderr.GetAwaiter().GetResult() | Set-Content (Join-Path $OutputDirectory 'prepare.stderr.log')
        }
        $timer.Stop()
        @{ elapsedSeconds = $timer.Elapsed.TotalSeconds; sessionPublished = [bool] $SessionPath } |
            ConvertTo-Json | Set-Content (Join-Path $OutputDirectory 'preparation.json')
        $campaign.Dispose()
    }
}

# Read only in memory: the full checkpoint contains source and inherited environment.
# Artifacts deliberately contain selected launch metadata, never the checkpoint itself.
$state = Get-Content -LiteralPath $SessionPath -Raw | ConvertFrom-Json -AsHashtable
$binaries = @($state.session.binaries | Where-Object { $_.libtest } | ForEach-Object {
    @{ binary = $_; bytes = (Get-Item -LiteralPath $_.path).Length }
} | Sort-Object -Property { $_.bytes } -Descending | Select-Object -First $Harnesses)
if ($binaries.Count -ne $Harnesses) { throw "Expected $Harnesses libtest harnesses, found $($binaries.Count)." }
$metadata = @{
    os = [Runtime.InteropServices.RuntimeInformation]::OSDescription
    architecture = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
    runnerImage = $env:ImageVersion
    processorCount = [Environment]::ProcessorCount
    sourceRevision = $env:SUBJECT_REVISION
    gammaVersion = $env:DIAGNOSTIC_GAMMA_VERSION
    sessionPath = $SessionPath
    samplesPerControl = $Samples
    scope = 'Three largest libtest harnesses by default; full-workspace instrumentation, mutants profile from gamma.toml.'
    interpretation = 'Serial, unloaded startup-only controls; first measured is not cold: Gamma already enumerated resources.'
    binaries = @($binaries | ForEach-Object {
        @{ package = $_.binary.package; target = $_.binary.target; path = $_.binary.path; bytes = $_.bytes
            sha256 = (Get-FileHash -LiteralPath $_.binary.path -Algorithm SHA256).Hash }
    })
}
$metadata | ConvertTo-Json -Depth 6 | Set-Content (Join-Path $OutputDirectory 'metadata.json')

foreach ($entry in $binaries) {
    $binary = $entry.binary
    $package = $state.workspace.test_environment.packages[$binary.package_id]
    if ($null -eq $package) { throw "Missing Cargo environment for $($binary.package)." }
    $start = [Diagnostics.ProcessStartInfo]::new($binary.path)
    $start.WorkingDirectory = $binary.manifest_dir
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    foreach ($pairs in @($state.workspace.test_environment.common, $package.variables)) {
        foreach ($pair in $pairs) {
            $start.Environment[(Convert-NativeString $pair[0])] = Convert-NativeString $pair[1]
        }
    }
    if ($state.workspace.test_environment.integration_tests -contains $binary.path) {
        foreach ($pair in $package.binary_executables) {
            $start.Environment[(Convert-NativeString $pair[0])] = Convert-NativeString $pair[1]
        }
    }
    $loaderVariable = if ($IsWindows) { 'PATH' } else { 'LD_LIBRARY_PATH' }
    $start.Environment[$loaderVariable] = Convert-NativeString $state.workspace.launch.loader
    foreach ($key in @($start.Environment.Keys)) {
        if ($key -eq 'NEXTEST' -or $key.StartsWith('NEXTEST_') -or $key -in @('GAMMA_REACH', 'GAMMA_ACTIVE')) {
            $null = $start.Environment.Remove($key)
        }
    }
    $start.Environment['RUST_BACKTRACE'] = '0'
    $start.Environment['RUST_TEST_THREADS'] = '1'
    $start.Environment['RUST_MIN_STACK'] = [string] $state.workspace.launch.stack
    $start.Environment['CARGO_GAMMA'] = '1'
    $start.Environment['INSTA_UPDATE'] = 'no'
    $start.Environment['INSTA_FORCE_PASS'] = '0'
    for ($sample = 0; $sample -lt $Samples; $sample++) {
        foreach ($control in @('help', 'empty')) {
            $start.ArgumentList.Clear()
            $arguments = if ($control -eq 'help') { @('--help') } else { @('--exact', '__gamma_startup_no_such_test__') }
            foreach ($argument in $arguments) { $start.ArgumentList.Add($argument) }
            $process = [Diagnostics.Process]::new()
            $process.StartInfo = $start
            $started = $false
            $row = @{ package = $binary.package; target = $binary.target; control = $control; sample = $sample
                phase = $(if ($sample -eq 0) { 'first-measured' } else { 'warm' }); error = $null }
            try {
                $clock = [Diagnostics.Stopwatch]::StartNew()
                if (-not $process.Start()) { throw 'Could not start the instrumented harness.' }
                $started = $true
                $row.spawnReturnMs = $clock.Elapsed.TotalMilliseconds
                $stdout = $process.StandardOutput.ReadToEndAsync()
                $stderr = $process.StandardError.ReadToEndAsync()
                if (-not $process.WaitForExit(30000)) { throw 'Startup-only probe exceeded 30 seconds.' }
                $clock.Stop()
                $row.lifetimeMs = $clock.Elapsed.TotalMilliseconds
                $row.exitCode = $process.ExitCode
                $output = $stdout.GetAwaiter().GetResult()
                $errorOutput = $stderr.GetAwaiter().GetResult()
                $row.userCpuMs = $process.UserProcessorTime.TotalMilliseconds
                $row.kernelCpuMs = $process.PrivilegedProcessorTime.TotalMilliseconds
                if ($row.exitCode -ne 0 -or ($control -eq 'empty' -and $output -notmatch 'running 0 tests')) {
                    $row.stdout = $output
                    $row.stderr = $errorOutput
                    throw "Unexpected result for $($binary.target) / $control."
                }
            }
            catch {
                $row.error = $_.Exception.Message
                throw
            }
            finally {
                if ($started -and -not $process.HasExited) {
                    $process.Kill($true)
                    if (-not $process.WaitForExit(30000)) { throw 'The startup-only probe did not terminate.' }
                }
                $row | ConvertTo-Json -Compress | Add-Content -LiteralPath $measurements
                $process.Dispose()
            }
            Write-Host ("{0} {1} {2}: spawn {3:N3} ms; lifetime {4:N3} ms" -f
                $binary.target, $control, $sample, $row.spawnReturnMs, $row.lifetimeMs)
        }
    }
}
